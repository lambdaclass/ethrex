//! Full-Stack `ethrex` ≡ `ethrex-guest` (Stateless ZK) ≡ `revm 43.0.3` Parity
//! & Consensus-Critical Arithmetic Differential Matrix.
//!
//! Covers:
//! 1. **Consensus Arithmetic Exhaustive Boundary & Fuzz Oracle (`p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle`):**
//!    - Pure from-scratch arbitrary-precision `BigUInt` oracle (zero shared production math!)
//!      verifying:
//!      - `fake_exponential` (`u128` fast-path vs `U512` fallback vs exact `BigUInt` Taylor series
//!        across `0`, `1`, `u64::MAX`, `u128::MAX ± 1`, `u128 -> U256` spillover cliff, `U256::MAX`,
//!        all fork update fractions, and 5,000+ seeded random inputs).
//!      - EIP-1559 `calculate_base_fee_per_gas` (target boundaries, `gas_limit` ±1/1024 boundaries,
//!        the `2^63 - 1` gas limit ceiling, `parent_gas_limit` near `u64::MAX`,
//!        zero-target/elasticity fail-closed `None`, and 3,000 seeded random inputs).
//!      - EIP-4844 / EIP-7918 `calc_excess_blob_gas` across
//!        Cancun, Prague, and Osaka/Amsterdam (exact reserve-price crossover ±1, high
//!        `parent_excess_blob_gas` where `GAS_PER_BLOB * blob_base_fee` and `fake_exponential`
//!        overflow `U256` — verifying reserve price stays `false`!, `u64::MAX` and invalid
//!        schedules fail-closed `None`, and 2,000 seeded random inputs).
//!      - EIP-7623 calldata floor gas (exact `floor - 1` reject vs `floor` accept on real
//!        Prague & Osaka LEVM execution), EIP-7825 Osaka `16_777_216` vs `16_777_217` tx gas cap,
//!        EIP-7934 Osaka exact `MAX_RLP_BLOCK_SIZE` accept vs `MAX_RLP_BLOCK_SIZE + 1` reject,
//!        and `verify_blob_gas_usage` `32_768` blobs (`u32` wrap/panic regression fix!).
//!      - `ethrex_crypto::u256_div::{div, rem, add_mod, mul_mod}` (including BN254 `Fr`/`Fq` Barrett
//!        fast paths!) against `BigUInt` over 10,000 seeded random 256-bit inputs + word-boundary
//!        adversarial vectors, PLUS live LEVM vs `revm 43.0.3` EVM bytecode execution across all 8
//!        arithmetic opcodes (`DIV`, `SDIV`, `MOD`, `SMOD`, `ADDMOD`, `MULMOD`, `EXP`, `SIGNEXTEND`).
//!
//! 2. **Full-Stack Prague & Osaka `EthrexDB v6` ≡ `in-memory MPT` ≡ `ethrex-guest` ≡ `revm 43.0.3` +
//!    Adversarial Witness Corruption Matrix (`p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks`):**
//!    - Multi-block sequences (`B1 -> B2 -> B3`) on **BOTH Prague AND Osaka** with EIP-7702
//!      delegations, EIP-4844 blobs (`BLOBHASH` / `BLOBBASEFEE`), `CREATE` / `CREATE2`, EIP-6780
//!      same-tx vs pre-existing `SELFDESTRUCT`, EIP-161 active pruning, same-contract `TSTORE` /
//!      `TLOAD` nested self-call revert rollback, `BLOCKHASH(0)` ancestor reads, EIP-2935 /
//!      EIP-4788 pre-exec system calls, EIP-6110 deposit request extraction (`0x00`), EIP-7002 /
//!      EIP-7251 post-exec dequeue calls, EIP-4895 withdrawals, and precompiles (`ecrecover`,
//!      `sha256`, `modexp`, `bn254Add`, `bn254Mul`, `blake2f`, plus `p256verify` on Osaka).
//!    - Verifies bit-for-bit parity of canonical Ethereum `state_root`, `receipts_root`,
//!      `logs_bloom`, `gas_used`, `requests_hash`, and per-tx receipts across **EthrexDB v6**,
//!      **in-memory MPT**, **`ethrex-guest-program` (`execute_blocks` + `validate_blocks_statelessly`)**,
//!      and **`revm 43.0.3`** after every block.
//!    - **7 Adversarial Witness Attacks (100% fail-closed `Err`):**
//!      1. Forged noncontiguous `block_headers` `BLOCKHASH` injection (regression test for the
//!         `execution.rs:80` `get_first_invalid_block_hash` `Err`-swallowing ZK soundness fix!).
//!      2. Broken `parent_hash` link in contiguous `block_headers`.
//!      3. Mutated pre-state trie proof (`InvalidInitialStateTrie`).
//!      4. Mutated bytecode in `witness.codes`.
//!      5. Dropped required storage trie root in `witness.storage_trie_roots`.
//!      6. Mutated post-state `header.state_root` (`InvalidFinalStateTrie`).
//!      7. A second header of one height, before or after the real one.
//!
//! 3. **Amsterdam (`EIP-7928 BAL`) 4-Way Parity (`EthrexDB v6` BAL ≡ `in-memory MPT` BAL ≡ `in-memory MPT`
//!    Sequential ≡ `ethrex-guest` Stateless) + Negative BAL Tampering
//!    (`p0c6_amsterdam_bal_four_way_parity_and_negative_tampering`):**
//!    - Multi-block Amsterdam (`EIP-7928` + `EIP-7843` + `EIP-7778`) sequence with conflicting
//!      multi-tx storage read/write sets, zero↔nonzero wipes, `CREATE2`, `TSTORE`/`TLOAD`, EIP-7702
//!      delegation, `BLOCKHASH`, and withdrawals.
//!    - Asserts exact bit-for-bit `BlockAccessList` equality (`guest_bal == built_bal`),
//!      `block_access_list_hash`, `state_root`, `receipts_root`, `gas_used`, and per-tx receipts
//!      across all 4 paths, plus fail-closed rejection on tampered `block_access_list_hash` (in
//!      stateless guest) and tampered `BlockAccessList` (in `add_block_pipeline_bal`, preserving
//!      clean head/cache/canonical state on both EthrexDB v6 and in-memory MPT).
//!
//! 4. **Blob base fee past 256 bits
//!    (`blob_base_fee_past_256_bits_is_one_rule_for_the_node_and_both_guests`):**
//!    - An empty block, one with an ordinary transaction, one with a blob transaction and one
//!      with a transaction that runs `BLOBBASEFEE`, on BPO2 and on Amsterdam, at no excess blob
//!      gas, on both sides of the first excess whose blob base fee is past 256 bits, and at the
//!      highest one. The builder, sequential import, pipelined import with and without the
//!      access list, `ethrex-guest-program` and `guest-program-v2` accept the same blocks, and
//!      refuse the others for the same reason.
//!
//! 5. **Environment of system calls
//!    (`system_calls_read_the_environment_of_their_block_in_the_node_and_both_guests`):**
//!    - A block, on BPO2 and on Amsterdam, whose EIP-7002 contract keeps what `CHAINID`,
//!      `BASEFEE`, `GASPRICE`, `BLOBBASEFEE` and `SLOTNUM` give it. They are the block's values
//!      in the builder, both imports, `ethrex-guest-program` and `guest-program-v2`, and the call
//!      leaves the system address and the fee recipient as they were.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::error::ChainError;
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::constants::{
    BLOB_BASE_COST, DEFAULT_OMMERS_HASH, DEPOSIT_TOPIC, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH,
    GAS_PER_BLOB, MAX_RLP_BLOCK_SIZE, MIN_BASE_FEE_PER_BLOB_GAS, POST_OSAKA_GAS_LIMIT_CAP,
    SYSTEM_ADDRESS,
};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, GuestProgramStateError, RpcExecutionWitness,
};
use ethrex_common::types::requests::{EncodedRequests, Requests, compute_requests_hash};
use ethrex_common::types::{
    AccountState, BASE_FEE_MAX_CHANGE_DENOMINATOR, Block, BlockBody, BlockHeader, ChainConfig,
    Code, CodeMetadata, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, EIP4844Transaction,
    ELASTICITY_MULTIPLIER, Fork, ForkBlobSchedule, Genesis, GenesisAccount, Log, Receipt,
    Transaction, TxKind, Withdrawal, bloom_from_logs, calc_excess_blob_gas,
    calculate_base_fee_per_gas, compute_receipts_root, compute_transactions_root, fake_exponential,
};
use ethrex_common::utils::keccak;
use ethrex_common::{
    Address, H160, H256, InvalidBlockError, U256, validate_block_pre_execution,
    validation::verify_blob_gas_usage,
};
use ethrex_crypto::{Crypto, NativeCrypto, u256_div};
use ethrex_guest_program::common::{ExecutionError, execute_blocks};
use ethrex_guest_program::l1::{run_stateless_guest, validate_blocks_statelessly};
use ethrex_levm::db::Database as LevmDatabase;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::errors::DatabaseError;
use ethrex_levm::vm::VMType;
use ethrex_levm::{EVMConfig, Environment, vm::VM};
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{sign_eip7702_authorization, sign_eip7702_tx};
use ethrex_soundness_parallel_equiv::{
    FEE_RECIPIENT, TestAccount, build_test_genesis, derive_create_address, encode_u256,
};
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::{EngineType, EthrexDbConfig, Store};
use ethrex_trie::Trie;
use ethrex_vm::{Evm, EvmError};
use guest_v2_primitives::{Address as GuestV2Address, B256 as GuestV2Hash};
use guest_v2_ssz::PayloadFork;
use guest_v2_ssz::encode::{Input, Payload};
use guest_v2_stateless::{AMSTERDAM_SCHEMA_ID, BPO2_SCHEMA_ID, Stage, run_with_stage};
use revm::context::{BlockEnv, CfgEnv, Context, TxEnv};
use revm::context_interface::block::BlobExcessGasAndPrice;
use revm::context_interface::either::Either;
use revm::context_interface::result::ExecutionResult;
use revm::context_interface::transaction::{
    AccessList as RAccessList, Authorization as RAuthorization,
    SignedAuthorization as RSignedAuthorization,
};
use revm::database::{CacheDB, DBErrorMarker};
use revm::database_interface::{DatabaseRef, EmptyDB};
use revm::primitives::hardfork::SpecId;
use revm::primitives::{
    Address as RAddress, B256 as RB256, Bytes as RBytes, TxKind as RTxKind, U256 as RU256,
};
use revm::state::{AccountInfo as RAccountInfo, Bytecode as RBytecode};
use revm::{ExecuteCommitEvm, MainBuilder, MainContext, SystemCallCommitEvm};
use secp256k1::{Message, SECP256K1};

const BEACON_ROOTS_ADDR: Address = H160([
    0x00, 0x0f, 0x3d, 0xf6, 0xd7, 0x32, 0x80, 0x7e, 0xf1, 0x31, 0x9f, 0xb7, 0xb8, 0xbb, 0x85, 0x22,
    0xd0, 0xbe, 0xac, 0x02,
]);
const HISTORY_STORAGE_ADDR: Address = H160([
    0x00, 0x00, 0xf9, 0x08, 0x27, 0xf1, 0xc5, 0x3a, 0x10, 0xcb, 0x7a, 0x02, 0x33, 0x5b, 0x17, 0x53,
    0x20, 0x00, 0x29, 0x35,
]);
const WITHDRAWAL_REQUEST_ADDR: Address = H160([
    0x00, 0x00, 0x09, 0x61, 0xef, 0x48, 0x0e, 0xb5, 0x5e, 0x80, 0xd1, 0x9a, 0xd8, 0x35, 0x79, 0xa6,
    0x4c, 0x00, 0x70, 0x02,
]);
const CONSOLIDATION_REQUEST_ADDR: Address = H160([
    0x00, 0x00, 0xbb, 0xdd, 0xc7, 0xce, 0x48, 0x86, 0x42, 0xfb, 0x57, 0x9f, 0x8b, 0x00, 0xf3, 0xa5,
    0x90, 0x00, 0x72, 0x51,
]);

const GAS_LIMIT_ADJUSTMENT_FACTOR: u64 = 1024;
const GAS_LIMIT_MINIMUM: u64 = 5000;
const PRAGUE_UPDATE_FRACTION: u64 = 5_007_716;
const CANCUN_UPDATE_FRACTION: u64 = 3_338_477;

// ============================================================================
// Pure From-Scratch Arbitrary-Precision BigUInt Oracle (Zero Production Math!)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct BigUInt {
    /// Little-endian base-2^64 limbs with no trailing zero limbs.
    limbs: Vec<u64>,
}

impl Ord for BigUInt {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match self.limbs.len().cmp(&other.limbs.len()) {
            std::cmp::Ordering::Equal => {
                for (&a, &b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
                    if a != b {
                        return a.cmp(&b);
                    }
                }
                std::cmp::Ordering::Equal
            }
            ord => ord,
        }
    }
}

impl PartialOrd for BigUInt {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl BigUInt {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else {
            Self { limbs: vec![v] }
        }
    }

    fn from_u256(v: U256) -> Self {
        let mut r = Self {
            limbs: v.0.to_vec(),
        };
        r.trim();
        r
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn bit_len(&self) -> usize {
        let Some(&top) = self.limbs.last() else {
            return 0;
        };
        (self.limbs.len() - 1) * 64 + (64 - usize::try_from(top.leading_zeros()).unwrap_or(0))
    }

    fn bit(&self, idx: usize) -> bool {
        let limb = idx / 64;
        let offset = idx % 64;
        self.limbs
            .get(limb)
            .is_some_and(|&w| ((w >> offset) & 1) != 0)
    }

    fn set_bit(&mut self, idx: usize) {
        let limb = idx / 64;
        let offset = idx % 64;
        if limb >= self.limbs.len() {
            self.limbs.resize(limb + 1, 0);
        }
        self.limbs[limb] |= 1u64 << offset;
    }

    fn shl1(&mut self) {
        let mut carry = 0u64;
        for w in &mut self.limbs {
            let next_carry = *w >> 63;
            *w = (*w << 1) | carry;
            carry = next_carry;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    fn to_u64(&self) -> Option<u64> {
        match self.limbs.as_slice() {
            [] => Some(0),
            [lo] => Some(*lo),
            _ => None,
        }
    }

    fn to_u256(&self) -> Option<U256> {
        if self.limbs.len() > 4 {
            return None;
        }
        let mut out = [0u64; 4];
        for (i, &w) in self.limbs.iter().enumerate() {
            out[i] = w;
        }
        Some(U256(out))
    }

    fn add(&self, other: &Self) -> Self {
        let len = self.limbs.len().max(other.limbs.len());
        let mut out = Vec::with_capacity(len + 1);
        let mut carry = 0u128;
        for i in 0..len {
            let a = u128::from(*self.limbs.get(i).unwrap_or(&0));
            let b = u128::from(*other.limbs.get(i).unwrap_or(&0));
            let sum = a + b + carry;
            out.push(sum as u64);
            carry = sum >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        let mut r = Self { limbs: out };
        r.trim();
        r
    }

    fn sub(&self, other: &Self) -> Self {
        assert!(self >= other, "BigUInt::sub underflow");
        let mut out = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0u128;
        for (i, &limb_a) in self.limbs.iter().enumerate() {
            let a = u128::from(limb_a);
            let b = u128::from(*other.limbs.get(i).unwrap_or(&0)) + borrow;
            if a >= b {
                out.push((a - b) as u64);
                borrow = 0;
            } else {
                out.push(((1u128 << 64) + a - b) as u64);
                borrow = 1;
            }
        }
        let mut r = Self { limbs: out };
        r.trim();
        r
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u128;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = u128::from(a) * u128::from(b) + u128::from(out[i + j]) + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + other.limbs.len()] = carry as u64;
        }
        let mut r = Self { limbs: out };
        r.trim();
        r
    }

    /// Exact schoolbook binary long division returning `(quotient, remainder)`.
    fn div_rem(&self, divisor: &Self) -> (Self, Self) {
        assert!(!divisor.is_zero(), "BigUInt division by zero");
        if self < divisor {
            return (Self::zero(), self.clone());
        }
        if divisor.limbs.len() == 1 {
            let d = u128::from(divisor.limbs[0]);
            let mut q = vec![0u64; self.limbs.len()];
            let mut rem = 0u128;
            for i in (0..self.limbs.len()).rev() {
                let cur = (rem << 64) | u128::from(self.limbs[i]);
                q[i] = (cur / d) as u64;
                rem = cur % d;
            }
            let mut qr = Self { limbs: q };
            qr.trim();
            return (qr, Self::from_u64(rem as u64));
        }
        let mut q = Self::zero();
        let mut r = Self::zero();
        for bit_idx in (0..self.bit_len()).rev() {
            r.shl1();
            if self.bit(bit_idx) {
                if r.limbs.is_empty() {
                    r.limbs.push(1);
                } else {
                    r.limbs[0] |= 1;
                }
            }
            if &r >= divisor {
                r = r.sub(divisor);
                q.set_bit(bit_idx);
            }
        }
        q.trim();
        r.trim();
        (q, r)
    }
}

/// Independent EIP-4844 `fake_exponential` oracle using exact arbitrary-precision `BigUInt`
/// matching EELS and `ethrex-guest-v2`: returns `Some(res)` iff the true mathematical
/// `floor(output / denominator)` fits in `U256` (stopping early iff `output >= (U256::MAX + 1) * d`).
fn oracle_fake_exponential_u256(factor: U256, numerator: U256, denominator: u64) -> Option<U256> {
    if denominator == 0 {
        return None;
    }
    if numerator.is_zero() {
        return Some(factor);
    }
    let f = BigUInt::from_u256(factor);
    let n = BigUInt::from_u256(numerator);
    let d = BigUInt::from_u64(denominator);
    let stop_threshold = BigUInt::from_u256(U256::MAX)
        .add(&BigUInt::from_u64(1))
        .mul(&d);
    let mut output = BigUInt::zero();
    let mut accum = f.mul(&d);
    let mut denom_by_i = d.clone();
    while !accum.is_zero() {
        output = output.add(&accum);
        if output >= stop_threshold {
            return None;
        }
        accum = accum.mul(&n).div_rem(&denom_by_i).0;
        denom_by_i = denom_by_i.add(&d);
    }
    output.div_rem(&d).0.to_u256()
}

/// Unbounded EIP-4844 Python-spec `fake_exponential` (exact `BigUInt`, stops early if floor
/// quotient `output / d` exceeds `limit`, i.e., `output >= (limit + 1) * d`, so EIP-7918
/// reserve-price checks never run forever on huge exponents!).
fn oracle_fake_exponential_bounded(
    factor: u64,
    numerator: u64,
    denominator: u64,
    limit: &BigUInt,
) -> Option<BigUInt> {
    if denominator == 0 {
        return None;
    }
    let f = BigUInt::from_u64(factor);
    let n = BigUInt::from_u64(numerator);
    let d = BigUInt::from_u64(denominator);
    let stop_threshold = limit.add(&BigUInt::from_u64(1)).mul(&d);
    let mut output = BigUInt::zero();
    let mut accum = f.mul(&d);
    let mut denom_by_i = d.clone();
    while !accum.is_zero() {
        output = output.add(&accum);
        if output >= stop_threshold {
            return None;
        }
        accum = accum.mul(&n).div_rem(&denom_by_i).0;
        denom_by_i = denom_by_i.add(&d);
    }
    let res = output.div_rem(&d).0;
    if &res > limit { None } else { Some(res) }
}

/// The highest gas limit a block can have, `2^63 - 1`: written out, not taken from the code
/// under test.
const ORACLE_MAX_GAS_LIMIT: u64 = 0x7fff_ffff_ffff_ffff;

/// Independent EIP-1559 `calculate_base_fee_per_gas` oracle using exact `BigUInt`.
fn oracle_base_fee_per_gas(
    block_gas_limit: u64,
    parent_gas_limit: u64,
    parent_gas_used: u64,
    parent_base_fee: u64,
    elasticity: u64,
) -> Option<u64> {
    if elasticity == 0 {
        return None;
    }
    let p_gl = BigUInt::from_u64(parent_gas_limit);
    let b_gl = BigUInt::from_u64(block_gas_limit);
    let delta = p_gl
        .div_rem(&BigUInt::from_u64(GAS_LIMIT_ADJUSTMENT_FACTOR))
        .0;
    let upper = p_gl.add(&delta);
    let lower = p_gl.sub(&delta);
    if !(b_gl < upper
        && b_gl > lower
        && (GAS_LIMIT_MINIMUM..=ORACLE_MAX_GAS_LIMIT).contains(&block_gas_limit))
    {
        return None;
    }
    let target = p_gl.div_rem(&BigUInt::from_u64(elasticity)).0;
    if target.is_zero() {
        return None;
    }
    let p_used = BigUInt::from_u64(parent_gas_used);
    let p_fee = BigUInt::from_u64(parent_base_fee);
    let denom = BigUInt::from_u64(u64::try_from(BASE_FEE_MAX_CHANGE_DENOMINATOR).unwrap_or(8));
    match p_used.cmp(&target) {
        std::cmp::Ordering::Equal => Some(parent_base_fee),
        std::cmp::Ordering::Greater => {
            let diff = p_used.sub(&target);
            let step = p_fee.mul(&diff).div_rem(&target).0.div_rem(&denom).0;
            let inc = step.max(BigUInt::from_u64(1));
            p_fee.add(&inc).to_u64()
        }
        std::cmp::Ordering::Less => {
            let diff = target.sub(&p_used);
            let dec = p_fee.mul(&diff).div_rem(&target).0.div_rem(&denom).0;
            p_fee.sub(&dec).to_u64()
        }
    }
}

/// Independent EIP-4844 / EIP-7918 `excess_blob_gas` oracle using exact `BigUInt` for the
/// reserve-price comparison and exact Osaka EELS `U64` checked intermediate bounds for the
/// `u64` excess-blob-gas arithmetic (`parent_excess + parent_blob_gas_used`,
/// `parent_blob_gas_used * (max - target)`, and `parent_excess + scaled`).
fn oracle_excess_blob_gas(
    parent_excess: u64,
    parent_blob_gas_used: u64,
    parent_base_fee: u64,
    schedule: ForkBlobSchedule,
    fork: Fork,
) -> Option<u64> {
    let ForkBlobSchedule {
        base_fee_update_fraction,
        max,
        target,
    } = schedule;
    if base_fee_update_fraction == 0 || max == 0 || max < target {
        return None;
    }
    let sum_u64 = parent_excess.checked_add(parent_blob_gas_used)?;
    let target_gas = u64::from(schedule.target).checked_mul(u64::from(GAS_PER_BLOB))?;
    if sum_u64 < target_gas {
        return Some(0);
    }
    if fork >= Fork::Osaka {
        let lhs = BigUInt::from_u64(BLOB_BASE_COST).mul(&BigUInt::from_u64(parent_base_fee));
        let gas_per_blob = BigUInt::from_u64(u64::from(GAS_PER_BLOB));
        // If `fake_exponential > lhs`, then `gas_per_blob * fake_exponential > lhs` strictly!
        let reserve = match oracle_fake_exponential_bounded(
            MIN_BASE_FEE_PER_BLOB_GAS,
            parent_excess,
            schedule.base_fee_update_fraction,
            &lhs,
        ) {
            Some(blob_fee) => lhs > gas_per_blob.mul(&blob_fee),
            None => false,
        };
        if reserve {
            let diff = u64::from(schedule.max - schedule.target);
            let max_b = u64::from(schedule.max);
            let scaled = parent_blob_gas_used.checked_mul(diff)? / max_b;
            return parent_excess.checked_add(scaled);
        }
    }
    Some(sum_u64 - target_gas)
}

// ============================================================================
// Deterministic RNG, EVM Assembler, Signing & Store Helpers
// ============================================================================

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

    fn next_u256(&mut self) -> U256 {
        let bits = usize::try_from(self.next_u64() % 257).unwrap_or(256);
        let mut x = U256([
            self.next_u64(),
            self.next_u64(),
            self.next_u64(),
            self.next_u64(),
        ]);
        match self.next_u64() % 6 {
            0 => x = U256::MAX ^ (U256::from(self.next_u64() % 7) << (self.next_u64() % 256)),
            1 => x = U256::one() << (self.next_u64() % 256),
            2 => {
                x = (U256::one() << (self.next_u64() % 256))
                    .overflowing_sub(U256::one())
                    .0
            }
            _ => {}
        }
        if bits < 256 {
            x &= (U256::one() << bits) - U256::one();
        }
        x
    }
}

struct Asm {
    code: Vec<u8>,
}

impl Asm {
    fn new() -> Self {
        Self { code: Vec::new() }
    }
    fn pc(&self) -> usize {
        self.code.len()
    }
    fn op(&mut self, opcode: u8) -> &mut Self {
        self.code.push(opcode);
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
    fn push20(&mut self, addr: Address) -> &mut Self {
        self.code.push(0x73);
        self.code.extend_from_slice(&addr.0);
        self
    }
    fn push32(&mut self, bytes: [u8; 32]) -> &mut Self {
        self.code.push(0x7f);
        self.code.extend_from_slice(&bytes);
        self
    }
    fn finish(self) -> Bytes {
        Bytes::from(self.code)
    }
}

fn open_ethrexdb_store(path: &Path) -> (Store, Arc<EthrexDbHybridBackend>) {
    let cfg = EthrexDbConfig {
        code_slab: Some(true),
        ..Default::default()
    };
    let backend = Arc::new(
        EthrexDbHybridBackend::open_with_config(path, 32 * 1024 * 1024, &cfg)
            .unwrap_or_else(|e| panic!("open EthrexDbHybridBackend {}: {e}", path.display())),
    );
    let store = Store::from_backend_for_test(backend.clone(), path)
        .unwrap_or_else(|e| panic!("Store::from_backend_for_test: {e}"));
    (store, backend)
}

fn open_memory_cold_store(path: &Path) -> Store {
    Store::new(path, EngineType::InMemory)
        .unwrap_or_else(|e| panic!("open in-memory MPT {}: {e}", path.display()))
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

fn make_payload_args(
    parent_hash: H256,
    timestamp: u64,
    fee_recipient: Address,
    prev_randao: H256,
    parent_beacon_block_root: Option<H256>,
    withdrawals: Vec<Withdrawal>,
    slot_number: Option<u64>,
) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent: parent_hash,
        timestamp,
        fee_recipient,
        random: prev_randao,
        withdrawals: Some(withdrawals),
        beacon_root: parent_beacon_block_root,
        slot_number,
        version: if slot_number.is_some() { 5 } else { 3 },
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    }
}

fn decode_fresh_block(block: &Block) -> Block {
    use ethrex_rlp::decode::RLPDecode;
    Block::decode(&block.encode_to_vec())
        .unwrap_or_else(|e| panic!("RLP round-trip decode block failed: {e}"))
}

fn derive_create2_address(sender: Address, salt: H256, init_code: &[u8]) -> Address {
    let mut preimage = Vec::with_capacity(1 + 20 + 32 + 32);
    preimage.push(0xff);
    preimage.extend_from_slice(&sender.0);
    preimage.extend_from_slice(&salt.0);
    preimage.extend_from_slice(&keccak(init_code).0);
    Address::from_slice(&keccak(&preimage).0[12..])
}

#[allow(clippy::too_many_arguments)]
fn sign_eip4844_tx(
    acct: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    blob_versioned_hashes: Vec<H256>,
) -> Transaction {
    let mut tx = Transaction::EIP4844Transaction(EIP4844Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas: gas_limit,
        to,
        value,
        data: Bytes::from(data),
        access_list: vec![],
        max_fee_per_blob_gas: U256::from(100_000_000_000u64),
        blob_versioned_hashes,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip4844 signing_payload: {e}"))
        .unwrap_or_else(|| panic!("eip4844 missing signing payload"));
    let sighash = keccak(&payload);
    let sig = SECP256K1.sign_ecdsa_recoverable(&Message::from_digest(sighash.0), &acct.secret_key);
    let (rec_id, compact) = sig.serialize_compact();
    if let Transaction::EIP4844Transaction(inner) = &mut tx {
        inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
        inner.signature_r = U256::from_big_endian(&compact[..32]);
        inner.signature_s = U256::from_big_endian(&compact[32..64]);
    }
    tx
}

// ============================================================================
// Lightweight In-Memory VmDatabase for Direct LEVM Arithmetic / EIP-7623 Checks
// ============================================================================

#[derive(Clone, Default)]
struct MemVmDb {
    accounts: BTreeMap<Address, (ethrex_common::types::AccountInfo, BTreeMap<H256, U256>)>,
    codes: BTreeMap<H256, Code>,
    chain_config: ChainConfig,
}

impl LevmDatabase for MemVmDb {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        Ok(self
            .accounts
            .get(&address)
            .map(|(info, _)| AccountState {
                nonce: info.nonce,
                balance: info.balance,
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: info.code_hash,
            })
            .unwrap_or_default())
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        Ok(self
            .accounts
            .get(&address)
            .and_then(|(_, st)| st.get(&key).copied())
            .unwrap_or_default())
    }

    fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(self.chain_config)
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        Ok(self.codes.get(&code_hash).cloned().unwrap_or_default())
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        Ok(CodeMetadata {
            length: self
                .codes
                .get(&code_hash)
                .map_or(0, |c| u64::try_from(c.len()).unwrap_or(0)),
        })
    }
}

fn to_raddr(a: Address) -> RAddress {
    RAddress::from(a.0)
}

fn from_raddr(a: RAddress) -> Address {
    Address::from_slice(a.as_slice())
}

fn to_ru256(v: U256) -> RU256 {
    RU256::from_be_bytes(v.to_big_endian())
}

/// A transaction's fee cap as revm takes it.
fn fee_cap(v: U256) -> u128 {
    u128::try_from(v).expect("test fee caps are below 2^128")
}

fn from_ru256(v: RU256) -> U256 {
    U256::from_big_endian(&v.to_be_bytes::<32>())
}

fn to_rb256(h: H256) -> RB256 {
    RB256::from(h.0)
}

/// Build an EVM bytecode snippet that executes one arithmetic opcode on calldata words
/// `(a, b, [c])` and returns the 32-byte result via `RETURN(0, 32)`.
fn arith_opcode_bytecode(opcode: u8, ternary: bool) -> Bytes {
    let mut a = Asm::new();
    if ternary {
        // Stack for ADDMOD(a, b, m) / MULMOD(a, b, m): push m, push b, push a -> top is a!
        a.push1(64).op(0x35); // m
        a.push1(32).op(0x35); // b
        a.push1(0).op(0x35); // a
    } else {
        // Stack for op(a, b): push b, push a -> top is a!
        a.push1(32).op(0x35); // b
        a.push1(0).op(0x35); // a
    }
    a.op(opcode);
    a.push1(0).op(0x52); // MSTORE(0, res)
    a.push1(32).push1(0).op(0xf3); // RETURN(0, 32)
    a.finish()
}

fn run_levm_single_call(
    code: &Bytes,
    calldata: Vec<u8>,
    fork: Fork,
    gas_limit: u64,
) -> Result<(bool, u64, Bytes), String> {
    let caller = Address::repeat_byte(0xa1);
    let target = Address::repeat_byte(0xa2);
    let deployed = Code::from_bytecode(code.clone(), &NativeCrypto);
    let mut db = MemVmDb::default();
    db.codes.insert(deployed.hash, deployed.clone());
    db.accounts.insert(
        caller,
        (
            ethrex_common::types::AccountInfo {
                nonce: 0,
                balance: U256::from(10u128.pow(20)),
                code_hash: *EMPTY_KECCAK_HASH,
            },
            BTreeMap::new(),
        ),
    );
    db.accounts.insert(
        target,
        (
            ethrex_common::types::AccountInfo {
                nonce: 1,
                balance: U256::zero(),
                code_hash: deployed.hash,
            },
            BTreeMap::new(),
        ),
    );
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: U256::one(),
        max_fee_per_gas: U256::from(100u64),
        gas_limit,
        to: TxKind::Call(target),
        value: U256::zero(),
        data: Bytes::from(calldata),
        ..Default::default()
    });
    let env = Environment {
        origin: caller,
        gas_limit,
        config: EVMConfig::new(fork, Default::default()),
        block_number: 1,
        coinbase: FEE_RECIPIENT,
        timestamp: 1_790_000_000,
        prev_randao: Some(H256::zero()),
        chain_id: U256::one(),
        base_fee_per_gas: U256::from(10u64),
        gas_price: U256::from(11u64),
        block_excess_blob_gas: Some(0),
        block_blob_gas_used: Some(0),
        tx_blob_hashes: vec![],
        tx_max_fee_per_blob_gas: None,
        tx_max_fee_per_gas: Some(U256::from(100u64)),
        tx_max_priority_fee_per_gas: Some(U256::one()),
        tx_nonce: 0,
        block_gas_limit: 30_000_000,
        difficulty: U256::zero(),
        is_privileged: false,
        fee_token: None,
        disable_balance_check: false,
        disable_execution_gas_cap: false,
        disable_nonce_check: false,
        ..Default::default()
    };
    let mut gen_db = GeneralizedDatabase::new(Arc::new(db));
    let mut vm = VM::new(
        env,
        &mut gen_db,
        &tx,
        Default::default(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .map_err(|e| format!("VM::new: {e:?}"))?;
    let report = vm.execute().map_err(|e| format!("VM::execute: {e:?}"))?;
    Ok((report.is_success(), report.gas_used, report.output))
}

fn run_revm_single_call(
    code: &Bytes,
    calldata: Vec<u8>,
    spec: SpecId,
    gas_limit: u64,
) -> (bool, u64, Vec<u8>) {
    let caller = Address::repeat_byte(0xa1);
    let target = Address::repeat_byte(0xa2);
    let mut db = CacheDB::new(EmptyDB::default());
    db.insert_account_info(
        to_raddr(caller),
        RAccountInfo {
            balance: to_ru256(U256::from(10u128.pow(20))),
            nonce: 0,
            code_hash: revm::primitives::KECCAK_EMPTY,
            code: None,
            account_id: None,
        },
    );
    let rcode = RBytecode::new_raw(RBytes::copy_from_slice(code.as_ref()));
    db.insert_account_info(
        to_raddr(target),
        RAccountInfo {
            balance: RU256::ZERO,
            nonce: 1,
            code_hash: rcode.hash_slow(),
            code: Some(rcode),
            account_id: None,
        },
    );
    let mut cfg = CfgEnv::new_with_spec(spec);
    cfg.chain_id = 1;
    let block_env = BlockEnv {
        number: RU256::from(1u64),
        beneficiary: to_raddr(FEE_RECIPIENT),
        timestamp: RU256::from(1_790_000_000u64),
        gas_limit: 30_000_000,
        basefee: 10,
        difficulty: RU256::ZERO,
        prevrandao: Some(RB256::ZERO),
        blob_excess_gas_and_price: Some(BlobExcessGasAndPrice::new(0, PRAGUE_UPDATE_FRACTION)),
        slot_num: 0,
    };
    let mut evm = Context::mainnet()
        .with_db(db)
        .with_cfg(cfg)
        .with_block(block_env)
        .build_mainnet();
    let tx_env = TxEnv {
        tx_type: 2,
        caller: to_raddr(caller),
        gas_limit,
        gas_price: 100,
        kind: RTxKind::Call(to_raddr(target)),
        value: RU256::ZERO,
        data: RBytes::from(calldata),
        nonce: 0,
        chain_id: Some(1),
        access_list: RAccessList::default(),
        gas_priority_fee: Some(1),
        blob_hashes: Vec::new(),
        max_fee_per_blob_gas: 0,
        authorization_list: Vec::new(),
    };
    let res = evm
        .transact_commit(tx_env)
        .unwrap_or_else(|e| panic!("revm single call failed: {e:?}"));
    match res {
        ExecutionResult::Success { gas, output, .. } => {
            (true, gas.tx_gas_used(), output.into_data().to_vec())
        }
        ExecutionResult::Revert { gas, output, .. } => (false, gas.tx_gas_used(), output.to_vec()),
        ExecutionResult::Halt { gas, .. } => (false, gas.tx_gas_used(), Vec::new()),
    }
}

// ============================================================================
// TEST 1: Exhaustive Consensus Arithmetic Boundary & Fuzz Oracle
// ============================================================================

#[test]
fn p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle() {
    let mut rng = SplitMix64::new(0x00c6_2026_aaaa_bbbb);

    // ------------------------------------------------------------------------
    // 1A. `fake_exponential` (u128 fast-path + U256 fallback vs BigUInt oracle)
    // ------------------------------------------------------------------------
    assert!(fake_exponential(U256::one(), U256::one(), 0).is_err());
    assert_eq!(fake_exponential(U256::MAX, U256::zero(), 1), Ok(U256::MAX));
    assert_eq!(
        fake_exponential(U256::MAX, U256::zero(), u64::MAX),
        Ok(U256::MAX)
    );
    assert_eq!(
        fake_exponential(U256::zero(), U256::MAX, 1),
        Ok(U256::zero())
    );
    assert_eq!(
        fake_exponential(U256::zero(), U256::from(u128::MAX), u64::MAX),
        Ok(U256::zero())
    );

    // Explicit u128 -> U256 spillover cliff + boundary factors/numerators/denominators!
    let boundary_factors = [
        U256::zero(),
        U256::one(),
        U256::from(2u64),
        U256::from(u64::MAX),
        U256::from(u128::MAX - 1),
        U256::from(u128::MAX),
        U256::from(u128::MAX) + U256::one(),
        U256::one() << 200,
    ];
    let boundary_numerators = [
        U256::zero(),
        U256::one(),
        U256::from(131_072u64),
        U256::from(CANCUN_UPDATE_FRACTION),
        U256::from(PRAGUE_UPDATE_FRACTION),
        U256::from(PRAGUE_UPDATE_FRACTION * 50), // crosses u128 mid-Taylor loop -> U256 fallback!
        U256::from(PRAGUE_UPDATE_FRACTION * 100), // high U256 output (> 2^140)
        U256::from(PRAGUE_UPDATE_FRACTION * 175), // near U256::MAX (> 2^250)
        U256::from(PRAGUE_UPDATE_FRACTION * 200), // overflows U256 -> Err
        U256::from(u64::MAX),
        U256::from(u128::MAX),
    ];
    let boundary_denoms = [
        1u64,
        2,
        100,
        CANCUN_UPDATE_FRACTION,
        PRAGUE_UPDATE_FRACTION,
        8_346_193,  // BPO1
        11_684_671, // BPO2
        u64::MAX,
    ];
    let mut small_u128_outputs = 0usize;
    let mut wide_u256_outputs = 0usize;
    let mut overflow_errors = 0usize;
    for &f in &boundary_factors {
        for &n in &boundary_numerators {
            for &d in &boundary_denoms {
                let got = fake_exponential(f, n, d).ok();
                let exp = oracle_fake_exponential_u256(f, n, d);
                assert_eq!(
                    got, exp,
                    "fake_exponential diverged for factor={f:#x}, num={n:#x}, denom={d}"
                );
                match got {
                    Some(v) if v > U256::from(u128::MAX) => wide_u256_outputs += 1,
                    Some(_) => small_u128_outputs += 1,
                    None => overflow_errors += 1,
                }
            }
        }
    }
    assert!(
        small_u128_outputs > 100 && wide_u256_outputs > 10 && overflow_errors > 50,
        "boundary sweep must cover <= u128::MAX outputs ({small_u128_outputs}), > u128::MAX U256 outputs ({wide_u256_outputs}), and U256 overflows ({overflow_errors})"
    );

    // Verify exact `ethrex-guest-v2` / EELS high-excess Amsterdam vectors that previously failed
    // on `U256` intermediate overflow even though the final blob gas price fits in `U256`!
    for (excess, expected_hex) in [
        (
            2_000_000_000u64,
            "7a9f19b74dbc094c6231e23741ccee6aef097c08e70dba49dded7f703d1dc9",
        ),
        (
            2_040_997_583u64,
            "ffffff7684092a7f6bcd745ba5121492190a763bdb8f404769d70926ee50327",
        ),
        (
            2_040_997_584u64,
            "1000000e618c1d68663bd3d04834805a0bac366b2cace7628dbd3fc583e60f15",
        ),
    ] {
        let expected =
            U256::from_str_radix(expected_hex, 16).unwrap_or_else(|e| panic!("hex parse: {e}"));
        assert_eq!(
            fake_exponential(U256::one(), U256::from(excess), 11_684_671),
            Ok(expected),
            "fake_exponential Amsterdam high-excess vector mismatch at excess={excess}"
        );
        assert_eq!(
            oracle_fake_exponential_u256(U256::one(), U256::from(excess), 11_684_671),
            Some(expected)
        );
    }
    assert!(fake_exponential(U256::one(), U256::from(3_000_000_000u64), 11_684_671).is_err());

    // 5,000 seeded random inputs across u128 fast-path, u128->U512 cliff, and U256 overflow!
    for i in 0..5_000usize {
        let d = match i % 5 {
            0 => PRAGUE_UPDATE_FRACTION,
            1 => CANCUN_UPDATE_FRACTION,
            2 => (rng.next_u64() % 1_000_000) + 1,
            3 => rng.next_u64().max(1),
            _ => (rng.next_u64() % 256) + 1,
        };
        let f = match i % 4 {
            0 => U256::one(),
            1 => U256::from(rng.next_u64()),
            2 => U256::from((u128::from(rng.next_u64()) << 64) | u128::from(rng.next_u64())),
            _ => U256::from(rng.next_u64() % 1_000_000),
        };
        let mult = rng.next_u64() % 190;
        let rem = rng.next_u64() % d;
        let n = U256::from(u128::from(mult) * u128::from(d) + u128::from(rem));
        assert_eq!(
            fake_exponential(f, n, d).ok(),
            oracle_fake_exponential_u256(f, n, d),
            "seeded fake_exponential mismatch at i={i}: f={f:#x} n={n:#x} d={d}"
        );
    }

    // ------------------------------------------------------------------------
    // 1B. EIP-1559 `calculate_base_fee_per_gas` vs BigUInt oracle (3,000 cases)
    // ------------------------------------------------------------------------
    let max_gl = ORACLE_MAX_GAS_LIMIT;
    let bf_boundaries: &[(u64, u64, u64, u64, u64)] = &[
        (30_000_000, 30_000_000, 15_000_000, 1_000_000_000, 2),
        (30_000_000, 30_000_000, 15_000_001, 1, 2), // min delta == 1!
        (30_000_000, 30_000_000, 14_999_999, 1, 2), // floor delta == 0 -> stays 1
        (30_000_000, 30_000_000, 0, 1_000_000_000, 2),
        (30_000_000, 30_000_000, 30_000_000, 1_000_000_000, 2),
        (30_000_000, 30_000_000, 30_000_000, u64::MAX, 2), // overflow -> None
        (4_999, 5_000, 2_500, 100, 2),                     // below GAS_LIMIT_MINIMUM -> None
        (5_000, 5_000, 2_500, 100, 2),                     // exact GAS_LIMIT_MINIMUM
        (30_000_000 + (30_000_000 / 1024), 30_000_000, 0, 100, 2), // exact upper bound -> None
        (30_000_000 + (30_000_000 / 1024) - 1, 30_000_000, 0, 100, 2), // upper - 1 -> Some
        (30_000_000 - (30_000_000 / 1024), 30_000_000, 0, 100, 2), // exact lower bound -> None
        (30_000_000 - (30_000_000 / 1024) + 1, 30_000_000, 0, 100, 2), // lower + 1 -> Some
        // Regression checks for Bug #3 (`check_gas_limit` near u64::MAX & zero target/elasticity)
        (u64::MAX, u64::MAX - 10, (u64::MAX - 10) / 2, 100, 2), // past the ceiling -> None
        (u64::MAX, u64::MAX, u64::MAX, 1_000, 2),
        // The `2^63 - 1` ceiling, which is valid itself: 5,000+ EF blocks use it.
        (max_gl, max_gl, 0, 1_000, 2),
        (max_gl, max_gl - 10, max_gl - 10, 1_000, 2),
        (max_gl + 1, max_gl, 0, 1_000, 2), // -> None
        (max_gl, max_gl + 1, 0, 1_000, 2), // a parent past it can come back down
        // The highest parent whose range reaches the ceiling, and the one after -> None.
        (max_gl, 9_232_388_040_800_870_406, 0, 1_000, 2),
        (max_gl, 9_232_388_040_800_870_407, 0, 1_000, 2),
        (30_000_000, 30_000_000, 0, 100, 0), // zero elasticity -> None
        (5_000, 5_000, 0, 100, 5_001), // passes check_gas_limit, hits parent_gas_target == 0 -> None
    ];
    for &(b_gl, p_gl, p_used, p_fee, el) in bf_boundaries {
        assert_eq!(
            calculate_base_fee_per_gas(b_gl, p_gl, p_used, p_fee, el),
            oracle_base_fee_per_gas(b_gl, p_gl, p_used, p_fee, el),
            "base_fee boundary mismatch: b_gl={b_gl} p_gl={p_gl} p_used={p_used} p_fee={p_fee} el={el}"
        );
    }
    // The ceiling is reached and not crossed: without these the table could be all `None`.
    assert!(calculate_base_fee_per_gas(max_gl, max_gl, 0, 1_000, 2).is_some());
    assert!(calculate_base_fee_per_gas(max_gl + 1, max_gl, 0, 1_000, 2).is_none());
    for i in 0..3_000usize {
        let p_gl = match i % 6 {
            0 if i % 4 == 0 => u64::MAX - (rng.next_u64() % 100_000),
            0 => max_gl - 50_000 + (rng.next_u64() % 100_000),
            1 => 5_000 + (rng.next_u64() % 5_000),
            _ => 5_000 + (rng.next_u64() % 100_000_000),
        };
        let adj = (p_gl / GAS_LIMIT_ADJUSTMENT_FACTOR).max(1);
        let b_gl = match i % 5 {
            0 => p_gl.saturating_add(rng.next_u64() % adj),
            1 => p_gl.saturating_sub(rng.next_u64() % adj),
            2 => p_gl.saturating_add(adj),
            3 => p_gl.saturating_sub(adj),
            _ => p_gl,
        };
        let p_used = rng.next_u64() % (p_gl.saturating_add(1).max(1));
        let p_fee = if i % 10 == 0 {
            u64::MAX - (rng.next_u64() % 1_000)
        } else {
            rng.next_u64() % 1_000_000_000_000
        };
        assert_eq!(
            calculate_base_fee_per_gas(b_gl, p_gl, p_used, p_fee, ELASTICITY_MULTIPLIER),
            oracle_base_fee_per_gas(b_gl, p_gl, p_used, p_fee, ELASTICITY_MULTIPLIER),
            "seeded base_fee mismatch at i={i}"
        );
    }

    // ------------------------------------------------------------------------
    // 1C. EIP-4844 / EIP-7918 `excess_blob_gas` vs BigUInt oracle (2,000 cases)
    // ------------------------------------------------------------------------
    let schedules = [
        (
            Fork::Cancun,
            ForkBlobSchedule {
                base_fee_update_fraction: CANCUN_UPDATE_FRACTION,
                target: 3,
                max: 6,
            },
        ),
        (
            Fork::Prague,
            ForkBlobSchedule {
                base_fee_update_fraction: PRAGUE_UPDATE_FRACTION,
                target: 6,
                max: 9,
            },
        ),
        (
            Fork::Osaka,
            ForkBlobSchedule {
                base_fee_update_fraction: PRAGUE_UPDATE_FRACTION,
                target: 6,
                max: 9,
            },
        ),
        (
            Fork::Amsterdam,
            ForkBlobSchedule {
                base_fee_update_fraction: 11_684_671,
                target: 14,
                max: 21,
            },
        ),
    ];
    for &(fork, schedule) in &schedules {
        let max_blob_gas = u64::from(schedule.max) * u64::from(GAS_PER_BLOB);
        // Non-max above-target blob gas (`target + 1` blobs) so EIP-7918 reserve branch and normal
        // branch return STRICTLY DISTINCT values (at `max` blobs the two formulas algebraically coincide!).
        let above_target_blob_gas = u64::from(schedule.target + 1) * u64::from(GAS_PER_BLOB);
        // Critical EIP-7918 boundaries: exact crossover, high excess where `fake_exponential`
        // overflows U256, and Osaka EELS intermediate `u64` overflows!
        for &(pe, pbu, pbf) in &[
            (0u64, 0u64, 1_000_000_000u64),
            (0, max_blob_gas, 1_000_000_000),
            (0, above_target_blob_gas, 1_000_000_000),
            (
                u64::from(schedule.target) * u64::from(GAS_PER_BLOB),
                0,
                100_000_000_000,
            ),
            (100_000_000, above_target_blob_gas, 1_000_000_000),
            (100_000_000, above_target_blob_gas, 100_000_000_000),
            // Exact crossover where blob_fee(0) == 1 -> GAS_PER_BLOB * 1 = 131_072 = 8192 * 16:
            // pbf == 16 -> 131_072 > 131_072 is FALSE; pbf == 17 -> 139_264 > 131_072 is TRUE!
            (0, above_target_blob_gas, 16),
            (0, above_target_blob_gas, 17),
            // Regression checks for Bug #2 (high excess U256 overflow must NOT invert EIP-7918!)
            (850_000_000, above_target_blob_gas, u64::MAX),
            (1_000_000_000, above_target_blob_gas, 1_000_000_000),
            (2_500_000_000, above_target_blob_gas, u64::MAX),
            // EELS intermediate `u64` overflow checks (`pe + pbu` and `pbu * (max - target)`):
            (u64::MAX - 10, 20, 1_000_000_000),
            (0, (u64::MAX / 2) + 1, u64::MAX),
            (u64::MAX, max_blob_gas, 1_000_000_000),
        ] {
            let parent = BlockHeader {
                excess_blob_gas: Some(pe),
                blob_gas_used: Some(pbu),
                base_fee_per_gas: Some(pbf),
                ..Default::default()
            };
            let got = calc_excess_blob_gas(&parent, schedule, fork);
            let exp = oracle_excess_blob_gas(pe, pbu, pbf, schedule, fork);
            assert_eq!(
                got, exp,
                "excess_blob_gas boundary mismatch: fork={fork:?} pe={pe} pbu={pbu} pbf={pbf}"
            );
        }
        // Explicitly assert the Osaka+ reserve crossover (`pbf = 16` vs `pbf = 17`) is non-vacuous!
        if fork >= Fork::Osaka {
            let at_16 = calc_excess_blob_gas(
                &BlockHeader {
                    excess_blob_gas: Some(0),
                    blob_gas_used: Some(above_target_blob_gas),
                    base_fee_per_gas: Some(16),
                    ..Default::default()
                },
                schedule,
                fork,
            );
            let at_17 = calc_excess_blob_gas(
                &BlockHeader {
                    excess_blob_gas: Some(0),
                    blob_gas_used: Some(above_target_blob_gas),
                    base_fee_per_gas: Some(17),
                    ..Default::default()
                },
                schedule,
                fork,
            );
            assert_ne!(
                at_16, at_17,
                "{fork:?} EIP-7918 crossover with non-max blobs must produce distinct normal vs reserve values"
            );
        }
        // 500 seeded random tests per fork (= 2,000 total)
        for i in 0..500usize {
            let pe = match i % 5 {
                0 => rng.next_u64() % 50_000_000,
                1 => 700_000_000 + (rng.next_u64() % 600_000_000),
                2 => rng.next_u64() % 2_000_000_000,
                _ => rng.next_u64() % 200_000_000,
            };
            let blobs = rng.next_u64() % (u64::from(schedule.max) + 1);
            let pbu = blobs * u64::from(GAS_PER_BLOB);
            let pbf = rng.next_u64() % 1_000_000_000_000;
            let parent = BlockHeader {
                excess_blob_gas: Some(pe),
                blob_gas_used: Some(pbu),
                base_fee_per_gas: Some(pbf),
                ..Default::default()
            };
            let got = calc_excess_blob_gas(&parent, schedule, fork);
            let exp = oracle_excess_blob_gas(pe, pbu, pbf, schedule, fork);
            assert_eq!(
                got, exp,
                "seeded excess_blob_gas mismatch fork={fork:?} i={i} pe={pe} pbu={pbu} pbf={pbf}"
            );
        }
    }

    // An invalid schedule has no excess blob gas, on every fork and also below the target.
    for (base_fee_update_fraction, max, target) in [(0, 9, 6), (1, 6, 7), (1, 0, 0)] {
        let schedule = ForkBlobSchedule {
            base_fee_update_fraction,
            max,
            target,
        };
        for fork in [Fork::Cancun, Fork::Osaka] {
            for pe in [0, 10_000_000] {
                let parent = BlockHeader {
                    excess_blob_gas: Some(pe),
                    blob_gas_used: Some(0),
                    base_fee_per_gas: Some(1_000_000_000),
                    ..Default::default()
                };
                assert_eq!(
                    oracle_excess_blob_gas(pe, 0, 1_000_000_000, schedule, fork),
                    None
                );
                assert_eq!(calc_excess_blob_gas(&parent, schedule, fork), None);
            }
        }
    }

    // Dedicated Bug #2 sub-case where `fake_exponential` SUCCEEDS (`Ok(fee)`) while
    // `U256::from(GAS_PER_BLOB) * fee` overflows `U256`: `e^170 < 2^256`, `2^17 * e^170 > 2^256`!
    {
        let high_fee = fake_exponential(U256::one(), U256::from(170u64), 1)
            .unwrap_or_else(|e| panic!("fake_exponential(1, 170, 1) must fit in U256: {e}"));
        assert!(
            U256::from(GAS_PER_BLOB).checked_mul(high_fee).is_none(),
            "fixture must specifically trigger GAS_PER_BLOB * fee U256 overflow"
        );
        let unit_schedule = ForkBlobSchedule {
            base_fee_update_fraction: 1,
            target: 6,
            max: 9,
        };
        let pbu = 7 * u64::from(GAS_PER_BLOB);
        let parent = BlockHeader {
            excess_blob_gas: Some(170),
            blob_gas_used: Some(pbu),
            base_fee_per_gas: Some(u64::MAX),
            ..Default::default()
        };
        let got = calc_excess_blob_gas(&parent, unit_schedule, Fork::Osaka);
        let exp = oracle_excess_blob_gas(170, pbu, u64::MAX, unit_schedule, Fork::Osaka);
        assert_eq!(got, exp);
        assert_eq!(got, Some(170 + u64::from(GAS_PER_BLOB)));
    }

    // ------------------------------------------------------------------------
    // 1D. EIP-7623 Calldata Floor, EIP-7825 Tx Gas Cap, EIP-7934 RLP Size,
    //     and EIP-4844 `verify_blob_gas_usage` 32,768-blob u32 wrap regression!
    // ------------------------------------------------------------------------
    let stop_code = Bytes::from_static(&[0x00]);
    for fork in [Fork::Prague, Fork::Osaka] {
        // 100 zero bytes + 50 nonzero bytes -> tokens = 100 + 4*50 = 300
        // EIP-7623 floor = 21_000 + 10 * 300 = 24_000; standard intrinsic = 21_000 + 4*100 + 16*50 = 22_200.
        let mut cd = vec![0u8; 100];
        cd.extend(std::iter::repeat_n(0xaa_u8, 50));
        let expected_floor = 21_000u64 + 10 * (100 + 4 * 50);
        // Exact gas_limit == floor - 1 MUST fail EIP-7623 validation!
        let err = run_levm_single_call(&stop_code, cd.clone(), fork, expected_floor - 1)
            .expect_err("gas_limit == floor - 1 MUST be rejected by EIP-7623!");
        assert!(
            err.contains("IntrinsicGasBelowFloorGasCost"),
            "{fork:?}: expected IntrinsicGasBelowFloorGasCost, got {err}"
        );
        // Exact gas_limit == floor MUST succeed and bill exact `expected_floor` (matching revm)!
        let (ok, gas_used, _) = run_levm_single_call(&stop_code, cd.clone(), fork, expected_floor)
            .unwrap_or_else(|e| panic!("{fork:?} exact floor failed: {e}"));
        let spec = if fork == Fork::Prague {
            SpecId::PRAGUE
        } else {
            SpecId::OSAKA
        };
        let (r_ok, r_gas, _) = run_revm_single_call(&stop_code, cd, spec, expected_floor);
        assert!(ok && r_ok);
        assert_eq!(gas_used, expected_floor);
        assert_eq!(gas_used, r_gas, "{fork:?} EIP-7623 floor gas != revm!");
    }

    // EIP-7825 Osaka exact tx gas cap (`16_777_216` accepted vs `16_777_217` rejected) &
    // EIP-7934 Osaka `MAX_RLP_BLOCK_SIZE` + Bug #4 (`32_768` blobs u32 overflow)!
    {
        let osaka_cfg = ChainConfig {
            chain_id: 1,
            london_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            osaka_time: Some(0),
            ..Default::default()
        };
        let parent = BlockHeader {
            number: 0,
            gas_limit: 30_000_000,
            timestamp: 1,
            base_fee_per_gas: Some(10),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        let mk_osaka_blk = |txs: Vec<Transaction>| {
            let mut hdr = BlockHeader {
                parent_hash: parent.hash(),
                ommers_hash: *DEFAULT_OMMERS_HASH,
                number: 1,
                gas_limit: 30_000_000,
                timestamp: 13,
                base_fee_per_gas: calculate_base_fee_per_gas(30_000_000, 30_000_000, 0, 10, 2),
                withdrawals_root: Some(*EMPTY_TRIE_HASH),
                blob_gas_used: Some(0),
                excess_blob_gas: Some(0),
                parent_beacon_block_root: Some(H256::zero()),
                requests_hash: Some(compute_requests_hash(&[])),
                ..Default::default()
            };
            hdr.transactions_root = compute_transactions_root(&txs, &NativeCrypto);
            Block::new(
                hdr,
                BlockBody {
                    transactions: txs,
                    ommers: vec![],
                    withdrawals: Some(vec![]),
                },
            )
        };
        let tx_at_cap = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            gas_limit: POST_OSAKA_GAS_LIMIT_CAP,
            ..Default::default()
        });
        assert!(
            validate_block_pre_execution(&mk_osaka_blk(vec![tx_at_cap]), &parent, &osaka_cfg, 2)
                .is_ok(),
            "EIP-7825 tx at exact 16_777_216 gas cap must pass pre-execution validation"
        );
        let tx_over_cap = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            gas_limit: POST_OSAKA_GAS_LIMIT_CAP + 1,
            ..Default::default()
        });
        assert!(
            matches!(
                validate_block_pre_execution(
                    &mk_osaka_blk(vec![tx_over_cap]),
                    &parent,
                    &osaka_cfg,
                    2
                ),
                Err(InvalidBlockError::InvalidTransaction(_))
            ),
            "EIP-7825 tx at 16_777_217 must be rejected!"
        );
        // EIP-7934: exact `MAX_RLP_BLOCK_SIZE` MUST pass and `MAX_RLP_BLOCK_SIZE + 1` MUST reject!
        let max_rlp_usize = usize::try_from(MAX_RLP_BLOCK_SIZE).unwrap_or(0);
        let mk_sized_blk = |data_len: usize| {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                gas_limit: 100_000,
                data: Bytes::from(vec![0x55u8; data_len]),
                ..Default::default()
            });
            mk_osaka_blk(vec![tx])
        };
        let probe_len = max_rlp_usize - 2_048;
        let probe_rlp_len = mk_sized_blk(probe_len).length();
        let exact_data_len = probe_len + (max_rlp_usize - probe_rlp_len);
        let exact_blk = mk_sized_blk(exact_data_len);
        assert_eq!(
            exact_blk.length(),
            max_rlp_usize,
            "EIP-7934 exact-boundary fixture must have RLP length == MAX_RLP_BLOCK_SIZE"
        );
        assert!(
            validate_block_pre_execution(&exact_blk, &parent, &osaka_cfg, 2).is_ok(),
            "EIP-7934 block at exact MAX_RLP_BLOCK_SIZE must be accepted"
        );
        let over_blk = mk_sized_blk(exact_data_len + 1);
        assert_eq!(
            over_blk.length(),
            max_rlp_usize + 1,
            "EIP-7934 over-boundary fixture must have RLP length == MAX_RLP_BLOCK_SIZE + 1"
        );
        assert!(
            matches!(
                validate_block_pre_execution(&over_blk, &parent, &osaka_cfg, 2),
                Err(InvalidBlockError::MaximumRlpSizeExceeded(limit, actual))
                    if limit == MAX_RLP_BLOCK_SIZE && actual == MAX_RLP_BLOCK_SIZE + 1
            ),
            "EIP-7934 block at MAX_RLP_BLOCK_SIZE + 1 must fail with MaximumRlpSizeExceeded!"
        );
        // Bug #4 regression: 32,768 blobs (2^32 blob gas!) must cleanly return Err, never panic/wrap!
        let wrap_blob_tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id: 1,
            gas: 100_000,
            blob_versioned_hashes: vec![H256::zero(); 32_768],
            ..Default::default()
        });
        assert!(matches!(
            verify_blob_gas_usage(&mk_osaka_blk(vec![wrap_blob_tx]), &osaka_cfg),
            Err(InvalidBlockError::ExceededMaxBlobGasPerBlock)
        ));
    }

    // ------------------------------------------------------------------------
    // 1E. `u256_div::{div, rem, add_mod, mul_mod}` (10,000+ cases vs BigUInt)
    //     + Live LEVM vs `revm 43.0.3` for ALL 8 EVM Arithmetic Opcodes!
    // ------------------------------------------------------------------------
    let bn254_fr = U256([
        0x43e1_f593_f000_0001,
        0x2833_e848_79b9_7091,
        0xb850_45b6_8181_585d,
        0x3064_4e72_e131_a029,
    ]);
    let bn254_fq = U256([
        0x3c20_8c16_d87c_fd47,
        0x9781_6a91_6871_ca8d,
        0xb850_45b6_8181_585d,
        0x3064_4e72_e131_a029,
    ]);
    let i256_min = U256::one() << 255;
    let critical_words = [
        U256::zero(),
        U256::one(),
        U256::from(2u64),
        U256::from(u64::MAX),
        U256::from(u64::MAX) + U256::one(),
        U256::from(u128::MAX),
        U256::from(u128::MAX) + U256::one(),
        (U256::one() << 192) - U256::one(),
        U256::one() << 192,
        bn254_fr - U256::one(),
        bn254_fr,
        bn254_fr + U256::one(),
        bn254_fq - U256::one(),
        bn254_fq,
        bn254_fq + U256::one(),
        i256_min - U256::one(),
        i256_min,
        i256_min + U256::one(),
        U256::MAX - U256::one(),
        U256::MAX,
    ];
    let check_u256_div_all = |a: U256, b: U256, m: U256| {
        let ba = BigUInt::from_u256(a);
        let bb = BigUInt::from_u256(b);
        let bm = BigUInt::from_u256(m);
        let (exp_q, exp_r) = if b.is_zero() {
            (U256::zero(), U256::zero())
        } else {
            let (q, r) = ba.div_rem(&bb);
            (
                q.to_u256().unwrap_or_else(|| panic!("q overflow")),
                r.to_u256().unwrap_or_else(|| panic!("r overflow")),
            )
        };
        assert_eq!(u256_div::div(a, b), exp_q, "u256_div::div {a:#x} / {b:#x}");
        assert_eq!(u256_div::rem(a, b), exp_r, "u256_div::rem {a:#x} % {b:#x}");
        let exp_addmod = if m.is_zero() {
            U256::zero()
        } else {
            ba.add(&bb)
                .div_rem(&bm)
                .1
                .to_u256()
                .unwrap_or_else(|| panic!("addmod overflow"))
        };
        assert_eq!(
            u256_div::add_mod(a, b, m),
            exp_addmod,
            "add_mod({a:#x}, {b:#x}, {m:#x})"
        );
        let exp_mulmod = if m.is_zero() {
            U256::zero()
        } else {
            ba.mul(&bb)
                .div_rem(&bm)
                .1
                .to_u256()
                .unwrap_or_else(|| panic!("mulmod overflow"))
        };
        assert_eq!(
            u256_div::mul_mod(a, b, m),
            exp_mulmod,
            "mul_mod({a:#x}, {b:#x}, {m:#x})"
        );
    };
    for &a in &critical_words {
        for &b in &critical_words {
            check_u256_div_all(a, b, bn254_fr);
            check_u256_div_all(a, b, bn254_fq);
            check_u256_div_all(a, b, b);
        }
    }
    for i in 0..10_000usize {
        let a = rng.next_u256();
        let b = rng.next_u256();
        let m = match i % 5 {
            0 => bn254_fr,
            1 => bn254_fq,
            _ => rng.next_u256(),
        };
        check_u256_div_all(a, b, m);
    }

    // Live LEVM vs `revm 43.0.3` EVM bytecode parity for DIV, SDIV, MOD, SMOD, ADDMOD, MULMOD, EXP, SIGNEXTEND!
    let ops: &[(u8, bool, &str)] = &[
        (0x04, false, "DIV"),
        (0x05, false, "SDIV"),
        (0x06, false, "MOD"),
        (0x07, false, "SMOD"),
        (0x08, true, "ADDMOD"),
        (0x09, true, "MULMOD"),
        (0x0a, false, "EXP"),
        (0x0b, false, "SIGNEXTEND"),
    ];
    let vm_triples: Vec<(U256, U256, U256)> = vec![
        (U256::zero(), U256::zero(), U256::zero()),
        (i256_min, U256::MAX, bn254_fr), // SDIV(i256::MIN, -1) == i256::MIN; SMOD == 0!
        (U256::MAX, i256_min, bn254_fq),
        (U256::from(2u64), U256::from(255u64), U256::MAX),
        (U256::from(2u64), U256::from(256u64), U256::MAX),
        (U256::from(31u64), U256::MAX, U256::one()),
        (U256::from(0u64), U256::from(0x80u64), U256::one()),
        (U256::from(0u64), U256::from(0x7fu64), U256::one()),
        (U256::from(30u64), i256_min >> 8, bn254_fr),
        (U256::from(32u64), U256::from(0x80u64), bn254_fq),
        (U256::MAX, U256::MAX, U256::MAX),
        (U256::MAX, U256::from(2u64), bn254_fr),
    ];
    for &(opcode, ternary, name) in ops {
        let code = arith_opcode_bytecode(opcode, ternary);
        for (idx, &(a, b, c)) in vm_triples.iter().enumerate() {
            let mut cd = Vec::with_capacity(if ternary { 96 } else { 64 });
            cd.extend_from_slice(&a.to_big_endian());
            cd.extend_from_slice(&b.to_big_endian());
            if ternary {
                cd.extend_from_slice(&c.to_big_endian());
            }
            let (l_ok, l_gas, l_out) =
                run_levm_single_call(&code, cd.clone(), Fork::Osaka, 200_000)
                    .unwrap_or_else(|e| panic!("LEVM {name} case {idx}: {e}"));
            let (r_ok, r_gas, r_out) = run_revm_single_call(&code, cd, SpecId::OSAKA, 200_000);
            assert_eq!(
                (l_ok, l_gas, l_out.as_ref()),
                (r_ok, r_gas, r_out.as_slice()),
                "LEVM vs revm divergence on {name} case {idx} (a={a:#x}, b={b:#x}, c={c:#x})"
            );
            assert!(l_ok && l_out.len() == 32);
        }
    }
}

// ============================================================================
// TEST 2: Full-Stack Prague & Osaka `EthrexDB v6` ≡ `in-memory MPT` ≡ `ethrex-guest`
//         ≡ `revm 43.0.3` Parity + 7 Adversarial Witness Corruption Attacks
// ============================================================================

const FEATURE_CONTRACT_ADDR: Address = Address::repeat_byte(0x41);
const EIP7702_DELEGATE_ADDR: Address = Address::repeat_byte(0x43);
const PREEXIST_SD_ADDR: Address = Address::repeat_byte(0x44);
const PREEXIST_SD_TARGET: Address = Address::repeat_byte(0x45);
const PREFUNDED_FACTORY_ADDR: Address = Address::repeat_byte(0x46);
const DEPOSIT_SIM_ADDR: Address = Address::repeat_byte(0x47);
const BLOCKHASH_READER_ADDR: Address = Address::repeat_byte(0x48);
const PRECOMPILE_CALLER_ADDR: Address = Address::repeat_byte(0x49);

/// Contract covering same-namespace `TSTORE`/`TLOAD` + nested self-call revert rollback +
/// `CREATE2` + `BLOBHASH(0)` + `BLOBBASEFEE` + `SSTORE` zero<->nonzero:
/// - `mode == 0`: `TSTORE(1, 0xbeef)`, self-call `CALL(ADDRESS, mode=2)` (which executes
///   `TSTORE(1, 0xbad0)` in the SAME contract's transient-storage namespace and reverts!),
///   `SSTORE(6, call_ok)` (must be `0`!), `SSTORE(1, TLOAD(1))` (must still be `0xbeef`!),
///   `SSTORE(2, BLOBHASH(0))`, `SSTORE(3, BLOBBASEFEE)`, deploy `CREATE2` salt=7 -> `SSTORE(4, child)`.
/// - `mode == 1`: `SSTORE(1, 0)` (nonzero -> zero wipe!) + `SSTORE(5, 0x9999)`.
/// - `mode == 2`: `TSTORE(1, 0xbad0)` + `REVERT(0, 0)`.
fn feature_contract_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0).op(0x35); // [mode]
    a.op(0x80).op(0x15); // [mode, mode == 0]
    let mode0_pos = a.pc() + 1;
    a.push2(0).op(0x57);
    a.op(0x80).push1(2).op(0x14); // [mode, mode == 2]
    let mode2_pos = a.pc() + 1;
    a.push2(0).op(0x57);

    // mode == 1: clear slot 1 -> 0, set slot 5 = 0x9999
    a.op(0x50);
    a.push1(0).push1(1).op(0x55);
    a.push2(0x9999).push1(5).op(0x55);
    a.op(0x00);

    // mode == 2 (re-entrant self-call): overwrite SAME contract's transient slot 1 and revert!
    let mode2_pc = a.pc();
    a.op(0x5b).op(0x50);
    a.push2(0xbad0).push1(1).op(0x5d); // TSTORE(1, 0xbad0)
    a.push1(0).push1(0).op(0xfd); // REVERT(0, 0)

    // mode == 0:
    let mode0_pc = a.pc();
    a.op(0x5b).op(0x50);
    a.push2(0xbeef).push1(1).op(0x5d); // TSTORE(1, 0xbeef)
    // Put `2` in mem[0..32] and self-call `ADDRESS` so mode 2 runs in the SAME transient namespace!
    a.push1(2).push1(0).op(0x52); // MSTORE(0, 2)
    a.push1(0) // retLen
        .push1(0) // retOff
        .push1(32) // argsLen
        .push1(0) // argsOff
        .push1(0) // value
        .op(0x30) // ADDRESS (self!)
        .push2(30_000) // gas
        .op(0xf1); // CALL -> [call_ok]
    a.push1(6).op(0x55); // SSTORE(6, call_ok) == 0
    a.push1(1).op(0x5c).push1(1).op(0x55); // SSTORE(1, TLOAD(1)) == 0xbeef
    a.push1(0).op(0x49).push1(2).op(0x55); // SSTORE(2, BLOBHASH(0))
    a.op(0x4a).push1(3).op(0x55); // SSTORE(3, BLOBBASEFEE)
    // CREATE2 salt=7, initcode = [0x60, 0x01, 0x60, 0x00, 0xf3] (returns 1 zero byte)
    a.push32([
        0x60, 0x01, 0x60, 0x00, 0xf3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0,
    ])
    .push1(0)
    .op(0x52);
    a.push1(7).push1(5).push1(0).push1(0).op(0xf5); // CREATE2(val=0, off=0, len=5, salt=7)
    a.push1(4).op(0x55); // SSTORE(4, child)
    a.op(0x00);

    let mode0_u16 = u16::try_from(mode0_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    let mode2_u16 = u16::try_from(mode2_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[mode0_pos..mode0_pos + 2].copy_from_slice(&mode0_u16.to_be_bytes());
    a.code[mode2_pos..mode2_pos + 2].copy_from_slice(&mode2_u16.to_be_bytes());
    a.finish()
}

/// EIP-7702 delegate: writes `CALLDATALOAD(0)` into slot `0x77` of authority and emits `LOG1`.
fn eip7702_delegate_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0).op(0x35).op(0x80).push1(0x77).op(0x55); // SSTORE(0x77, val)
    a.push1(0).op(0x52); // MSTORE(0, val)
    a.push32(H256::repeat_byte(0x77).0)
        .push1(32)
        .push1(0)
        .op(0xa1);
    a.op(0x00);
    a.finish()
}

/// Pre-existing contract that stores slot 1 = 0x55 on mode 0 and executes `SELFDESTRUCT(PREEXIST_SD_TARGET)` on mode 1.
fn preexist_sd_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0).op(0x35).op(0x15);
    let write_pos = a.pc() + 1;
    a.push1(0).op(0x57);
    a.push20(PREEXIST_SD_TARGET).op(0xff);
    let write_pc = a.pc();
    a.op(0x5b).push1(0x55).push1(1).op(0x55).op(0x00);
    a.code[write_pos] = u8::try_from(write_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// Factory that deploys `CREATE` child which immediately executes `SELFDESTRUCT(ADDRESS)` (active pruning of pre-funded child!).
fn prefunded_self_destroy_factory_code() -> Bytes {
    let init = [0x60u8, 0x42, 0x60, 0x01, 0x55, 0x30, 0xff]; // SSTORE(1, 0x42); SELFDESTRUCT(self)
    let mut word = [0u8; 32];
    word[..init.len()].copy_from_slice(&init);
    let mut a = Asm::new();
    a.push32(word).push1(0).op(0x52);
    a.push1(u8::try_from(init.len()).unwrap_or(7))
        .push1(0)
        .push1(0)
        .op(0xf0); // CREATE
    a.push1(0).op(0x55).op(0x00);
    a.finish()
}

/// Emits EIP-6110 `DEPOSIT_TOPIC` log with calldata verbatim.
fn deposit_emitter_code() -> Bytes {
    let mut a = Asm::new();
    a.op(0x36).push1(0).push1(0).op(0x37); // CALLDATACOPY(0, 0, CALLDATASIZE)
    a.push32(DEPOSIT_TOPIC.0).op(0x36).push1(0).op(0xa1); // LOG1
    a.op(0x00);
    a.finish()
}

/// Reads `BLOCKHASH(CALLDATALOAD(0))` and stores it into slot `CALLDATALOAD(0) + 1`.
fn blockhash_reader_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0).op(0x35); // [num]
    a.op(0x80).op(0x40); // [num, BLOCKHASH(num)]
    a.op(0x90).push1(1).op(0x01).op(0x55); // SSTORE(num + 1, bh)
    a.op(0x00);
    a.finish()
}

/// Calls `STATICCALL` to precompile address `addr = calldata[0..32]` with `calldata[32..]`
/// and stores `ok` at slot `(addr << 8) | 1` and `keccak(returndata)` at slot `(addr << 8) | 2`
/// so every precompile records its own non-overlapping result slots!
fn precompile_caller_code() -> Bytes {
    let mut a = Asm::new();
    // copy calldata[32..] to mem[0..]
    a.push1(32).op(0x36).op(0x03); // [in_len = CALLDATASIZE - 32]
    a.op(0x80).push1(32).push1(0).op(0x37); // CALLDATACOPY(0, 32, in_len)
    // STATICCALL(gas=60_000, addr=CALLDATALOAD(0), argsOff=0, argsLen=in_len, retOff=512, retLen=64)
    a.push1(64)
        .push2(512)
        .op(0x82) // dup in_len
        .push1(0)
        .push1(0)
        .op(0x35) // addr
        .push2(60_000)
        .op(0xfa); // [in_len, ok]
    // slot = (addr << 8) | 1
    a.push1(0).op(0x35).push1(8).op(0x1b).push1(1).op(0x17);
    a.op(0x55); // SSTORE((addr << 8) | 1, ok)
    a.op(0x3d).push1(0).push2(512).op(0x3e); // RETURNDATACOPY(512, 0, RETURNDATASIZE)
    a.op(0x3d).push2(512).op(0x20); // KECCAK256(512, RETURNDATASIZE)
    // slot = (addr << 8) | 2
    a.push1(0).op(0x35).push1(8).op(0x1b).push1(2).op(0x17);
    a.op(0x55); // SSTORE((addr << 8) | 2, keccak(ret))
    a.op(0x00);
    a.finish()
}

/// Build canonical 576-byte EIP-6110 deposit ABI payload + expected 192-byte summary.
fn build_canonical_deposit_abi(seed: u8) -> (Vec<u8>, [u8; 192]) {
    let pubkey = [seed.wrapping_add(1); 48];
    let wc = [seed.wrapping_add(2); 32];
    let amount = [seed.wrapping_add(3); 8];
    let sig = [seed.wrapping_add(4); 96];
    let index = [seed.wrapping_add(5); 8];

    let mut data = vec![0u8; 576];
    let offsets = [160u32, 256, 320, 384, 512];
    let sizes = [48u32, 32, 8, 96, 8];
    for (i, &off) in offsets.iter().enumerate() {
        data[i * 32 + 28..i * 32 + 32].copy_from_slice(&off.to_be_bytes());
    }
    let fields: [&[u8]; 5] = [&pubkey, &wc, &amount, &sig, &index];
    for ((&off, &sz), field) in offsets.iter().zip(sizes.iter()).zip(fields.iter()) {
        let base = usize::try_from(off).unwrap_or(0);
        data[base + 28..base + 32].copy_from_slice(&sz.to_be_bytes());
        data[base + 32..base + 32 + field.len()].copy_from_slice(field);
    }
    let mut summary = [0u8; 192];
    summary[0..48].copy_from_slice(&pubkey);
    summary[48..80].copy_from_slice(&wc);
    summary[80..88].copy_from_slice(&amount);
    summary[88..184].copy_from_slice(&sig);
    summary[184..192].copy_from_slice(&index);
    (data, summary)
}

#[derive(Debug, Clone)]
struct SimpleBlockHashDbError(String);
impl std::fmt::Display for SimpleBlockHashDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SimpleBlockHashDbError {}
impl DBErrorMarker for SimpleBlockHashDbError {}

#[derive(Clone, Default)]
struct SimpleBlockHashDb {
    hashes: BTreeMap<u64, RB256>,
}

impl DatabaseRef for SimpleBlockHashDb {
    type Error = SimpleBlockHashDbError;
    fn basic_ref(&self, _address: RAddress) -> Result<Option<RAccountInfo>, Self::Error> {
        Ok(None)
    }
    fn code_by_hash_ref(&self, _code_hash: RB256) -> Result<RBytecode, Self::Error> {
        Ok(RBytecode::default())
    }
    fn storage_ref(&self, _address: RAddress, _index: RU256) -> Result<RU256, Self::Error> {
        Ok(RU256::ZERO)
    }
    fn block_hash_ref(&self, number: u64) -> Result<RB256, Self::Error> {
        self.hashes
            .get(&number)
            .copied()
            .ok_or_else(|| SimpleBlockHashDbError(format!("missing block hash {number}")))
    }
}

struct RevmChainOracle {
    db: CacheDB<SimpleBlockHashDb>,
    spec: SpecId,
    chain_id: u64,
    deposit_contract: Address,
}

impl RevmChainOracle {
    fn from_genesis(genesis: &Genesis, genesis_hash: H256, spec: SpecId) -> Self {
        let mut bh = SimpleBlockHashDb::default();
        bh.hashes.insert(0, to_rb256(genesis_hash));
        let mut db = CacheDB::new(bh);
        for (&addr, gacct) in &genesis.alloc {
            let (code_hash, code) = if gacct.code.is_empty() {
                (revm::primitives::KECCAK_EMPTY, None)
            } else {
                let bc = RBytecode::new_raw(RBytes::copy_from_slice(gacct.code.as_ref()));
                (bc.hash_slow(), Some(bc))
            };
            db.insert_account_info(
                to_raddr(addr),
                RAccountInfo {
                    balance: to_ru256(gacct.balance),
                    nonce: gacct.nonce,
                    code_hash,
                    code,
                    account_id: None,
                },
            );
            for (&slot, &val) in &gacct.storage {
                if !val.is_zero() {
                    db.insert_account_storage(to_raddr(addr), to_ru256(slot), to_ru256(val))
                        .unwrap_or_else(|e| panic!("revm insert genesis storage: {e}"));
                }
            }
        }
        Self {
            db,
            spec,
            chain_id: genesis.config.chain_id,
            deposit_contract: genesis.config.deposit_contract_address,
        }
    }

    fn execute_block(&mut self, block: &Block) -> (Vec<Receipt>, u64, H256, H256) {
        let header = &block.header;
        let base_fee = header
            .base_fee_per_gas
            .unwrap_or_else(|| panic!("missing base_fee"));
        let excess_blob_gas = header
            .excess_blob_gas
            .unwrap_or_else(|| panic!("missing excess_blob_gas"));
        let beacon_root = header
            .parent_beacon_block_root
            .unwrap_or_else(|| panic!("missing beacon_root"));
        let mut cfg = CfgEnv::new_with_spec(self.spec);
        cfg.chain_id = self.chain_id;
        cfg.blob_base_fee_update_fraction = Some(PRAGUE_UPDATE_FRACTION);

        let block_env = BlockEnv {
            number: RU256::from(header.number),
            beneficiary: to_raddr(header.coinbase),
            timestamp: RU256::from(header.timestamp),
            gas_limit: header.gas_limit,
            basefee: base_fee,
            difficulty: to_ru256(header.difficulty),
            prevrandao: Some(to_rb256(header.prev_randao)),
            blob_excess_gas_and_price: Some(BlobExcessGasAndPrice::new(
                excess_blob_gas,
                PRAGUE_UPDATE_FRACTION,
            )),
            slot_num: 0,
        };
        let mut evm = Context::mainnet()
            .with_db(self.db.clone())
            .with_cfg(cfg)
            .with_block(block_env)
            .build_mainnet();

        let run_sys = |evm: &mut revm::MainnetEvm<
            revm::Context<BlockEnv, TxEnv, CfgEnv, CacheDB<SimpleBlockHashDb>>,
        >,
                       addr: Address,
                       input: RBytes,
                       checked: bool|
         -> RBytes {
            let has_code = evm
                .ctx
                .journaled_state
                .database
                .cache
                .accounts
                .get(&to_raddr(addr))
                .is_some_and(|a| a.info.code_hash != revm::primitives::KECCAK_EMPTY);
            if !has_code {
                assert!(!checked, "checked system contract {addr:#x} missing code");
                return RBytes::new();
            }
            let res = evm
                .system_call_commit(to_raddr(addr), input)
                .unwrap_or_else(|e| panic!("revm system_call {addr:#x}: {e:?}"));
            match res {
                ExecutionResult::Success { output, .. } => output.into_data(),
                other if !checked => {
                    let _ = other;
                    RBytes::new()
                }
                other => panic!("checked system call {addr:#x} failed: {other:?}"),
            }
        };

        // 1. Pre-execution system calls (EIP-4788 + EIP-2935)
        run_sys(
            &mut evm,
            BEACON_ROOTS_ADDR,
            RBytes::copy_from_slice(beacon_root.as_bytes()),
            false,
        );
        if header.number > 0 {
            run_sys(
                &mut evm,
                HISTORY_STORAGE_ADDR,
                RBytes::copy_from_slice(header.parent_hash.as_bytes()),
                false,
            );
        }

        // 2. Transactions
        let mut receipts = Vec::with_capacity(block.body.transactions.len());
        let mut cum_gas = 0u64;
        for (i, tx) in block.body.transactions.iter().enumerate() {
            let caller = tx
                .sender(&NativeCrypto)
                .unwrap_or_else(|e| panic!("tx {i} sender: {e}"));
            let tx_env = match tx {
                Transaction::EIP1559Transaction(t) => TxEnv {
                    tx_type: 2,
                    caller: to_raddr(caller),
                    gas_limit: t.gas_limit,
                    gas_price: fee_cap(t.max_fee_per_gas),
                    kind: match t.to {
                        TxKind::Call(a) => RTxKind::Call(to_raddr(a)),
                        TxKind::Create => RTxKind::Create,
                    },
                    value: to_ru256(t.value),
                    data: RBytes::copy_from_slice(t.data.as_ref()),
                    nonce: t.nonce,
                    chain_id: Some(t.chain_id),
                    access_list: RAccessList::default(),
                    gas_priority_fee: Some(fee_cap(t.max_priority_fee_per_gas)),
                    blob_hashes: Vec::new(),
                    max_fee_per_blob_gas: 0,
                    authorization_list: Vec::new(),
                },
                Transaction::EIP4844Transaction(t) => TxEnv {
                    tx_type: 3,
                    caller: to_raddr(caller),
                    gas_limit: t.gas,
                    gas_price: fee_cap(t.max_fee_per_gas),
                    kind: RTxKind::Call(to_raddr(t.to)),
                    value: to_ru256(t.value),
                    data: RBytes::copy_from_slice(t.data.as_ref()),
                    nonce: t.nonce,
                    chain_id: Some(t.chain_id),
                    access_list: RAccessList::default(),
                    gas_priority_fee: Some(fee_cap(t.max_priority_fee_per_gas)),
                    blob_hashes: t
                        .blob_versioned_hashes
                        .iter()
                        .map(|h| to_rb256(*h))
                        .collect(),
                    max_fee_per_blob_gas: u128::try_from(t.max_fee_per_blob_gas)
                        .unwrap_or(u128::MAX),
                    authorization_list: Vec::new(),
                },
                Transaction::EIP7702Transaction(t) => {
                    let auth_list = t
                        .authorization_list
                        .iter()
                        .map(|auth| {
                            Either::Left(RSignedAuthorization::new_unchecked(
                                RAuthorization {
                                    chain_id: to_ru256(auth.chain_id),
                                    address: to_raddr(auth.address),
                                    nonce: auth.nonce,
                                },
                                u8::try_from(auth.y_parity).unwrap_or(0),
                                to_ru256(auth.r_signature),
                                to_ru256(auth.s_signature),
                            ))
                        })
                        .collect();
                    TxEnv {
                        tx_type: 4,
                        caller: to_raddr(caller),
                        gas_limit: t.gas_limit,
                        gas_price: fee_cap(t.max_fee_per_gas),
                        kind: RTxKind::Call(to_raddr(t.to)),
                        value: to_ru256(t.value),
                        data: RBytes::copy_from_slice(t.data.as_ref()),
                        nonce: t.nonce,
                        chain_id: Some(t.chain_id),
                        access_list: RAccessList::default(),
                        gas_priority_fee: Some(fee_cap(t.max_priority_fee_per_gas)),
                        blob_hashes: Vec::new(),
                        max_fee_per_blob_gas: 0,
                        authorization_list: auth_list,
                    }
                }
                other => panic!(
                    "unexpected tx type in RevmChainOracle: {:?}",
                    other.tx_type()
                ),
            };
            let res = evm
                .transact_commit(tx_env)
                .unwrap_or_else(|e| panic!("revm blk {} tx {i}: {e:?}", header.number));
            let (succeeded, gas_used, rlogs) = match res {
                ExecutionResult::Success { gas, logs, .. } => (true, gas.tx_gas_used(), logs),
                ExecutionResult::Revert { gas, logs, .. } => (false, gas.tx_gas_used(), logs),
                ExecutionResult::Halt { gas, logs, .. } => (false, gas.tx_gas_used(), logs),
            };
            cum_gas += gas_used;
            let logs: Vec<Log> = rlogs
                .into_iter()
                .map(|l| Log {
                    address: from_raddr(l.address),
                    topics: l
                        .topics()
                        .iter()
                        .map(|t| H256::from_slice(t.0.as_slice()))
                        .collect(),
                    data: Bytes::copy_from_slice(l.data.data.as_ref()),
                })
                .collect();
            receipts.push(Receipt::new(tx.tx_type(), succeeded, cum_gas, logs));
        }

        // 3. EIP-4895 Withdrawals
        if let Some(withdrawals) = &block.body.withdrawals {
            for w in withdrawals {
                if w.amount == 0 {
                    continue;
                }
                let raddr = to_raddr(w.address);
                let wei = U256::from(w.amount).saturating_mul(U256::from(1_000_000_000u64));
                let mut info = evm
                    .ctx
                    .journaled_state
                    .database
                    .cache
                    .accounts
                    .get(&raddr)
                    .map(|a| a.info.clone())
                    .unwrap_or_default();
                info.balance = info.balance.saturating_add(to_ru256(wei));
                evm.ctx
                    .journaled_state
                    .database
                    .insert_account_info(raddr, info);
            }
        }

        // 4. EIP-7685 Post-execution Requests (0x00 Deposits, 0x01 Withdrawals, 0x02 Consolidations)
        let dep_reqs = Requests::from_deposit_receipts(self.deposit_contract, &receipts)
            .unwrap_or_else(|| panic!("revm deposit extraction failed"));
        let wd_bytes = run_sys(&mut evm, WITHDRAWAL_REQUEST_ADDR, RBytes::new(), true);
        let cons_bytes = run_sys(&mut evm, CONSOLIDATION_REQUEST_ADDR, RBytes::new(), true);
        let encoded_reqs = vec![
            dep_reqs.encode(),
            Requests::from_withdrawals_data(wd_bytes.to_vec()).encode(),
            Requests::from_consolidation_data(cons_bytes.to_vec()).encode(),
        ];
        let requests_hash = compute_requests_hash(&encoded_reqs);

        let mut next_db = evm.ctx.journaled_state.database;
        next_db
            .db
            .hashes
            .insert(header.number, to_rb256(block.hash()));
        self.db = next_db;
        let state_root = self.compute_state_root();
        (receipts, cum_gas, requests_hash, state_root)
    }

    /// Computes the canonical Ethereum MPT world `state_root` from `revm`'s committed `CacheDB`.
    fn compute_state_root(&self) -> H256 {
        let mut accounts = BTreeMap::new();
        for (&raddr, db_acct) in &self.db.cache.accounts {
            if matches!(
                db_acct.account_state,
                revm::database::AccountState::NotExisting
            ) {
                continue;
            }
            let info = &db_acct.info;
            let balance = from_ru256(info.balance);
            let code_hash = H256::from_slice(info.code_hash.as_slice());
            let is_empty = info.nonce == 0 && balance.is_zero() && code_hash == *EMPTY_KECCAK_HASH;
            if is_empty && !matches!(db_acct.account_state, revm::database::AccountState::None) {
                continue;
            }
            let addr = from_raddr(raddr);
            let acct_hash = keccak(addr.as_bytes());
            let mut acct_slots = BTreeMap::new();
            for (&slot_u256, &val_u256) in &db_acct.storage {
                let val = from_ru256(val_u256);
                if !val.is_zero() {
                    acct_slots.insert(keccak(slot_u256.to_be_bytes::<32>()), val);
                }
            }
            let storage_root = if acct_slots.is_empty() {
                *EMPTY_TRIE_HASH
            } else {
                let mut st_trie = Trie::empty_in_memory();
                for (&sh, &v) in &acct_slots {
                    st_trie
                        .insert(sh.0.to_vec(), v.encode_to_vec())
                        .unwrap_or_else(|e| panic!("revm storage trie insert: {e}"));
                }
                st_trie.hash_no_commit(&NativeCrypto)
            };
            accounts.insert(
                acct_hash,
                AccountState {
                    nonce: info.nonce,
                    balance,
                    storage_root,
                    code_hash,
                },
            );
        }
        let mut acct_trie = Trie::empty_in_memory();
        for (&ah, acct) in &accounts {
            acct_trie
                .insert(ah.0.to_vec(), acct.encode_to_vec())
                .unwrap_or_else(|e| panic!("revm account trie insert: {e}"));
        }
        acct_trie.hash_no_commit(&NativeCrypto)
    }

    fn get_storage(&self, addr: Address, slot: U256) -> U256 {
        self.db
            .cache
            .accounts
            .get(&to_raddr(addr))
            .and_then(|a| a.storage.get(&to_ru256(slot)))
            .copied()
            .map(from_ru256)
            .unwrap_or_default()
    }

    fn account_balance_and_nonce(&self, addr: Address) -> Option<(U256, u64)> {
        let a = self.db.cache.accounts.get(&to_raddr(addr))?;
        let is_empty = a.info.nonce == 0
            && a.info.balance.is_zero()
            && a.info.code_hash == revm::primitives::KECCAK_EMPTY;
        if is_empty {
            None
        } else {
            Some((from_ru256(a.info.balance), a.info.nonce))
        }
    }
}

async fn run_full_stack_fork_suite(is_osaka: bool) {
    let fork_label = if is_osaka { "Osaka" } else { "Prague" };
    let revm_spec = if is_osaka {
        SpecId::OSAKA
    } else {
        SpecId::PRAGUE
    };

    let senders: Vec<TestAccount> = (30u8..=41u8).map(TestAccount::from_seed_byte).collect();
    let eip7702_auth = TestAccount::from_seed_byte(42);
    let mut genesis = build_test_genesis("fixtures/genesis/l1.json", &senders);
    genesis.config.prague_time = Some(0);
    genesis.config.osaka_time = if is_osaka { Some(0) } else { None };
    genesis.config.amsterdam_time = None;
    genesis.config.deposit_contract_address = DEPOSIT_SIM_ADDR;
    let chain_id = genesis.config.chain_id;

    genesis.alloc.insert(
        eip7702_auth.address,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(10u128.pow(18)),
            nonce: 0,
        },
    );
    let prefunded_child = derive_create_address(PREFUNDED_FACTORY_ADDR, 1);
    genesis.alloc.insert(
        prefunded_child,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(777u64),
            nonce: 0,
        },
    );
    for (addr, code, bal) in [
        (FEATURE_CONTRACT_ADDR, feature_contract_code(), U256::zero()),
        (EIP7702_DELEGATE_ADDR, eip7702_delegate_code(), U256::zero()),
        (PREEXIST_SD_ADDR, preexist_sd_code(), U256::from(5_000u64)),
        (
            PREFUNDED_FACTORY_ADDR,
            prefunded_self_destroy_factory_code(),
            U256::zero(),
        ),
        (DEPOSIT_SIM_ADDR, deposit_emitter_code(), U256::zero()),
        (BLOCKHASH_READER_ADDR, blockhash_reader_code(), U256::zero()),
        (
            PRECOMPILE_CALLER_ADDR,
            precompile_caller_code(),
            U256::zero(),
        ),
    ] {
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code,
                storage: BTreeMap::new(),
                balance: bal,
                nonce: 1,
            },
        );
    }

    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("builder tempdir: {e}"));
    let mut builder_store = open_memory_cold_store(builder_dir.path());
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("{fork_label} builder genesis: {e}"));
    let builder_bc = build_cold_serial_blockchain(builder_store.clone());
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"))
        .hash();

    // Precompile calldata vectors (each stores `(ok, keccak(ret))` in distinct slots `(addr<<8)|1,2`!):
    // 1. 0x01 ecrecover (valid signature by senders[0])
    let ec_msg = keccak(b"ethrex-p0c6-ecrecover");
    let ec_sig =
        SECP256K1.sign_ecdsa_recoverable(&Message::from_digest(ec_msg.0), &senders[0].secret_key);
    let (ec_rec_id, ec_compact) = ec_sig.serialize_compact();
    let ec_v = u64::try_from(i32::from(ec_rec_id) + 27).unwrap_or(27);
    let mut ecrecover_cd = encode_u256(0x01).to_vec();
    ecrecover_cd.extend_from_slice(&ec_msg.0);
    ecrecover_cd.extend_from_slice(&encode_u256(ec_v));
    ecrecover_cd.extend_from_slice(&ec_compact[..32]);
    ecrecover_cd.extend_from_slice(&ec_compact[32..64]);
    let mut expected_ec_ret = [0u8; 32];
    expected_ec_ret[12..32].copy_from_slice(&senders[0].address.0);
    let expected_ec_hash = U256::from_big_endian(&keccak(expected_ec_ret).0);

    // 2. 0x02 sha256(b"ethrex-p0c6")
    let mut sha256_cd = encode_u256(0x02).to_vec();
    sha256_cd.extend_from_slice(b"ethrex-p0c6");

    // 3. 0x05 modexp(3^4 % 11 == 4)
    let mut modexp_cd = encode_u256(0x05).to_vec();
    modexp_cd.extend_from_slice(&encode_u256(1)); // Bsize = 1
    modexp_cd.extend_from_slice(&encode_u256(1)); // Esize = 1
    modexp_cd.extend_from_slice(&encode_u256(1)); // Msize = 1
    modexp_cd.extend_from_slice(&[0x03, 0x04, 0x0b]); // 3^4 % 11 = 4
    let expected_modexp_hash = U256::from_big_endian(&keccak([0x04]).0);

    // 4. 0x06 bn254Add: G1(1, 2) + G1(1, 2)
    let mut bn254_add_cd = encode_u256(0x06).to_vec();
    bn254_add_cd.extend_from_slice(&encode_u256(1));
    bn254_add_cd.extend_from_slice(&encode_u256(2));
    bn254_add_cd.extend_from_slice(&encode_u256(1));
    bn254_add_cd.extend_from_slice(&encode_u256(2));

    // 5. 0x07 bn254Mul: G1(1, 2) * 3
    let mut bn254_mul_cd = encode_u256(0x07).to_vec();
    bn254_mul_cd.extend_from_slice(&encode_u256(1));
    bn254_mul_cd.extend_from_slice(&encode_u256(2));
    bn254_mul_cd.extend_from_slice(&encode_u256(3));

    // 6. 0x09 blake2f (213-byte valid input: rounds=12, f=1)
    let mut blake2f_cd = encode_u256(0x09).to_vec();
    let mut blake2f_in = vec![0u8; 213];
    blake2f_in[0..4].copy_from_slice(&12u32.to_be_bytes());
    blake2f_in[4] = 0x48;
    blake2f_in[68] = 0x61;
    blake2f_in[212] = 0x01; // final block flag f = 1
    blake2f_cd.extend_from_slice(&blake2f_in);

    let mut blob_h1 = [0u8; 32];
    blob_h1[0] = 0x01;
    blob_h1[31] = 0xa1;
    let (dep1_abi, dep1_summary) = build_canonical_deposit_abi(if is_osaka { 0x20 } else { 0x10 });

    // --- Block 1: EIP-4844 blob + TSTORE/CREATE2 + EIP-7702 + pre-exist SD seed + Deposit + 6/7 Precompiles ---
    let mut b1_txs = vec![
        sign_eip4844_tx(
            &senders[0],
            chain_id,
            0,
            FEATURE_CONTRACT_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            600_000,
            vec![H256::from(blob_h1)],
        ),
        sign_eip7702_tx(
            &senders[1],
            chain_id,
            0,
            eip7702_auth.address,
            U256::zero(),
            encode_u256(0x7702).to_vec(),
            300_000,
            vec![sign_eip7702_authorization(
                &eip7702_auth,
                chain_id,
                EIP7702_DELEGATE_ADDR,
                0,
            )],
        ),
        senders[2].sign_eip1559(
            chain_id,
            0,
            PREEXIST_SD_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            200_000,
        ),
        senders[3].sign_eip1559(
            chain_id,
            0,
            DEPOSIT_SIM_ADDR,
            U256::zero(),
            dep1_abi,
            250_000,
        ),
        senders[4].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            sha256_cd,
            250_000,
        ),
        senders[5].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            modexp_cd,
            250_000,
        ),
        senders[6].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            ecrecover_cd,
            250_000,
        ),
        senders[7].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            bn254_add_cd,
            250_000,
        ),
        senders[8].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            bn254_mul_cd,
            250_000,
        ),
        senders[9].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            blake2f_cd,
            250_000,
        ),
    ];
    // Canonical Wycheproof valid EIP-7951 secp256r1 (P-256) 160-byte signature vector
    // (`msg || r || s || qx || qy`) — used as positive control on Osaka B1 (returns `encode_u256(1)`)
    // alongside an invalid signature negative control on Osaka B2 (returns empty bytes)!
    let p256_valid_160: [u8; 160] = [
        // msg
        0xbb, 0x5a, 0x52, 0xf4, 0x2f, 0x9c, 0x92, 0x61, 0xed, 0x43, 0x61, 0xf5, 0x94, 0x22, 0xa1,
        0xe3, 0x00, 0x36, 0xe7, 0xc3, 0x2b, 0x27, 0x0c, 0x88, 0x07, 0xa4, 0x19, 0xfe, 0xca, 0x60,
        0x50, 0x23, // r
        0x2b, 0xa3, 0xa8, 0xbe, 0x6b, 0x94, 0xd5, 0xec, 0x80, 0xa6, 0xd9, 0xd1, 0x19, 0x0a, 0x43,
        0x6e, 0xff, 0xe5, 0x0d, 0x85, 0xa1, 0xee, 0xe8, 0x59, 0xb8, 0xcc, 0x6a, 0xf9, 0xbd, 0x5c,
        0x2e, 0x18, // s
        0x4c, 0xd6, 0x0b, 0x85, 0x5d, 0x44, 0x2f, 0x5b, 0x3c, 0x7b, 0x11, 0xeb, 0x6c, 0x4e, 0x0a,
        0xe7, 0x52, 0x5f, 0xe7, 0x10, 0xfa, 0xb9, 0xaa, 0x7c, 0x77, 0xa6, 0x7f, 0x79, 0xe6, 0xfa,
        0xdd, 0x76, // qx
        0x29, 0x27, 0xb1, 0x05, 0x12, 0xba, 0xe3, 0xed, 0xdc, 0xfe, 0x46, 0x78, 0x28, 0x12, 0x8b,
        0xad, 0x29, 0x03, 0x26, 0x99, 0x19, 0xf7, 0x08, 0x60, 0x69, 0xc8, 0xc4, 0xdf, 0x6c, 0x73,
        0x28, 0x38, // qy
        0xc7, 0x78, 0x79, 0x64, 0xea, 0xac, 0x00, 0xe5, 0x92, 0x1f, 0xb1, 0x49, 0x8a, 0x60, 0xf4,
        0x60, 0x67, 0x66, 0xb3, 0xd9, 0x68, 0x50, 0x01, 0x55, 0x8d, 0x1a, 0x97, 0x4e, 0x73, 0x41,
        0x51, 0x3e,
    ];
    let expected_p256_valid_hash = U256::from_big_endian(&keccak(encode_u256(1)).0);
    let mut invoked_precompiles: Vec<u64> = vec![0x01, 0x02, 0x05, 0x06, 0x07, 0x09];
    if is_osaka {
        // Positive control: valid EIP-7951 p256verify (0x0100) on Osaka B1 -> returns 32-byte `1`!
        let mut p256_valid_cd = encode_u256(0x0100).to_vec();
        p256_valid_cd.extend_from_slice(&p256_valid_160);
        b1_txs.push(senders[10].sign_eip1559(
            chain_id,
            0,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            p256_valid_cd,
            250_000,
        ));
        invoked_precompiles.push(0x0100);
    }
    let b1_wds = vec![
        Withdrawal {
            index: 0,
            validator_index: 1,
            address: Address::repeat_byte(0xd1),
            amount: 0, // EIP-161 zero withdrawal
        },
        Withdrawal {
            index: 1,
            validator_index: 2,
            address: Address::repeat_byte(0xd2),
            amount: 500,
        },
    ];
    let b1_tpl = create_payload(
        &make_payload_args(
            genesis_hash,
            1_790_000_012,
            FEE_RECIPIENT,
            H256::repeat_byte(0x11),
            Some(H256::repeat_byte(0x21)),
            b1_wds,
            None,
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("{fork_label} B1 tpl: {e}"));
    let b1 = builder_bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("{fork_label} B1 build: {e}"))
        .payload;
    builder_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("{fork_label} builder add B1: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("{fork_label} builder FCU B1: {e}"));

    // --- Block 2: Pre-existing SELFDESTRUCT + Active EIP-161/6780 Pruning + SSTORE wipe + BLOCKHASH(1) ---
    let mut b2_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            1,
            FEATURE_CONTRACT_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            200_000,
        ),
        senders[2].sign_eip1559(
            chain_id,
            1,
            PREEXIST_SD_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            200_000,
        ),
        senders[3].sign_eip1559(
            chain_id,
            1,
            PREFUNDED_FACTORY_ADDR,
            U256::zero(),
            vec![],
            400_000,
        ),
        senders[4].sign_eip1559(
            chain_id,
            1,
            BLOCKHASH_READER_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            200_000,
        ),
    ];
    if is_osaka {
        // Negative control on Osaka B2: invalid EIP-7951 p256verify -> ok == 1, empty returndata!
        let mut p256_bad_cd = encode_u256(0x0100).to_vec();
        p256_bad_cd.extend_from_slice(&[0x11u8; 160]);
        b2_txs.push(senders[10].sign_eip1559(
            chain_id,
            1,
            PRECOMPILE_CALLER_ADDR,
            U256::zero(),
            p256_bad_cd,
            250_000,
        ));
    }
    let b2_tpl = create_payload(
        &make_payload_args(
            b1.hash(),
            1_790_000_024,
            FEE_RECIPIENT,
            H256::repeat_byte(0x12),
            Some(H256::repeat_byte(0x22)),
            vec![],
            None,
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("{fork_label} B2 tpl: {e}"));
    let b2 = builder_bc
        .build_payload_with_transactions(b2_tpl, b2_txs)
        .unwrap_or_else(|e| panic!("{fork_label} B2 build: {e}"))
        .payload;
    builder_bc
        .add_block(b2.clone())
        .unwrap_or_else(|e| panic!("{fork_label} builder add B2: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b2.hash(), b1.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("{fork_label} builder FCU B2: {e}"));

    // --- Block 3: Reads BLOCKHASH(0) (2 blocks back -> requires contiguous witness headers [0, 1, 2]!) ---
    let b3_txs = vec![
        senders[5].sign_eip1559(
            chain_id,
            1,
            BLOCKHASH_READER_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            200_000,
        ),
        senders[1].sign_eip1559(
            chain_id,
            1,
            eip7702_auth.address,
            U256::zero(),
            encode_u256(0x8802).to_vec(),
            200_000,
        ),
    ];
    let b3_tpl = create_payload(
        &make_payload_args(
            b2.hash(),
            1_790_000_036,
            FEE_RECIPIENT,
            H256::repeat_byte(0x13),
            Some(H256::repeat_byte(0x23)),
            vec![],
            None,
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("{fork_label} B3 tpl: {e}"));
    let b3 = builder_bc
        .build_payload_with_transactions(b3_tpl, b3_txs)
        .unwrap_or_else(|e| panic!("{fork_label} B3 build: {e}"))
        .payload;
    builder_bc
        .add_block(b3.clone())
        .unwrap_or_else(|e| panic!("{fork_label} builder add B3: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b3.hash(), b2.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("{fork_label} builder FCU B3: {e}"));

    // 4-Way Execution: EthrexDB v6 + in-memory MPT + revm 43.0.3 + ethrex-guest stateless!
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("{fork_label} edb genesis: {e}"));
    let edb_bc = build_optimized_blockchain(edb_store.clone());

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("{fork_label} serial_mpt genesis: {e}"));
    let serial_mpt_bc = build_cold_serial_blockchain(serial_mpt_store.clone());

    let mut revm_oracle = RevmChainOracle::from_genesis(&genesis, genesis_hash, revm_spec);
    let blocks = [b1.clone(), b2.clone(), b3.clone()];
    let mut parent = genesis_hash;
    let mut all_expected_receipts = Vec::new();

    for (idx, blk) in blocks.iter().enumerate() {
        let bnum = idx + 1;
        edb_bc
            .add_block_pipeline(decode_fresh_block(blk), None)
            .unwrap_or_else(|e| panic!("{fork_label} edb B{bnum}: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{fork_label} edb FCU B{bnum}: {e}"));
        edb_bc.flat_state_cache().settle();

        serial_mpt_bc
            .add_block(decode_fresh_block(blk))
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt B{bnum}: {e}"));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt FCU B{bnum}: {e}"));

        let (revm_receipts, revm_gas, revm_req_hash, revm_state_root) =
            revm_oracle.execute_block(blk);
        let edb_receipts = edb_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("{fork_label} edb receipts B{bnum}: {e}"));
        let serial_mpt_receipts = serial_mpt_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("{fork_label} serial_mpt receipts B{bnum}: {e}"));

        assert_eq!(
            edb_receipts, serial_mpt_receipts,
            "{fork_label} B{bnum} edb != serial_mpt receipts"
        );
        assert_eq!(
            edb_receipts, revm_receipts,
            "{fork_label} B{bnum} ethrex != revm receipts!"
        );
        assert_eq!(
            revm_state_root, blk.header.state_root,
            "{fork_label} B{bnum} revm canonical MPT state_root != ethrex block header state_root!"
        );
        assert_eq!(
            revm_gas, blk.header.gas_used,
            "{fork_label} B{bnum} revm gas_used mismatch!"
        );
        assert_eq!(
            compute_receipts_root(&revm_receipts, &NativeCrypto),
            blk.header.receipts_root,
            "{fork_label} B{bnum} revm receipts_root mismatch!"
        );
        assert_eq!(
            bloom_from_logs(
                &revm_receipts
                    .iter()
                    .flat_map(|r| r.logs.iter())
                    .cloned()
                    .collect::<Vec<_>>(),
                &NativeCrypto,
            ),
            blk.header.logs_bloom,
            "{fork_label} B{bnum} revm logs_bloom mismatch!"
        );
        assert_eq!(
            Some(revm_req_hash),
            blk.header.requests_hash,
            "{fork_label} B{bnum} revm requests_hash mismatch!"
        );
        if bnum == 1 {
            // Confirm B1 genuinely carried our EIP-6110 deposit summary!
            let mut dep_req = vec![0x00u8];
            dep_req.extend_from_slice(&dep1_summary);
            assert_eq!(
                blk.header.requests_hash,
                Some(compute_requests_hash(&[EncodedRequests(Bytes::from(
                    dep_req
                ))]))
            );
            // Confirm same-namespace EIP-1153 TSTORE/TLOAD revert rollback BEFORE B2 wipes slot 1!
            for &(slot, exp_val) in &[(1u64, U256::from(0xbeef_u64)), (6u64, U256::zero())] {
                let key = H256::from_low_u64_be(slot);
                let e_v = edb_store
                    .get_storage_at(1, FEATURE_CONTRACT_ADDR, key)
                    .unwrap_or_else(|e| panic!("edb B1 slot: {e}"))
                    .unwrap_or_default();
                let r_v = serial_mpt_store
                    .get_storage_at(1, FEATURE_CONTRACT_ADDR, key)
                    .unwrap_or_else(|e| panic!("serial_mpt B1 slot: {e}"))
                    .unwrap_or_default();
                let rv_v = revm_oracle.get_storage(FEATURE_CONTRACT_ADDR, U256::from(slot));
                assert_eq!(
                    (e_v, r_v, rv_v),
                    (exp_val, exp_val, exp_val),
                    "{fork_label} B1 same-namespace TSTORE rollback check failed at slot {slot}"
                );
            }
            // Positive control on Osaka B1: valid Wycheproof P-256 signature returns 32-byte `1`!
            if is_osaka {
                let p256_ok_key = H256::from_low_u64_be((0x0100u64 << 8) | 1);
                let p256_hash_key = H256::from_low_u64_be((0x0100u64 << 8) | 2);
                assert_eq!(
                    (
                        edb_store
                            .get_storage_at(1, PRECOMPILE_CALLER_ADDR, p256_ok_key)
                            .unwrap_or_else(|e| panic!("edb p256 ok: {e}"))
                            .unwrap_or_default(),
                        serial_mpt_store
                            .get_storage_at(1, PRECOMPILE_CALLER_ADDR, p256_ok_key)
                            .unwrap_or_else(|e| panic!("serial_mpt p256 ok: {e}"))
                            .unwrap_or_default(),
                        revm_oracle
                            .get_storage(PRECOMPILE_CALLER_ADDR, U256::from((0x0100u64 << 8) | 1)),
                    ),
                    (U256::one(), U256::one(), U256::one()),
                    "Osaka B1 valid p256verify must succeed across all 3 engines"
                );
                assert_eq!(
                    (
                        edb_store
                            .get_storage_at(1, PRECOMPILE_CALLER_ADDR, p256_hash_key)
                            .unwrap_or_else(|e| panic!("edb p256 hash: {e}"))
                            .unwrap_or_default(),
                        serial_mpt_store
                            .get_storage_at(1, PRECOMPILE_CALLER_ADDR, p256_hash_key)
                            .unwrap_or_else(|e| panic!("serial_mpt p256 hash: {e}"))
                            .unwrap_or_default(),
                        revm_oracle
                            .get_storage(PRECOMPILE_CALLER_ADDR, U256::from((0x0100u64 << 8) | 2)),
                    ),
                    (
                        expected_p256_valid_hash,
                        expected_p256_valid_hash,
                        expected_p256_valid_hash,
                    ),
                    "Osaka B1 valid p256verify must return canonical 32-byte `1`!"
                );
            }
        }

        // Single-block stateless witness generation + `execute_blocks` verification!
        let single_w = edb_bc
            .generate_witness_for_blocks(std::slice::from_ref(blk))
            .await
            .unwrap_or_else(|e| panic!("{fork_label} B{bnum} generate_witness: {e}"));
        let guest_res = execute_blocks(
            std::slice::from_ref(blk),
            single_w.clone(),
            ELASTICITY_MULTIPLIER,
            |db, _| Ok(Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto))),
            Arc::new(NativeCrypto),
        )
        .unwrap_or_else(|e| panic!("{fork_label} B{bnum} guest execute_blocks: {e}"));
        assert_eq!(guest_res.final_state_hash, blk.header.state_root);
        assert_eq!(guest_res.last_block_hash, blk.hash());
        assert_eq!(guest_res.receipts, vec![edb_receipts.clone()]);

        validate_blocks_statelessly(std::slice::from_ref(blk), single_w, Arc::new(NativeCrypto))
            .unwrap_or_else(|e| panic!("{fork_label} B{bnum} validate_blocks_statelessly: {e}"));

        all_expected_receipts.push(edb_receipts);
        parent = blk.hash();
    }

    // EthrexDB v6 checkpoint + full Merkle v2 verification
    edb_store
        .checkpoint_inline_merkle_v2_through(b3.hash())
        .unwrap_or_else(|e| panic!("{fork_label} edb ckpt B3: {e}"));
    assert_eq!(
        edb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("{fork_label} edb verify B3: {e}")),
        Some(b3.header.state_root)
    );

    // Multi-block batch witness (`[B1, B2, B3]`) verified end-to-end by `ethrex-guest`!
    let batch_w = serial_mpt_bc
        .generate_witness_for_blocks(&blocks)
        .await
        .unwrap_or_else(|e| panic!("{fork_label} batch generate_witness: {e}"));
    let batch_res = execute_blocks(
        &blocks,
        batch_w.clone(),
        ELASTICITY_MULTIPLIER,
        |db, _| Ok(Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto))),
        Arc::new(NativeCrypto),
    )
    .unwrap_or_else(|e| panic!("{fork_label} batch guest execute_blocks: {e}"));
    assert_eq!(batch_res.final_state_hash, b3.header.state_root);
    assert_eq!(batch_res.last_block_hash, b3.hash());
    assert_eq!(batch_res.receipts, all_expected_receipts);

    // Non-vacuous post-state parity between EthrexDB v6, in-memory MPT, and `revm 43.0.3`!
    let create2_child = derive_create2_address(
        FEATURE_CONTRACT_ADDR,
        H256::from_low_u64_be(7),
        &[0x60, 0x01, 0x60, 0x00, 0xf3],
    );
    for &(addr, slot, expected) in &[
        (FEATURE_CONTRACT_ADDR, 1u64, U256::zero()), // wiped in B2!
        (FEATURE_CONTRACT_ADDR, 2, U256::from_big_endian(&blob_h1)),
        (FEATURE_CONTRACT_ADDR, 3, U256::one()), // BLOBBASEFEE == 1
        (
            FEATURE_CONTRACT_ADDR,
            4,
            U256::from_big_endian(&create2_child.0),
        ),
        (FEATURE_CONTRACT_ADDR, 5, U256::from(0x9999u64)),
        (eip7702_auth.address, 0x77, U256::from(0x8802u64)),
        (PREEXIST_SD_ADDR, 1, U256::from(0x55u64)),
        (
            BLOCKHASH_READER_ADDR,
            2,
            U256::from_big_endian(&b1.hash().0),
        ), // BLOCKHASH(1)
        (
            BLOCKHASH_READER_ADDR,
            1,
            U256::from_big_endian(&genesis_hash.0),
        ), // BLOCKHASH(0)
    ] {
        let key = H256::from_low_u64_be(slot);
        let e_v = edb_store
            .get_storage_at(3, addr, key)
            .unwrap_or_else(|e| panic!("edb slot: {e}"))
            .unwrap_or_default();
        let r_v = serial_mpt_store
            .get_storage_at(3, addr, key)
            .unwrap_or_else(|e| panic!("serial_mpt slot: {e}"))
            .unwrap_or_default();
        let rv_v = revm_oracle.get_storage(addr, U256::from(slot));
        assert_eq!(
            (e_v, r_v, rv_v),
            (expected, expected, expected),
            "{fork_label}: 3-way storage mismatch at {addr:#x} slot {slot}"
        );
    }
    // Verify EVERY invoked precompile succeeded (`ok == 1`) with matching output hash across all 3!
    for &paddr in &invoked_precompiles {
        let ok_slot = (paddr << 8) | 1;
        let hash_slot = (paddr << 8) | 2;
        let ok_key = H256::from_low_u64_be(ok_slot);
        let hash_key = H256::from_low_u64_be(hash_slot);
        let e_ok = edb_store
            .get_storage_at(3, PRECOMPILE_CALLER_ADDR, ok_key)
            .unwrap_or_else(|e| panic!("edb precompile ok: {e}"))
            .unwrap_or_default();
        let r_ok = serial_mpt_store
            .get_storage_at(3, PRECOMPILE_CALLER_ADDR, ok_key)
            .unwrap_or_else(|e| panic!("serial_mpt precompile ok: {e}"))
            .unwrap_or_default();
        let rv_ok = revm_oracle.get_storage(PRECOMPILE_CALLER_ADDR, U256::from(ok_slot));
        assert_eq!(
            (e_ok, r_ok, rv_ok),
            (U256::one(), U256::one(), U256::one()),
            "{fork_label}: precompile 0x{paddr:x} did not succeed across all 3 engines"
        );
        let e_h = edb_store
            .get_storage_at(3, PRECOMPILE_CALLER_ADDR, hash_key)
            .unwrap_or_else(|e| panic!("edb precompile hash: {e}"))
            .unwrap_or_default();
        let r_h = serial_mpt_store
            .get_storage_at(3, PRECOMPILE_CALLER_ADDR, hash_key)
            .unwrap_or_else(|e| panic!("serial_mpt precompile hash: {e}"))
            .unwrap_or_default();
        let rv_h = revm_oracle.get_storage(PRECOMPILE_CALLER_ADDR, U256::from(hash_slot));
        assert_eq!(
            (e_h, r_h),
            (rv_h, rv_h),
            "{fork_label}: precompile 0x{paddr:x} returndata hash mismatch!"
        );
        match paddr {
            0x01 => assert_eq!(e_h, expected_ec_hash, "ecrecover output mismatch"),
            0x05 => assert_eq!(e_h, expected_modexp_hash, "modexp output mismatch"),
            0x0100 => assert_eq!(
                e_h,
                U256::from_big_endian(&EMPTY_KECCAK_HASH.0),
                "Osaka invalid p256verify must return empty bytes"
            ),
            _ => assert_ne!(
                e_h,
                U256::from_big_endian(&EMPTY_KECCAK_HASH.0),
                "precompile 0x{paddr:x} must return non-empty bytes"
            ),
        }
    }
    // Actively pruned pre-funded child MUST be absent across EthrexDB, in-memory MPT, AND revm!
    assert_eq!(
        edb_store
            .get_account_info(3, prefunded_child)
            .await
            .unwrap_or_else(|e| panic!("edb pruned: {e}")),
        None
    );
    assert_eq!(
        serial_mpt_store
            .get_account_info(3, prefunded_child)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt pruned: {e}")),
        None
    );
    assert_eq!(revm_oracle.account_balance_and_nonce(prefunded_child), None);
    // Pre-existing SELFDESTRUCT beneficiary received 5,000 wei on all 3!
    let edb_sd_target = edb_store
        .get_account_info(3, PREEXIST_SD_TARGET)
        .await
        .unwrap_or_else(|e| panic!("edb sd target: {e}"))
        .unwrap_or_else(|| panic!("edb missing PREEXIST_SD_TARGET"));
    let serial_mpt_sd_target = serial_mpt_store
        .get_account_info(3, PREEXIST_SD_TARGET)
        .await
        .unwrap_or_else(|e| panic!("serial_mpt sd target: {e}"))
        .unwrap_or_else(|| panic!("serial_mpt missing PREEXIST_SD_TARGET"));
    assert_eq!(
        (edb_sd_target.balance, edb_sd_target.nonce),
        (U256::from(5_000u64), 0)
    );
    assert_eq!(
        (serial_mpt_sd_target.balance, serial_mpt_sd_target.nonce),
        (U256::from(5_000u64), 0)
    );
    assert_eq!(
        revm_oracle.account_balance_and_nonce(PREEXIST_SD_TARGET),
        Some((U256::from(5_000u64), 0))
    );

    // ------------------------------------------------------------------------
    // 7 Adversarial Witness Corruption Attacks (100% fail-closed `Err`!)
    // ------------------------------------------------------------------------
    let b3_witness = serial_mpt_bc
        .generate_witness_for_blocks(std::slice::from_ref(&b3))
        .await
        .unwrap_or_else(|e| panic!("{fork_label} B3 witness: {e}"));
    assert!(
        b3_witness.block_headers_bytes.len() >= 3,
        "B3 reads BLOCKHASH(0) so witness must hold headers [0, 1, 2]"
    );
    // Confirm the pristine `b3_witness` passes BEFORE mutating any copy!
    validate_blocks_statelessly(
        std::slice::from_ref(&b3),
        b3_witness.clone(),
        Arc::new(NativeCrypto),
    )
    .unwrap_or_else(|e| panic!("{fork_label} pristine B3 witness must pass: {e}"));

    // Attack 1 (CRITICAL P0 BUG #1 REGRESSION!): Noncontiguous `block_headers` forged BLOCKHASH(0)!
    // Drop header #1 and forge header #0's extra_data -> `block_headers` has {0 (forged), 2 (real)}!
    // Previously `execution.rs:80` swallowed `Err(NoncontiguousBlockHeaders)` and executed with forged BLOCKHASH(0)!
    {
        use ethrex_rlp::decode::RLPDecode;
        let mut forged_w = b3_witness.clone();
        let mut decoded_headers: Vec<BlockHeader> = forged_w
            .block_headers_bytes
            .iter()
            .map(|b| BlockHeader::decode(b).unwrap_or_else(|e| panic!("decode hdr: {e}")))
            .collect();
        decoded_headers.retain(|h| h.number != 1);
        for h in &mut decoded_headers {
            if h.number == 0 {
                h.extra_data = Bytes::from_static(b"FORGED_BLOCK_0_HEADER");
            }
        }
        forged_w.block_headers_bytes = decoded_headers
            .into_iter()
            .map(|h| h.encode_to_vec())
            .collect();
        let err = validate_blocks_statelessly(
            std::slice::from_ref(&b3),
            forged_w,
            Arc::new(NativeCrypto),
        )
        .expect_err("Attack 1: noncontiguous forged block_headers witness MUST be rejected!");
        assert!(
            matches!(
                err,
                ExecutionError::GuestProgramState(
                    GuestProgramStateError::NoncontiguousBlockHeaders
                )
            ),
            "{fork_label} Attack 1: expected NoncontiguousBlockHeaders, got {err:?}"
        );
    }

    // Attack 2: Contiguous headers [0, 1, 2] with broken parent_hash link (corrupt header #1)!
    {
        use ethrex_rlp::decode::RLPDecode;
        let mut broken_w = b3_witness.clone();
        let mut decoded_headers: Vec<BlockHeader> = broken_w
            .block_headers_bytes
            .iter()
            .map(|b| BlockHeader::decode(b).unwrap_or_else(|e| panic!("decode hdr: {e}")))
            .collect();
        for h in &mut decoded_headers {
            if h.number == 1 {
                h.extra_data = Bytes::from_static(b"TAMPERED_HEADER_1");
            }
        }
        broken_w.block_headers_bytes = decoded_headers
            .into_iter()
            .map(|h| h.encode_to_vec())
            .collect();
        let err = validate_blocks_statelessly(
            std::slice::from_ref(&b3),
            broken_w,
            Arc::new(NativeCrypto),
        )
        .expect_err("Attack 2: broken header chain MUST be rejected!");
        assert!(
            matches!(
                err,
                ExecutionError::GuestProgramState(
                    GuestProgramStateError::NoncontiguousBlockHeaders
                )
            ),
            "{fork_label} Attack 2: expected NoncontiguousBlockHeaders, got {err:?}"
        );
    }

    // Attack 3: Mutated pre-state trie proof (`state_trie_root = None` -> empty root != parent root)!
    {
        let mut bad_pre = b3_witness.clone();
        bad_pre.state_trie_root = None;
        let err =
            validate_blocks_statelessly(std::slice::from_ref(&b3), bad_pre, Arc::new(NativeCrypto))
                .expect_err("Attack 3: mutated pre-state trie MUST be rejected!");
        assert!(
            matches!(err, ExecutionError::InvalidInitialStateTrie),
            "{fork_label} Attack 3: expected InvalidInitialStateTrie, got {err:?}"
        );
    }

    // Attack 4: Mutated SINGLE contract bytecode (`BLOCKHASH_READER_ADDR`) in `witness.codes`!
    {
        let mut bad_code = b3_witness.clone();
        let target_code_hash = keccak(blockhash_reader_code().as_ref());
        let mut mutated_count = 0usize;
        for code in &mut bad_code.codes {
            if keccak(code.as_slice()) == target_code_hash {
                code[0] ^= 0xff;
                mutated_count += 1;
            }
        }
        assert_eq!(
            mutated_count, 1,
            "Attack 4 must isolate and mutate exactly BLOCKHASH_READER_ADDR's bytecode"
        );
        assert!(
            validate_blocks_statelessly(
                std::slice::from_ref(&b3),
                bad_code,
                Arc::new(NativeCrypto),
            )
            .is_err(),
            "{fork_label} Attack 4: single mutated bytecode in witness.codes MUST be rejected!"
        );
    }

    // Attack 5: Missing SINGLE required storage trie root (`BLOCKHASH_READER_ADDR`) in `witness.storage_trie_roots`!
    {
        let mut missing_st = b3_witness.clone();
        let target_acct_hash = keccak(BLOCKHASH_READER_ADDR.as_bytes());
        assert!(
            missing_st
                .storage_trie_roots
                .remove(&target_acct_hash)
                .is_some(),
            "Attack 5 must remove BLOCKHASH_READER_ADDR's existing storage trie root"
        );
        assert!(
            validate_blocks_statelessly(
                std::slice::from_ref(&b3),
                missing_st,
                Arc::new(NativeCrypto),
            )
            .is_err(),
            "{fork_label} Attack 5: single dropped storage trie root MUST be rejected!"
        );
    }

    // Attack 7: a second header of height 1, before or after the real one, so that it is dropped
    // or kept when the headers are put by height. The real chain is whole in both cases.
    {
        use ethrex_rlp::decode::RLPDecode;
        let mut forged = b3_witness
            .block_headers_bytes
            .iter()
            .map(|b| BlockHeader::decode(b).unwrap_or_else(|e| panic!("decode hdr: {e}")))
            .find(|h| h.number == 1)
            .unwrap_or_else(|| panic!("witness without header 1"));
        forged.extra_data = Bytes::from_static(b"FORGED_BLOCK_1_HEADER");
        let forged = forged.encode_to_vec();
        for first in [true, false] {
            let mut duplicate_w = b3_witness.clone();
            let headers = &mut duplicate_w.block_headers_bytes;
            let position = if first { 0 } else { headers.len() };
            headers.insert(position, forged.clone());
            let err = validate_blocks_statelessly(
                std::slice::from_ref(&b3),
                duplicate_w,
                Arc::new(NativeCrypto),
            )
            .expect_err("Attack 7: a second header of one height MUST be rejected!");
            assert!(
                matches!(
                    err,
                    ExecutionError::GuestProgramState(
                        GuestProgramStateError::NoncontiguousBlockHeaders
                    )
                ),
                "{fork_label} Attack 7 (first: {first}): expected NoncontiguousBlockHeaders, got {err:?}"
            );
        }
    }

    // Attack 6: Mutated post-state `header.state_root` (RLP round-tripped to clear cached block hash)!
    {
        let mut bad_b3 = b3.clone();
        bad_b3.header.state_root.0[0] ^= 0x01;
        let bad_b3 = decode_fresh_block(&bad_b3);
        let err = validate_blocks_statelessly(
            std::slice::from_ref(&bad_b3),
            b3_witness,
            Arc::new(NativeCrypto),
        )
        .expect_err("Attack 6: mutated post-state root MUST be rejected!");
        assert!(
            matches!(err, ExecutionError::InvalidFinalStateTrie),
            "{fork_label} Attack 6: expected InvalidFinalStateTrie, got {err:?}"
        );
    }
}

#[tokio::test]
async fn p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks() {
    run_full_stack_fork_suite(false).await; // Prague
    run_full_stack_fork_suite(true).await; // Osaka
}

// ============================================================================
// TEST 3: Amsterdam (`EIP-7928 BAL`) 4-Way Parity (`EthrexDB v6` BAL ≡
//         `in-memory MPT` BAL ≡ `in-memory MPT` Sequential ≡ `ethrex-guest` Stateless)
//         + Negative BAL Tampering
// ============================================================================

const AMS_STORAGE_ADDR: Address = Address::repeat_byte(0x61);
const AMS_CREATE2_ADDR: Address = Address::repeat_byte(0x62);
const AMS_BLOCKHASH_ADDR: Address = Address::repeat_byte(0x63);

/// Storage conflict contract: `SSTORE(CALLDATALOAD(0), CALLDATALOAD(32))` + `TSTORE`/`TLOAD` + `LOG1`.
fn ams_storage_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(32).op(0x35); // [val]
    a.push1(0).op(0x35); // [val, slot]
    a.op(0x81).op(0x81).op(0x5d); // TSTORE(slot, val)
    a.op(0x80).op(0x5c); // [val, slot, tval]
    a.op(0x90).op(0x55); // SSTORE(slot, tval); [val]
    a.push1(0).op(0x52); // MSTORE(0, val)
    a.push32(H256::repeat_byte(0xab).0)
        .push1(32)
        .push1(0)
        .op(0xa1);
    a.op(0x00);
    a.finish()
}

/// `CREATE2` deployer taking `salt = CALLDATALOAD(0)` and recording child address in slot `salt`.
fn ams_create2_code() -> Bytes {
    let mut a = Asm::new();
    a.push32([
        0x60, 0x01, 0x60, 0x00, 0xf3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0,
    ])
    .push1(0)
    .op(0x52);
    a.push1(0).op(0x35).push1(5).push1(0).push1(0).op(0xf5); // CREATE2
    a.push1(0).op(0x35).op(0x55); // SSTORE(salt, child)
    a.op(0x00);
    a.finish()
}

fn encode_two_u256(a: u64, b: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&encode_u256(a));
    out.extend_from_slice(&encode_u256(b));
    out
}

#[tokio::test]
async fn p0c6_amsterdam_bal_four_way_parity_and_negative_tampering() {
    let senders: Vec<TestAccount> = (50u8..=54u8).map(TestAccount::from_seed_byte).collect();
    let ams_auth = TestAccount::from_seed_byte(55);
    let mut genesis = build_test_genesis("fixtures/genesis/l1-bal.json", &senders);
    let chain_id = genesis.config.chain_id;

    genesis.alloc.insert(
        ams_auth.address,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(10u128.pow(18)),
            nonce: 0,
        },
    );
    for (addr, code) in [
        (AMS_STORAGE_ADDR, ams_storage_code()),
        (AMS_CREATE2_ADDR, ams_create2_code()),
        (AMS_BLOCKHASH_ADDR, blockhash_reader_code()),
        (EIP7702_DELEGATE_ADDR, eip7702_delegate_code()),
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

    // Build 3 Amsterdam blocks with real EIP-7928 BlockAccessLists!
    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("ams builder tempdir: {e}"));
    let mut builder_store = open_memory_cold_store(builder_dir.path());
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams builder genesis: {e}"));
    let builder_bc = build_cold_serial_blockchain(builder_store.clone());
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("ams genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing ams genesis hdr"))
        .hash();

    let ams_tx_batches: [Vec<Transaction>; 3] = [
        // AB1: conflicting multi-tx writes to AMS_STORAGE_ADDR slot 1 & 2, CREATE2 salt 1, EIP-7702 delegation
        vec![
            senders[0].sign_eip1559(
                chain_id,
                0,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(1, 0x1111),
                300_000,
            ),
            senders[1].sign_eip1559(
                chain_id,
                0,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(1, 0x2222), // write-after-write conflict on slot 1!
                300_000,
            ),
            senders[2].sign_eip1559(
                chain_id,
                0,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(2, 0x3333),
                300_000,
            ),
            senders[3].sign_eip1559(
                chain_id,
                0,
                AMS_CREATE2_ADDR,
                U256::zero(),
                encode_u256(1).to_vec(),
                500_000,
            ),
            sign_eip7702_tx(
                &senders[4],
                chain_id,
                0,
                ams_auth.address,
                U256::zero(),
                encode_u256(0x7928).to_vec(),
                300_000,
                vec![sign_eip7702_authorization(
                    &ams_auth,
                    chain_id,
                    EIP7702_DELEGATE_ADDR,
                    0,
                )],
            ),
        ],
        // AB2: wipe slot 2 -> 0 (EIP-7778 pre-refund block gas != post-refund receipt gas!), mutate slot 1, BLOCKHASH(1)
        vec![
            senders[0].sign_eip1559(
                chain_id,
                1,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(2, 0),
                300_000,
            ),
            senders[1].sign_eip1559(
                chain_id,
                1,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(1, 0x4444),
                300_000,
            ),
            senders[2].sign_eip1559(
                chain_id,
                1,
                AMS_BLOCKHASH_ADDR,
                U256::zero(),
                encode_u256(1).to_vec(),
                200_000,
            ),
        ],
        // AB3: resurrect slot 2, BLOCKHASH(0) (tests contiguous witness headers on Amsterdam!), delegated call
        vec![
            senders[0].sign_eip1559(
                chain_id,
                2,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(2, 0x5555),
                300_000,
            ),
            senders[3].sign_eip1559(
                chain_id,
                1,
                AMS_BLOCKHASH_ADDR,
                U256::zero(),
                encode_u256(0).to_vec(),
                200_000,
            ),
            senders[4].sign_eip1559(
                chain_id,
                1,
                ams_auth.address,
                U256::zero(),
                encode_u256(0x9999).to_vec(),
                200_000,
            ),
        ],
    ];

    let mut built_blocks: Vec<(Block, BlockAccessList)> = Vec::with_capacity(3);
    let mut prev_hash = genesis_hash;
    for (idx, txs) in ams_tx_batches.into_iter().enumerate() {
        let num = u64::try_from(idx + 1).unwrap_or(1);
        let tpl = create_payload(
            &make_payload_args(
                prev_hash,
                1_790_000_000 + num * 12,
                FEE_RECIPIENT,
                H256::repeat_byte(0xc0 + u8::try_from(idx).unwrap_or(0)),
                Some(H256::repeat_byte(0xd0 + u8::try_from(idx).unwrap_or(0))),
                vec![Withdrawal {
                    index: num,
                    validator_index: num + 10,
                    address: Address::repeat_byte(0xe0 + u8::try_from(idx).unwrap_or(0)),
                    amount: 1_000 * num,
                }],
                Some(num),
            ),
            &builder_store,
            Bytes::new(),
        )
        .unwrap_or_else(|e| panic!("ams tpl AB{num}: {e}"));
        let built = builder_bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("ams build AB{num}: {e}"));
        let bal = built
            .block_access_list
            .unwrap_or_else(|| panic!("Amsterdam AB{num} must produce BlockAccessList"));
        let blk = built.payload;
        assert!(
            blk.header.block_access_list_hash.is_some() && blk.header.slot_number == Some(num),
            "Amsterdam AB{num} header must carry block_access_list_hash and slot_number"
        );
        builder_bc
            .add_block(blk.clone())
            .unwrap_or_else(|e| panic!("ams builder add AB{num}: {e}"));
        apply_fork_choice_with_deep_reorg(&builder_bc, blk.hash(), prev_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("ams builder FCU AB{num}: {e}"));
        prev_hash = blk.hash();
        built_blocks.push((blk, bal));
    }

    // 4 Independent Amsterdam Execution Paths:
    // (1) EthrexDB v6 parallel BAL (`add_block_pipeline_bal`)
    // (2) in-memory MPT parallel BAL (`add_block_pipeline_bal`)
    // (3) in-memory MPT cold sequential (`add_block`, no BAL hint)
    // (4) `ethrex-guest` stateless (`execute_blocks` + `validate_blocks_statelessly`)
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("ams edb tempdir: {e}"));
    let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams edb genesis: {e}"));
    let edb_bc = build_optimized_blockchain(edb_store.clone());

    let serial_mpt_bal_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("ams serial_mpt_bal tempdir: {e}"));
    let mut serial_mpt_bal_store = open_memory_cold_store(serial_mpt_bal_dir.path());
    serial_mpt_bal_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams serial_mpt_bal genesis: {e}"));
    let serial_mpt_bal_bc = build_optimized_blockchain(serial_mpt_bal_store.clone());

    let serial_mpt_seq_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("ams serial_mpt_seq tempdir: {e}"));
    let mut serial_mpt_seq_store = open_memory_cold_store(serial_mpt_seq_dir.path());
    serial_mpt_seq_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("ams serial_mpt_seq genesis: {e}"));
    let serial_mpt_seq_bc = build_cold_serial_blockchain(serial_mpt_seq_store.clone());

    let expected_tx_counts = [5usize, 3, 3];
    let mut all_ams_expected_receipts: Vec<Vec<Receipt>> = Vec::with_capacity(3);
    let mut parent = genesis_hash;
    for (idx, (blk, bal)) in built_blocks.iter().enumerate() {
        let num = idx + 1;
        assert_eq!(
            blk.body.transactions.len(),
            expected_tx_counts[idx],
            "Amsterdam AB{num} tx count mismatch"
        );
        let edb_ret = edb_bc
            .add_block_pipeline_bal(decode_fresh_block(blk), Some(Arc::new(bal.clone())))
            .unwrap_or_else(|e| panic!("ams edb BAL AB{num}: {e}"));
        assert!(
            edb_ret.is_none(),
            "EthrexDB Amsterdam AB{num} must accept valid parallel BAL"
        );
        apply_fork_choice_with_deep_reorg(&edb_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("ams edb FCU AB{num}: {e}"));
        edb_bc.flat_state_cache().settle();

        let serial_mpt_bal_ret = serial_mpt_bal_bc
            .add_block_pipeline_bal(decode_fresh_block(blk), Some(Arc::new(bal.clone())))
            .unwrap_or_else(|e| panic!("ams serial_mpt BAL AB{num}: {e}"));
        assert!(
            serial_mpt_bal_ret.is_none(),
            "in-memory MPT Amsterdam AB{num} must accept valid parallel BAL"
        );
        apply_fork_choice_with_deep_reorg(&serial_mpt_bal_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("ams serial_mpt BAL FCU AB{num}: {e}"));
        serial_mpt_bal_bc.flat_state_cache().settle();

        serial_mpt_seq_bc
            .add_block(decode_fresh_block(blk))
            .unwrap_or_else(|e| panic!("ams serial_mpt seq AB{num}: {e}"));
        apply_fork_choice_with_deep_reorg(&serial_mpt_seq_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("ams serial_mpt seq FCU AB{num}: {e}"));

        // Receipts & checkpoint parity across EthrexDB BAL, in-memory MPT BAL, in-memory MPT seq!
        let r_edb = edb_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("ams edb rcpts AB{num}: {e}"));
        let r_rbal = serial_mpt_bal_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("ams serial_mpt_bal rcpts AB{num}: {e}"));
        let r_rseq = serial_mpt_seq_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("ams serial_mpt_seq rcpts AB{num}: {e}"));
        assert_eq!(r_edb.len(), expected_tx_counts[idx]);
        assert!(
            r_edb.iter().all(|r| r.succeeded),
            "Amsterdam AB{num}: every transaction must succeed"
        );
        assert_eq!(
            r_edb, r_rbal,
            "AB{num}: EthrexDB BAL != in-memory MPT BAL receipts"
        );
        assert_eq!(
            r_edb, r_rseq,
            "AB{num}: EthrexDB BAL != in-memory MPT seq receipts"
        );

        // Non-vacuous Amsterdam BAL content + EIP-7778 pre-refund block gas assertions!
        if num == 1 {
            // AB1 writes slot 1 twice (`0x1111` in tx 1, then `0x2222` in tx 2) — verify ordered BAL changes!
            let ams_acct = bal
                .accounts()
                .iter()
                .find(|a| a.address == AMS_STORAGE_ADDR)
                .unwrap_or_else(|| panic!("AB1 BAL missing AMS_STORAGE_ADDR"));
            let slot1_changes = ams_acct
                .storage_changes
                .iter()
                .find(|sc| sc.slot == U256::one())
                .unwrap_or_else(|| panic!("AB1 BAL missing slot 1 conflict entry"));
            let post_vals: Vec<U256> = slot1_changes
                .slot_changes
                .iter()
                .map(|c| c.post_value)
                .collect();
            assert_eq!(
                post_vals,
                vec![U256::from(0x1111u64), U256::from(0x2222u64)],
                "AB1 BAL must preserve exact ordered conflicting slot 1 writes"
            );
        }
        if num == 2 {
            // AB2 allocates exactly 1 new storage slot (`AMS_BLOCKHASH_ADDR` slot 2 -> EIP-8037
            // state gas = 64 * 1_530 = 97_920), which exceeds AB2's regular gas dimension!
            // Therefore multidimensional Amsterdam `header.gas_used = max(regular_pre_refund, state_gas)`
            // equals exact `97_920`, while user-paid `cumulative_gas_used = sum(regular_post_refund + state_gas)`
            // strictly exceeds `header.gas_used`!
            let last_cum_gas = r_edb.last().map(|r| r.cumulative_gas_used).unwrap_or(0);
            assert_eq!(
                blk.header.gas_used,
                64 * 1_530,
                "Amsterdam AB2 EIP-8037: state-gas-dominated header.gas_used must equal 64 * 1_530 (97_920)"
            );
            assert!(
                last_cum_gas > blk.header.gas_used,
                "Amsterdam AB2 EIP-8037: cumulative_gas_used ({last_cum_gas}) must exceed max-dimension header.gas_used ({})",
                blk.header.gas_used
            );
        }

        // Stateless `ethrex-guest` verification + exact bit-for-bit `BlockAccessList` parity!
        // (Generate witness from EthrexDB BEFORE checkpointing AB{num}, which prunes AB{num}'s parent overlay!)
        let witness = edb_bc
            .generate_witness_for_blocks(std::slice::from_ref(blk))
            .await
            .unwrap_or_else(|e| panic!("ams witness AB{num}: {e}"));
        let guest_res = execute_blocks(
            std::slice::from_ref(blk),
            witness.clone(),
            ELASTICITY_MULTIPLIER,
            |db, _| Ok(Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto))),
            Arc::new(NativeCrypto),
        )
        .unwrap_or_else(|e| panic!("ams guest AB{num}: {e}"));
        assert_eq!(guest_res.final_state_hash, blk.header.state_root);
        assert_eq!(guest_res.last_block_hash, blk.hash());
        assert_eq!(guest_res.receipts, vec![r_edb.clone()]);
        assert_eq!(
            guest_res.bals,
            vec![Some(bal.clone())],
            "AB{num}: stateless guest recomputed BlockAccessList diverged from L1 BAL!"
        );
        validate_blocks_statelessly(std::slice::from_ref(blk), witness, Arc::new(NativeCrypto))
            .unwrap_or_else(|e| panic!("ams validate_blocks_statelessly AB{num}: {e}"));

        edb_store
            .checkpoint_inline_merkle_v2_through(blk.hash())
            .unwrap_or_else(|e| panic!("ams edb ckpt AB{num}: {e}"));
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("ams edb verify AB{num}: {e}")),
            Some(blk.header.state_root),
            "AB{num}: EthrexDB BAL state_root diverged!"
        );

        all_ams_expected_receipts.push(r_edb);
        parent = blk.hash();
    }

    // Verify exact post-state storage across EthrexDB BAL, in-memory MPT BAL, and in-memory MPT sequential at AB3!
    for &(addr, slot, expected) in &[
        (AMS_STORAGE_ADDR, 1u64, U256::from(0x4444u64)),
        (AMS_STORAGE_ADDR, 2, U256::from(0x5555u64)),
        (
            AMS_BLOCKHASH_ADDR,
            1,
            U256::from_big_endian(&genesis_hash.0),
        ),
        (
            AMS_BLOCKHASH_ADDR,
            2,
            U256::from_big_endian(&built_blocks[0].0.hash().0),
        ),
        (ams_auth.address, 0x77, U256::from(0x9999u64)),
    ] {
        let key = H256::from_low_u64_be(slot);
        let e_v = edb_store
            .get_storage_at(3, addr, key)
            .unwrap_or_else(|e| panic!("ams edb slot: {e}"))
            .unwrap_or_default();
        let rb_v = serial_mpt_bal_store
            .get_storage_at(3, addr, key)
            .unwrap_or_else(|e| panic!("ams serial_mpt_bal slot: {e}"))
            .unwrap_or_default();
        let rs_v = serial_mpt_seq_store
            .get_storage_at(3, addr, key)
            .unwrap_or_else(|e| panic!("ams serial_mpt_seq slot: {e}"))
            .unwrap_or_default();
        assert_eq!(
            (e_v, rb_v, rs_v),
            (expected, expected, expected),
            "AB3 3-way Amsterdam storage mismatch at {addr:#x} slot {slot}"
        );
    }

    // Multi-block batch Amsterdam witness `[AB1, AB2, AB3]` verified by `ethrex-guest`!
    let all_ams_blocks: Vec<Block> = built_blocks.iter().map(|(b, _)| b.clone()).collect();
    let all_ams_bals: Vec<Option<BlockAccessList>> = built_blocks
        .iter()
        .map(|(_, bal)| Some(bal.clone()))
        .collect();
    let batch_w = serial_mpt_seq_bc
        .generate_witness_for_blocks(&all_ams_blocks)
        .await
        .unwrap_or_else(|e| panic!("ams batch witness: {e}"));
    let batch_res = execute_blocks(
        &all_ams_blocks,
        batch_w,
        ELASTICITY_MULTIPLIER,
        |db, _| Ok(Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto))),
        Arc::new(NativeCrypto),
    )
    .unwrap_or_else(|e| panic!("ams batch guest: {e}"));
    assert_eq!(
        batch_res.final_state_hash,
        all_ams_blocks[2].header.state_root
    );
    assert_eq!(batch_res.last_block_hash, all_ams_blocks[2].hash());
    assert_eq!(batch_res.receipts, all_ams_expected_receipts);
    assert_eq!(batch_res.bals, all_ams_bals);

    // Negative Amsterdam BAL Tampering #1: Mutate `header.block_access_list_hash` in stateless guest -> MUST fail!
    let (ab3, _) = &built_blocks[2];
    let ab3_w = serial_mpt_seq_bc
        .generate_witness_for_blocks(std::slice::from_ref(ab3))
        .await
        .unwrap_or_else(|e| panic!("ab3 witness: {e}"));
    let mut bad_bal_hdr = ab3.clone();
    if let Some(h) = bad_bal_hdr.header.block_access_list_hash.as_mut() {
        h.0[0] ^= 0xff;
    }
    let bad_bal_hdr = decode_fresh_block(&bad_bal_hdr);
    let bal_hdr_err = validate_blocks_statelessly(
        std::slice::from_ref(&bad_bal_hdr),
        ab3_w,
        Arc::new(NativeCrypto),
    )
    .expect_err("Stateless guest MUST reject mutated Amsterdam block_access_list_hash!");
    assert!(
        matches!(
            bal_hdr_err,
            ExecutionError::BlockValidation(InvalidBlockError::BlockAccessListHashMismatch)
        ),
        "expected BlockAccessListHashMismatch on tampered BAL hash, got {bal_hdr_err:?}"
    );

    // Negative Amsterdam BAL Tampering #2 + Isolated EIP-7778 Refund Check:
    // Build AB4 wiping existing non-zero slot 1 (`0x4444 -> 0`, ZERO EIP-8037 state gas so
    // `header.gas_used - receipt.cumulative_gas_used == header.gas_used / 5` isolates EIP-7778 strictly!),
    // tamper its BAL and verify fail-closed rejection on BOTH EthrexDB v6 & in-memory MPT, then
    // import pristine AB4 + orig_bal proving clean recovery to height 4!
    let ab4_tpl = create_payload(
        &make_payload_args(
            ab3.hash(),
            1_790_000_048,
            FEE_RECIPIENT,
            H256::repeat_byte(0xc4),
            Some(H256::repeat_byte(0xd4)),
            vec![],
            Some(4),
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("ams tpl AB4: {e}"));
    let ab4_built = builder_bc
        .build_payload_with_transactions(
            ab4_tpl,
            vec![senders[0].sign_eip1559(
                chain_id,
                3,
                AMS_STORAGE_ADDR,
                U256::zero(),
                encode_two_u256(1, 0),
                300_000,
            )],
        )
        .unwrap_or_else(|e| panic!("ams build AB4: {e}"));
    let ab4 = ab4_built.payload;
    let orig_bal = ab4_built
        .block_access_list
        .unwrap_or_else(|| panic!("AB4 must produce BAL"));
    // Mutate one storage write value inside tampered_bal (so BAL hash mismatches ab4.header!)
    let mut tampered_accounts = orig_bal.accounts().to_vec();
    let mut mutated = false;
    for acct in &mut tampered_accounts {
        if acct.address == AMS_STORAGE_ADDR {
            for sc in &mut acct.storage_changes {
                for ch in &mut sc.slot_changes {
                    ch.post_value = ch.post_value.overflowing_add(U256::one()).0;
                    mutated = true;
                }
            }
        }
    }
    assert!(
        mutated,
        "AB4 BAL must contain AMS_STORAGE_ADDR storage_changes entry to mutate"
    );
    let tampered_bal_arc = Arc::new(BlockAccessList::from_accounts(tampered_accounts));
    let edb_tamper_err = edb_bc
        .add_block_pipeline_bal(decode_fresh_block(&ab4), Some(tampered_bal_arc.clone()))
        .expect_err("EthrexDB v6 MUST reject tampered Amsterdam BAL!");
    assert!(
        matches!(
            &edb_tamper_err,
            ChainError::EvmError(EvmError::Custom(msg))
                if msg.contains("BAL validation failed") && msg.contains("storage slot 1 mismatch")
        ),
        "EthrexDB v6 tampered BAL: expected inline BAL storage mismatch error, got {edb_tamper_err:?}"
    );
    let serial_mpt_tamper_err = serial_mpt_bal_bc
        .add_block_pipeline_bal(decode_fresh_block(&ab4), Some(tampered_bal_arc))
        .expect_err("in-memory MPT MUST reject tampered Amsterdam BAL!");
    assert!(
        matches!(
            &serial_mpt_tamper_err,
            ChainError::EvmError(EvmError::Custom(msg))
                if msg.contains("BAL validation failed") && msg.contains("storage slot 1 mismatch")
        ),
        "in-memory MPT tampered BAL: expected inline BAL storage mismatch error, got {serial_mpt_tamper_err:?}"
    );
    edb_bc.flat_state_cache().settle();
    serial_mpt_bal_bc.flat_state_cache().settle();
    assert_eq!(edb_bc.flat_state_cache().tip(), Some(ab3.hash()));
    assert_eq!(serial_mpt_bal_bc.flat_state_cache().tip(), Some(ab3.hash()));
    assert_eq!(
        edb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("post-tamper verify: {e}")),
        Some(ab3.header.state_root)
    );
    for (label, store) in [
        ("EthrexDB", &edb_store),
        ("in-memory MPT", &serial_mpt_bal_store),
    ] {
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("{label} latest: {e}")),
            3
        );
        assert_eq!(
            store
                .get_canonical_block_hash_sync(3)
                .unwrap_or_else(|e| panic!("{label} canonical 3: {e}")),
            Some(ab3.hash())
        );
        assert_eq!(
            store
                .get_canonical_block_hash_sync(4)
                .unwrap_or_else(|e| panic!("{label} canonical 4: {e}")),
            None
        );
        assert_eq!(
            store
                .get_block_header_by_hash(ab4.hash())
                .unwrap_or_else(|e| panic!("{label} ab4 hdr: {e}")),
            None,
            "{label}: rejected AB4 header must not be persisted"
        );
        assert_eq!(
            store
                .get_block_body_by_hash(ab4.hash())
                .await
                .unwrap_or_else(|e| panic!("{label} ab4 body: {e}")),
            None,
            "{label}: rejected AB4 body must not be persisted"
        );
        assert!(
            store
                .get_receipts_for_block(&ab4.hash())
                .await
                .unwrap_or_else(|e| panic!("{label} ab4 rcpts: {e}"))
                .is_empty(),
            "{label}: rejected AB4 receipts must not be persisted"
        );
    }

    // Recovery proof: both EthrexDB v6 and in-memory MPT cleanly import pristine AB4 + orig_bal to height 4!
    let orig_bal_arc = Arc::new(orig_bal);
    assert!(
        edb_bc
            .add_block_pipeline_bal(decode_fresh_block(&ab4), Some(orig_bal_arc.clone()))
            .unwrap_or_else(|e| panic!("EthrexDB recovery AB4 failed: {e}"))
            .is_none()
    );
    apply_fork_choice_with_deep_reorg(&edb_bc, ab4.hash(), ab3.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("EthrexDB recovery FCU AB4: {e}"));
    edb_bc.flat_state_cache().settle();
    edb_store
        .checkpoint_inline_merkle_v2_through(ab4.hash())
        .unwrap_or_else(|e| panic!("EthrexDB recovery ckpt AB4: {e}"));
    assert_eq!(
        edb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("EthrexDB recovery verify AB4: {e}")),
        Some(ab4.header.state_root)
    );

    assert!(
        serial_mpt_bal_bc
            .add_block_pipeline_bal(decode_fresh_block(&ab4), Some(orig_bal_arc))
            .unwrap_or_else(|e| panic!("in-memory MPT recovery AB4 failed: {e}"))
            .is_none()
    );
    apply_fork_choice_with_deep_reorg(&serial_mpt_bal_bc, ab4.hash(), ab3.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT recovery FCU AB4: {e}"));
    serial_mpt_bal_bc.flat_state_cache().settle();

    for (label, store) in [
        ("EthrexDB", &edb_store),
        ("in-memory MPT", &serial_mpt_bal_store),
    ] {
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("{label} recovery latest: {e}")),
            4
        );
        // AB4 wiped slot 1 (`0x4444 -> 0`) with ZERO EIP-8037 state gas!
        assert_eq!(
            store
                .get_storage_at(4, AMS_STORAGE_ADDR, H256::from_low_u64_be(1))
                .unwrap_or_else(|e| panic!("{label} recovery slot 1: {e}"))
                .unwrap_or_default(),
            U256::zero()
        );
        let ab4_rcpts = store
            .get_receipts_for_block(&ab4.hash())
            .await
            .unwrap_or_else(|e| panic!("{label} ab4 rcpts: {e}"));
        assert_eq!(ab4_rcpts.len(), 1);
        assert!(ab4_rcpts[0].succeeded);
        // Isolated EIP-7778 check (state_gas == 0): Amsterdam's SSTORE clear refund exceeds 20% of
        // this single-tx block's gas, so EIP-3529 caps the user refund at exact `header.gas_used / 5`,
        // meaning pre-refund `header.gas_used` MUST exceed post-refund `cumulative_gas_used` by
        // exact `header.gas_used / 5`!
        let expected_refund = ab4.header.gas_used / 5;
        assert!(expected_refund > 0);
        assert_eq!(
            ab4.header
                .gas_used
                .checked_sub(ab4_rcpts[0].cumulative_gas_used),
            Some(expected_refund),
            "{label} AB4 isolated EIP-7778 pre-refund minus post-refund gas must equal header.gas_used / 5 ({expected_refund})"
        );
    }

    // Keep BTreeSet import used cleanly by checking unique touched addresses in AB3 BAL
    let unique_bal_addrs: BTreeSet<Address> = built_blocks[2]
        .1
        .accounts()
        .iter()
        .map(|a| a.address)
        .collect();
    assert!(
        unique_bal_addrs.contains(&AMS_STORAGE_ADDR)
            && unique_bal_addrs.contains(&AMS_BLOCKHASH_ADDR)
            && unique_bal_addrs.contains(&ams_auth.address),
        "AB3 BAL must record all touched contract & delegated authority addresses"
    );
}

/// The hashes and the signature recovery of `guest-program-v2` from the node's crypto. No block
/// the guest runs here calls another precompile.
struct GuestV2Crypto;

#[rustfmt::skip]
impl guest_v2_crypto::Crypto for GuestV2Crypto {
    fn keccak256(&self, data: &[u8]) -> GuestV2Hash {
        GuestV2Hash(NativeCrypto.keccak256(data))
    }
    fn keccak256_parts(&self, parts: &[&[u8]]) -> GuestV2Hash {
        self.keccak256(&parts.concat())
    }
    fn sha256(&self, data: &[u8]) -> GuestV2Hash {
        GuestV2Hash(NativeCrypto.sha256(data))
    }
    fn sha256_parts(&self, parts: &[&[u8]]) -> GuestV2Hash {
        self.sha256(&parts.concat())
    }
    fn secp256k1_recover(
        &self,
        msg: &GuestV2Hash,
        sig: &[u8; 64],
        recovery_id: u8,
    ) -> Option<GuestV2Address> {
        let hash = NativeCrypto.secp256k1_ecrecover(sig, recovery_id, &msg.0).ok()?;
        Some(GuestV2Address(H160::from(H256(hash)).0))
    }

    fn ripemd160(&self, _: &[u8]) -> [u8; 20] { unimplemented!() }
    fn secp256r1_verify(&self, _: &GuestV2Hash, _: &[u8; 64], _: &[u8; 64]) -> bool { unimplemented!() }
    fn modexp(&self, _: &[u8], _: &[u8], _: &[u8], _: &mut [u8]) -> bool { unimplemented!() }
    fn bn254_g1_add(&self, _: &[u8; 64], _: &[u8; 64]) -> Option<[u8; 64]> { unimplemented!() }
    fn bn254_g1_mul(&self, _: &[u8; 64], _: &[u8; 32]) -> Option<[u8; 64]> { unimplemented!() }
    fn bn254_pairing_check(&self, _: &[u8]) -> Option<bool> { unimplemented!() }
    fn blake2f(&self, _: u32, _: &mut [u64; 8], _: &[u64; 16], _: &[u64; 2], _: bool) { unimplemented!() }
    fn kzg_point_evaluation(&self, _: &[u8; 48], _: &[u8; 32], _: &[u8; 32], _: &[u8; 48]) -> bool { unimplemented!() }
    fn bls12_g1_add(&self, _: &[u8; 128], _: &[u8; 128]) -> Option<[u8; 128]> { unimplemented!() }
    fn bls12_g1_msm(&self, _: &[u8]) -> Option<[u8; 128]> { unimplemented!() }
    fn bls12_g2_add(&self, _: &[u8; 256], _: &[u8; 256]) -> Option<[u8; 256]> { unimplemented!() }
    fn bls12_g2_msm(&self, _: &[u8]) -> Option<[u8; 256]> { unimplemented!() }
    fn bls12_pairing_check(&self, _: &[u8]) -> Option<bool> { unimplemented!() }
    fn bls12_map_fp_to_g1(&self, _: &[u8; 64]) -> Option<[u8; 128]> { unimplemented!() }
    fn bls12_map_fp2_to_g2(&self, _: &[u8; 128]) -> Option<[u8; 256]> { unimplemented!() }
}

/// The blob schedule of BPO2 and Amsterdam, which both guests have built in.
const BPO2_SCHEDULE: ForkBlobSchedule = ForkBlobSchedule {
    target: 14,
    max: 21,
    base_fee_update_fraction: 11_684_671,
};
const BLOB_BASE_FEE_READER_ADDR: Address = Address::repeat_byte(0x64);

/// A contract that runs `BLOBBASEFEE` only if it is called with data.
fn blob_base_fee_reader_code() -> Bytes {
    let mut a = Asm::new();
    a.op(0x36).push1(5).op(0x57).op(0x00); // CALLDATASIZE; JUMPI(5); STOP
    a.op(0x5b).op(0x4a).op(0x50).op(0x00); // JUMPDEST; BLOBBASEFEE; POP; STOP
    a.finish()
}

/// The randomness of a block whose system contract runs `BLOBBASEFEE`, and of any other.
const READS_BLOB_BASE_FEE: H256 = H256::repeat_byte(0xc5);
const READS_NOTHING: H256 = H256::repeat_byte(0xc4);

/// An EIP-7002 contract that makes no request. In a block with odd randomness, it keeps the blob
/// base fee of the system call that ends the block in slot 0.
fn blob_base_fee_system_contract_code() -> Bytes {
    let mut a = Asm::new();
    a.op(0x44).push1(1).op(0x16); // PREVRANDAO & 1
    a.push1(8).op(0x57).op(0x00); // JUMPI(8); STOP
    a.op(0x5b).op(0x4a).op(0x5f).op(0x55).op(0x00); // JUMPDEST; SSTORE(0, BLOBBASEFEE); STOP
    a.finish()
}

/// `block` with `tx` for its only transaction and with `prev_randao`, and the rest of its header,
/// state root and access list hash included, as it was.
fn with_transaction(block: &Block, tx: Transaction, prev_randao: H256) -> Block {
    let blobs = u64::try_from(tx.blob_versioned_hashes().len()).unwrap_or(u64::MAX);
    let mut block = block.clone();
    block.body.transactions = vec![tx];
    block.header.transactions_root =
        compute_transactions_root(&block.body.transactions, &NativeCrypto);
    block.header.blob_gas_used = Some(blobs * u64::from(GAS_PER_BLOB));
    block.header.prev_randao = prev_randao;
    // The round trip drops the header's cached hash.
    decode_fresh_block(&block)
}

/// The stateless input of `block`, which has no withdrawals and no requests: the schema id and
/// the SSZ body, Amsterdam's with `bal` and BPO2's without.
fn stateless_input(
    block: &Block,
    bal: Option<&BlockAccessList>,
    witness: ExecutionWitness,
    chain_id: u64,
) -> Vec<u8> {
    let header = &block.header;
    let (schema_id, fork) = match bal {
        Some(_) => (AMSTERDAM_SCHEMA_ID, PayloadFork::Gloas),
        None => (BPO2_SCHEMA_ID, PayloadFork::ElectraFulu),
    };
    let mut base_fee_per_gas = [0; 32];
    base_fee_per_gas[..8]
        .copy_from_slice(&header.base_fee_per_gas.unwrap_or_default().to_le_bytes());
    let witness =
        RpcExecutionWitness::try_from(witness).unwrap_or_else(|e| panic!("witness nodes: {e}"));
    let bytes = |items: Vec<Bytes>| items.iter().map(|item| item.to_vec()).collect();
    let transactions = &block.body.transactions;
    let input = Input {
        payload: Payload {
            parent_hash: header.parent_hash.0,
            fee_recipient: header.coinbase.0,
            state_root: header.state_root.0,
            receipts_root: header.receipts_root.0,
            logs_bloom: header.logs_bloom.0,
            prev_randao: header.prev_randao.0,
            block_number: header.number,
            gas_limit: header.gas_limit,
            gas_used: header.gas_used,
            timestamp: header.timestamp,
            extra_data: header.extra_data.to_vec(),
            base_fee_per_gas,
            block_hash: header.compute_block_hash(&NativeCrypto).0,
            transactions: transactions
                .iter()
                .map(Transaction::encode_canonical_to_vec)
                .collect(),
            withdrawals: Vec::new(),
            blob_gas_used: header.blob_gas_used.unwrap_or_default(),
            excess_blob_gas: header.excess_blob_gas.unwrap_or_default(),
            block_access_list: bal.map(RLPEncode::encode_to_vec).unwrap_or_default(),
            slot_number: header.slot_number.unwrap_or_default(),
        },
        versioned_hashes: transactions
            .iter()
            .flat_map(Transaction::blob_versioned_hashes)
            .map(|hash| hash.0)
            .collect(),
        parent_beacon_block_root: header.parent_beacon_block_root.unwrap_or_default().0,
        state: bytes(witness.state),
        codes: bytes(witness.codes),
        headers: bytes(witness.headers),
        chain_id,
        ..Input::empty(fork)
    };
    let mut encoded = schema_id.to_be_bytes().to_vec();
    encoded.extend(input.body());
    encoded
}

/// EIP-4844 does not bound the blob base fee, and the excess blob gas of a header can take it
/// past 256 bits. The spec still has blocks there: no transaction can pay for blobs, and
/// `BLOBBASEFEE`, whose word cannot hold the fee, makes the block invalid, whoever runs it. An
/// empty block, and one whose transactions do neither, are as valid as any other. A system
/// contract is no exception: its `BLOBBASEFEE` pushes the fee of the block, or makes it invalid.
///
/// The node's builder, its sequential and its pipelined import, and the two stateless guests
/// agree on each of the five, on both sides of the first excess with such a fee.
#[tokio::test]
async fn blob_base_fee_past_256_bits_is_one_rule_for_the_node_and_both_guests() {
    let fraction = BPO2_SCHEDULE.base_fee_update_fraction;
    // The highest excess blob gas whose blob base fee fits in 256 bits.
    let (mut highest, mut past) = (0_u64, 3_000_000_000_u64);
    while past - highest > 1 {
        let middle = highest + (past - highest) / 2;
        match oracle_fake_exponential_u256(U256::one(), U256::from(middle), fraction) {
            Some(_) => highest = middle,
            None => past = middle,
        }
    }
    let target = u64::from(BPO2_SCHEDULE.target) * u64::from(GAS_PER_BLOB);
    let sender = TestAccount::from_seed_byte(60);
    for amsterdam in [false, true] {
        for excess_blob_gas in [0, highest, past, u64::MAX - target] {
            check_blob_base_fee_rule(&sender, amsterdam, excess_blob_gas, highest).await;
        }
    }
}

/// A genesis with the blob schedule that both guests have built in, at Amsterdam or at BPO2, whose
/// first block has `excess_blob_gas`.
fn guests_genesis(sender: &TestAccount, amsterdam: bool, excess_blob_gas: u64) -> Genesis {
    let mut genesis =
        build_test_genesis("fixtures/genesis/l1-bal.json", std::slice::from_ref(sender));
    genesis.config.bpo1_time = Some(0);
    genesis.config.bpo2_time = Some(0);
    genesis.config.blob_schedule.bpo1 = BPO2_SCHEDULE;
    genesis.config.blob_schedule.bpo2 = BPO2_SCHEDULE;
    genesis.config.blob_schedule.amsterdam = Some(BPO2_SCHEDULE);
    if !amsterdam {
        genesis.config.amsterdam_time = None;
        genesis.slot_number = None;
        genesis.block_access_list_hash = None;
    }
    // The first block has the genesis block's excess less the target, as that one has no blobs.
    let target = u64::from(BPO2_SCHEDULE.target) * u64::from(GAS_PER_BLOB);
    genesis.excess_blob_gas = Some(match excess_blob_gas {
        0 => 0,
        excess => excess + target,
    });
    genesis
}

/// Checks [`blob_base_fee_past_256_bits_is_one_rule_for_the_node_and_both_guests`] on a first
/// block with `excess_blob_gas`, where the blob base fee fits in 256 bits up to `highest`.
async fn check_blob_base_fee_rule(
    sender: &TestAccount,
    amsterdam: bool,
    excess_blob_gas: u64,
    highest: u64,
) {
    let mut genesis = guests_genesis(sender, amsterdam, excess_blob_gas);
    genesis.alloc.insert(
        BLOB_BASE_FEE_READER_ADDR,
        GenesisAccount {
            code: blob_base_fee_reader_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis
        .alloc
        .get_mut(&WITHDRAWAL_REQUEST_ADDR)
        .unwrap_or_else(|| panic!("missing EIP-7002 contract"))
        .code = blob_base_fee_system_contract_code();
    let chain_id = genesis.config.chain_id;
    let new_store = async || {
        let mut store =
            Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("in-memory store: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("genesis: {e}"));
        store
    };

    let call = |data: Vec<u8>| {
        sender.sign_eip1559(
            chain_id,
            0,
            BLOB_BASE_FEE_READER_ADDR,
            U256::zero(),
            data,
            100_000,
        )
    };
    let mut blob_hash = H256::repeat_byte(0x33);
    blob_hash.0[0] = 1;
    let blob_tx = sign_eip4844_tx(
        sender,
        chain_id,
        0,
        BLOB_BASE_FEE_READER_ADDR,
        U256::zero(),
        vec![],
        100_000,
        vec![blob_hash],
    );
    // Each block's transactions and randomness, whether it is valid, and what the node says if
    // it is not.
    let fits = excess_blob_gas <= highest;
    let overflow = "Arithmetic operation overflowed";
    let cases = [
        ("empty", vec![], READS_NOTHING, true, ""),
        (
            "ordinary transaction",
            vec![call(vec![])],
            READS_NOTHING,
            true,
            "",
        ),
        (
            "blob transaction",
            vec![blob_tx],
            READS_NOTHING,
            excess_blob_gas == 0,
            "Insufficient max fee per blob gas",
        ),
        (
            "BLOBBASEFEE",
            vec![call(vec![1])],
            READS_NOTHING,
            fits,
            overflow,
        ),
        (
            "BLOBBASEFEE in a system call",
            vec![call(vec![])],
            READS_BLOB_BASE_FEE,
            fits,
            overflow,
        ),
    ];

    let builder_store = new_store().await;
    let builder = build_cold_serial_blockchain(builder_store.clone());
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis header: {e}"))
        .unwrap_or_else(|| panic!("missing genesis header"))
        .hash();
    let build = |transactions: Vec<Transaction>, prev_randao| {
        let args = make_payload_args(
            genesis_hash,
            1_790_000_012,
            FEE_RECIPIENT,
            prev_randao,
            Some(H256::repeat_byte(0xd4)),
            vec![],
            amsterdam.then_some(1),
        );
        let template = create_payload(&args, &builder_store, Bytes::new())
            .unwrap_or_else(|e| panic!("payload template: {e}"));
        builder.build_payload_with_transactions(template, transactions)
    };
    let sequential = build_cold_serial_blockchain(new_store().await);
    let pipelined = build_optimized_blockchain(new_store().await);
    let pipelined_with_bal = build_optimized_blockchain(new_store().await);

    // An invalid block is the one with the ordinary transaction, with another in its place, or
    // with other randomness, and touches the same accounts: its access list and its witness serve
    // both.
    let ordinary =
        build(vec![call(vec![])], READS_NOTHING).unwrap_or_else(|e| panic!("ordinary block: {e}"));
    let ordinary_block = ordinary.payload;
    builder
        .add_block(decode_fresh_block(&ordinary_block))
        .unwrap_or_else(|e| panic!("builder import: {e}"));
    let ordinary_witness = builder
        .generate_witness_for_blocks(std::slice::from_ref(&ordinary_block))
        .await
        .unwrap_or_else(|e| panic!("ordinary witness: {e}"));

    for (name, transactions, prev_randao, valid, reason) in cases {
        let case = format!("{name}, excess blob gas {excess_blob_gas}, Amsterdam {amsterdam}");
        let built = build(transactions.clone(), prev_randao);
        assert_eq!(built.is_ok(), valid, "builder: {case}");
        let (block, bal, witness) = match built {
            Ok(built) => {
                let block = decode_fresh_block(&built.payload);
                if block.hash() != ordinary_block.hash() {
                    builder
                        .add_block(block.clone())
                        .unwrap_or_else(|e| panic!("builder import, {case}: {e}"));
                }
                // Only in the last block does the system contract keep the fee.
                let kept = builder_store
                    .get_storage_at_root(
                        block.header.state_root,
                        WITHDRAWAL_REQUEST_ADDR,
                        H256::zero(),
                    )
                    .unwrap_or_else(|e| panic!("storage, {case}: {e}"))
                    .unwrap_or_default();
                let fee = oracle_fake_exponential_u256(
                    U256::one(),
                    U256::from(excess_blob_gas),
                    BPO2_SCHEDULE.base_fee_update_fraction,
                )
                .filter(|_| prev_randao == READS_BLOB_BASE_FEE);
                assert_eq!(kept, fee.unwrap_or_default(), "{case}");
                let witness = builder
                    .generate_witness_for_blocks(std::slice::from_ref(&block))
                    .await
                    .unwrap_or_else(|e| panic!("witness, {case}: {e}"));
                (block, built.block_access_list, witness)
            }
            Err(_) => {
                let [tx] = <[Transaction; 1]>::try_from(transactions)
                    .unwrap_or_else(|_| panic!("one transaction: {case}"));
                let block = with_transaction(&ordinary_block, tx, prev_randao);
                let bal = ordinary.block_access_list.clone();
                (block, bal, ordinary_witness.clone())
            }
        };
        assert_eq!(
            block.header.excess_blob_gas,
            Some(excess_blob_gas),
            "{case}"
        );
        assert_eq!(bal.is_some(), amsterdam, "{case}");

        let guest = validate_blocks_statelessly(
            std::slice::from_ref(&block),
            witness.clone(),
            Arc::new(NativeCrypto),
        );
        let results = [
            (
                "sequential import",
                sequential
                    .add_block(decode_fresh_block(&block))
                    .map_err(|e| e.to_string()),
            ),
            (
                "pipelined import",
                pipelined
                    .add_block_pipeline(decode_fresh_block(&block), None)
                    .map_err(|e| e.to_string()),
            ),
            (
                "pipelined import with the access list",
                pipelined_with_bal
                    .add_block_pipeline(decode_fresh_block(&block), bal.clone().map(Arc::new))
                    .map_err(|e| e.to_string()),
            ),
            ("guest", guest.map_err(|e| e.to_string())),
        ];
        for (implementation, result) in results {
            match result {
                Ok(()) => assert!(valid, "{implementation} accepts: {case}"),
                Err(error) => assert!(
                    !valid && error.contains(reason),
                    "{implementation}, {case}: {error}"
                ),
            }
        }

        // The guests' own input. The first one has no schema for BPO2.
        let input = stateless_input(&block, bal.as_ref(), witness, chain_id);
        if amsterdam {
            let output = run_stateless_guest(&input, Arc::new(NativeCrypto));
            assert_eq!(output[32], u8::from(valid), "guest on its input: {case}");
        }
        let (output, stage) = run_with_stage(&input, &GuestV2Crypto);
        assert_eq!(
            output[32],
            u8::from(valid),
            "guest v2: {case}, at {stage:?}"
        );
        let last_stage = if valid { Stage::Bal } else { Stage::Execution };
        assert_eq!(stage, last_stage, "guest v2: {case}");
    }
}

/// System calls run in the environment of their block, as its transactions do: `CHAINID`,
/// `SLOTNUM`, `BASEFEE`, `GASPRICE`, which is the base fee, and `BLOBBASEFEE` give a system
/// contract the block's values (`process_unchecked_system_transaction`). LEVM builds the block, by
/// the values an EIP-7002 contract keeps, and `guest-program-v2`, which has its own EVM, gets the
/// same state root and access list. Nobody pays the gas price that the contract reads: the block,
/// without transactions, neither touches nor creates the system address and the fee recipient.
#[tokio::test]
async fn system_calls_read_the_environment_of_their_block_in_the_node_and_both_guests() {
    const FEE_RECIPIENT_WITHOUT_ACCOUNT: Address = Address::repeat_byte(0xcb);
    const SLOT_NUMBER: u64 = 0x7843;
    /// High enough for the EIP-7918 reserve price not to apply.
    const EXCESS_BLOB_GAS: u64 = 400_000_000;
    let sender = TestAccount::from_seed_byte(61);
    for amsterdam in [false, true] {
        let case = format!("Amsterdam {amsterdam}");
        let mut genesis = guests_genesis(&sender, amsterdam, EXCESS_BLOB_GAS);
        // CHAINID, BASEFEE, GASPRICE, BLOBBASEFEE and, from Amsterdam on, SLOTNUM (EIP-7843).
        let opcodes = [0x46, 0x48, 0x3a, 0x4a, 0x4b];
        let opcodes = &opcodes[..if amsterdam { 5 } else { 4 }];
        let mut code = Asm::new();
        for (slot, opcode) in (0_u8..).zip(opcodes) {
            code.op(*opcode).push1(slot).op(0x55); // SSTORE(slot, opcode)
        }
        code.op(0x00); // STOP: no request
        genesis
            .alloc
            .get_mut(&WITHDRAWAL_REQUEST_ADDR)
            .unwrap_or_else(|| panic!("missing EIP-7002 contract"))
            .code = code.finish();
        let chain_id = genesis.config.chain_id;
        let new_store = async || {
            let mut store = Store::new("", EngineType::InMemory)
                .unwrap_or_else(|e| panic!("in-memory store: {e}"));
            store
                .add_initial_state(genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("genesis: {e}"));
            store
        };

        let store = new_store().await;
        let builder = build_cold_serial_blockchain(store.clone());
        let genesis_hash = genesis.get_block().hash();
        let args = make_payload_args(
            genesis_hash,
            1_790_000_012,
            FEE_RECIPIENT_WITHOUT_ACCOUNT,
            H256::repeat_byte(0xc4),
            Some(H256::repeat_byte(0xd4)),
            vec![],
            amsterdam.then_some(SLOT_NUMBER),
        );
        let template = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("payload template: {e}"));
        let built = builder
            .build_payload_with_transactions(template, vec![])
            .unwrap_or_else(|e| panic!("builder, {case}: {e}"));
        let block = decode_fresh_block(&built.payload);
        let bal = built.block_access_list;
        builder
            .add_block(block.clone())
            .unwrap_or_else(|e| panic!("sequential import, {case}: {e}"));

        let base_fee = U256::from(block.header.base_fee_per_gas.unwrap_or_default());
        let blob_base_fee = oracle_fake_exponential_u256(
            U256::one(),
            U256::from(EXCESS_BLOB_GAS),
            BPO2_SCHEDULE.base_fee_update_fraction,
        )
        .unwrap_or_default();
        let expected = [
            U256::from(chain_id),
            base_fee,
            base_fee,
            blob_base_fee,
            U256::from(SLOT_NUMBER),
        ];
        assert_eq!(block.header.excess_blob_gas, Some(EXCESS_BLOB_GAS));
        // A value that is 0, 1 or another one's would not tell them apart.
        let distinct: BTreeSet<U256> = expected.into_iter().collect();
        assert_eq!(distinct.len(), 4);
        assert!(distinct.iter().all(|value| *value > U256::one()));
        let kept = |slot: usize| {
            store
                .get_storage_at_root(
                    block.header.state_root,
                    WITHDRAWAL_REQUEST_ADDR,
                    H256::from_low_u64_be(slot as u64),
                )
                .unwrap_or_else(|e| panic!("storage, {case}: {e}"))
                .unwrap_or_default()
        };
        for (slot, opcode) in opcodes.iter().enumerate() {
            assert_eq!(kept(slot), expected[slot], "{case}, opcode {opcode:#x}");
        }

        for address in [SYSTEM_ADDRESS, FEE_RECIPIENT_WITHOUT_ACCOUNT] {
            let account = store
                .get_account_info(1, address)
                .await
                .unwrap_or_else(|e| panic!("account, {case}: {e}"));
            assert!(account.is_none(), "{case}: {address:#x} has an account");
            let mut touched = bal.iter().flat_map(|bal| bal.accounts());
            assert!(
                touched.all(|account| account.address != address),
                "{case}: {address:#x} is in the access list"
            );
        }

        let pipelined = build_optimized_blockchain(new_store().await);
        pipelined
            .add_block_pipeline(block.clone(), bal.clone().map(Arc::new))
            .unwrap_or_else(|e| panic!("pipelined import, {case}: {e}"));
        let witness = builder
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .unwrap_or_else(|e| panic!("witness, {case}: {e}"));
        validate_blocks_statelessly(
            std::slice::from_ref(&block),
            witness.clone(),
            Arc::new(NativeCrypto),
        )
        .unwrap_or_else(|e| panic!("guest, {case}: {e}"));

        let input = stateless_input(&block, bal.as_ref(), witness, chain_id);
        let (output, stage) = run_with_stage(&input, &GuestV2Crypto);
        assert_eq!(stage, Stage::Bal, "guest v2: {case}");
        assert_eq!(output[32], 1, "guest v2: {case}");
    }
}
