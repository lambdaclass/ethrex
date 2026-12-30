#![forbid(unsafe_code)]

//! Full-Block Multi-Tx & Mutated-Invalid Differential Execution Against Independent Reference
//! Oracle (`revm 43.0.3`) (`P0.G6`).
//!
//! Proves bit-for-bit consensus equivalence across 6 execution engines/paths:
//!   `revm 43.0.3 (independent EVM reference oracle) ≡ serial LEVM (in-memory MPT)
//!    ≡ EthrexDB v6 + .lidx + CodeSlab ≡ Block-STM speculative parallel (WarmedTxs)
//!    ≡ build_payload_with_transactions ≡ ethrex-guest-program stateless validation`
//!
//! Independence boundary & shared-component accounting:
//! - Independent EVM execution (`revm 43.0.3`): opcode semantics, gas metering, EIP-7623 calldata
//!   floor, EIP-7939 `CLZ`, EIP-7883 `modexp` repricing, EIP-7702 authorizations, precompiles
//!   `0x01`–`0x09` & `0x100`, logs, receipts, account/storage transitions, `SystemCallCommitEvm`
//!   system calls (EIP-4788/2935/7002/7251), and tx-level admission rules.
//! - Harness-implemented (non-production) accounting: cumulative block gas admission check,
//!   EIP-4895 withdrawal crediting / zero-amount EIP-161 pruning, and FIPS 180-4 SHA-256
//!   EIP-7685 `requests_hash` computation (`compute_requests_hash_independent`).
//! - Shared libraries: MPT root encoding (`ethrex_trie`), receipt-root/logs-bloom encoding
//!   (`ethrex_common`), ECDSA tx sender recovery (`ethrex_common` / `secp256k1`, so the
//!   invalid-signature probe tests ethrex's recovery & validation boundary rather than an
//!   independent signature verifier), and transitive `p256` (mitigated by exact Wycheproof
//!   known-answer assertions on `0x100`).
//!
//! 1. **`prague_multitx_full_block_five_way_differential_vs_revm`**:
//!    - 8 deterministic multi-tx Prague blocks (96 txs total, 12 txs/block) with cross-tx
//!      dependencies AND parallel independent senders (proving genuine Block-STM speculative reuse
//!      `reused_holds_passed() >= 1`, `!is_conflict_circuit_tripped()`, zero residual VM updates,
//!      `AccountUpdate::merge`-folded `merkle_rx` parity, AND direct independent MPT `state_root`
//!      recomputation from Block-STM's merged transitions matching `revm_out.state_root`!).
//!    - Exercises Legacy (type 0), EIP-2930 access lists (type 1), EIP-1559 (type 2), EIP-7702
//!      delegations (type 4: set, cross-tx call, clear), `CREATE`, `CREATE2` (persistent child
//!      verified present with expected code hash & ephemeral EIP-6780 same-tx `SELFDESTRUCT`
//!      verified recorded in slot 401, absent in post-state, and exact balance swept to beneficiary),
//!      pre-existing `SELFDESTRUCT` (exact zero balance + retained code hash), `DELEGATECALL`,
//!      `STATICCALL` (both genuine read-only `SLOAD+RETURN` succeeding AND forbidden `SSTORE`
//!      reverting while outer tx succeeds!), gas-limited out-of-gas inner frames, reverting subcalls
//!      & top-level reverts, `TSTORE`/`TLOAD` intra-tx persistence (verified non-zero) & inter-tx
//!      clearing (verified zero), `MCOPY` (128-byte digest), `PUSH0`, `BLOCKHASH`, `BLOBBASEFEE`,
//!      `SSTORE` refunds, EIP-7623 calldata floor gas, the 9 legacy precompiles (`0x01`–`0x09`: 5
//!      exact known-answer output digests `0x01`/`0x02`/`0x04`/`0x05`/`0x08` + 4 exact-length
//!      non-empty outputs `0x03`/`0x06`/`0x07`/`0x09` verified bit-for-bit against `revm`, plus
//!      non-vacuous invalid `bn254_add` & `blake2f` recorded with `EMPTY_KECCAK_HASH`), exact
//!      77-byte EIP-7002 withdrawal request in Block 3 (verified raw bytes + independent SHA-256
//!      `requests_hash`), EIP-4895 withdrawals (non-zero, exact credited amounts, same-block
//!      withdrawal to `WITHDRAWAL_REQUEST_ADDR`, and zero-amount EIP-161), and EIP-4788 / EIP-2935
//!      system calls.
//! 2. **`osaka_multitx_seeded_fuzz_and_clz_five_way_differential_vs_revm`**:
//!    - 8 deterministic PRNG-seeded (`SplitMix64`) multi-tx Osaka blocks (96 txs total: 14, 10,
//!      and 12×6 txs/block) exercising EIP-7939 `CLZ` (`0x1e` edge cases `0`, `1`, `2^63`, `2^128`,
//!      `2^255`, `U256::MAX`, delegated EIP-7702 `CLZ`, and random 256-bit words),
//!      `MULMOD(2^255, 2^256-1, 2^255-1) == 1` (`ruint` soundness regression guard),
//!      `ADDMOD`/`EXP`/`SDIV`/`SMOD`/`SAR`/`SIGNEXTEND`, Osaka EIP-7883 large-operand `modexp` gas
//!      repricing (exact 48/32-byte return lengths & non-empty digests verified vs `revm`), EIP-7951
//!      `P256VERIFY` (`0x100`, valid Wycheproof `sha256("123400")` vector returning exact 32-byte
//!      word `1` + invalid/short 0-byte returns), exact 77-byte EIP-7002 withdrawal request in
//!      Block 2 (alongside same-block EIP-4895 withdrawal), and randomized cross-tx workloads.
//! 3. **`mutated_invalid_multitx_blocks_differential_parity_vs_revm`**:
//!    - 15 multi-tx transaction-level consensus violations (with 2 valid independent prefix txs and
//!      independent prefix validity proof on `txs[..tx_idx]` across `revm` + `LEVM` on both
//!      `in-memory MPT` and `EthrexDB`!) across the `revm`-backed oracle (14 `revm::InvalidTransaction` +
//!      1 harness-checked cumulative `BlockGasLimitExceeded`, all with exact `tx_idx`), `in-memory MPT`
//!      (15/15), `EthrexDB v6` (15/15), `guest-program` stateless validation (15/15), and explicit
//!      `Block-STM` (14/14 EVM-layer cases with exact `reused_holds_passed() == tx_idx` Pigeonhole
//!      proof that every prefix tx `0..tx_idx` was captured & canonically reused before rejection;
//!      `invalid_chain_id` is enforced pre-EVM by `validate_block` across in-memory MPT/EthrexDB/guest) —
//!      PLUS 6 block-commitment & signature corruptions (`state_root`, `receipts_root`,
//!      `logs_bloom`, `gas_used`, `requests_hash`, invalid tx signature) across `in-memory MPT`,
//!      `EthrexDB v6`, and `guest-program` (with sender-recovery-specific diagnostic checks and
//!      shared recovery probe on the oracle), asserting complete live + durable + direct flat +
//!      absent-body + `inline_merkle_v2_has_block` (under both advertised & valid-B2 roots)
//!      preservation after EVERY rejection, and clean valid sibling acceptance afterward across ALL
//!      paths (including post-rejection `guest-program` stateless validation).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Duration;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::ChainError;
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::InvalidBlockError;
use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::requests::EncodedRequests;
use ethrex_common::types::{
    AccountInfo, AccountState, AccountUpdate, Block, BlockBody, BlockHeader,
    DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, EIP2930Transaction, EIP7702Transaction,
    ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, LegacyTransaction, Log, Receipt, Transaction,
    TxKind, Withdrawal, compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H160, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_guest_program::common::ExecutionError;
use ethrex_guest_program::l1::validate_blocks_statelessly;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    CODE_FACTORY_ADDR, assert_ethrexdb_code_slab_attached, code_factory_code,
    deployed_child_runtime_code, sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount, build_test_genesis,
    encode_nested_call, encode_storage_rw_call, encode_u256, sweep_selfdestruct_bytecode,
};
use ethrex_storage::api::StorageBackend;
use ethrex_storage::api::tables::{ACCOUNT_CODE_METADATA, ACCOUNT_CODES};
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::backend::pure_rust_history::HistorySnapshot;
use ethrex_storage::{ETHREXDB_CODE_FILENAME, EngineType, Store, StoreConfig};
use ethrex_trie::Trie;
use ethrex_vm::backends::VMType;
use ethrex_vm::backends::levm::{LEVM, WarmedTxs};
use ethrex_vm::{Evm, EvmError};
use revm::context::{BlockEnv, CfgEnv, Context, TxEnv};
use revm::context_interface::block::BlobExcessGasAndPrice;
use revm::context_interface::either::Either;
use revm::context_interface::result::{
    EVMError, ExecutionResult, InvalidHeader, InvalidTransaction,
};
use revm::context_interface::transaction::{
    AccessList as RAccessList, AccessListItem as RAccessListItem, Authorization as RAuthorization,
    SignedAuthorization as RSignedAuthorization,
};
use revm::database::{CacheDB, DBErrorMarker};
use revm::database_interface::DatabaseRef;
use revm::primitives::hardfork::SpecId;
use revm::primitives::{
    Address as RAddress, B256 as RB256, Bytes as RBytes, TxKind as RTxKind, U256 as RU256,
};
use revm::state::{AccountInfo as RAccountInfo, Bytecode as RBytecode};
use revm::{ExecuteCommitEvm, MainBuilder, MainContext, SystemCallCommitEvm};
use secp256k1::{Message, SECP256K1};

const MULTITX_HUB_ADDR: Address = Address::repeat_byte(0x81);
const PRECOMPILE_RUNNER_ADDR: Address = Address::repeat_byte(0x82);
const OSAKA_ARITH_ADDR: Address = Address::repeat_byte(0x83);
const REVERTER_ADDR: Address = Address::repeat_byte(0x84);
const READONLY_TARGET_ADDR: Address = Address::repeat_byte(0x85);
const GAS_BURNER_ADDR: Address = Address::repeat_byte(0x86);
const EMPTY_WITHDRAWAL_TARGET: Address = Address::repeat_byte(0x95);
const WITHDRAWAL_TARGET_A: Address = Address::repeat_byte(0x96);
const WITHDRAWAL_TARGET_B: Address = Address::repeat_byte(0x97);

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

const SMALL_BLOCK_CACHE_BYTES: usize = 32 * 1024 * 1024;
const PRAGUE_BLOB_BASE_FEE_UPDATE_FRACTION: u64 = 5_007_716;
const OSAKA_TX_GAS_LIMIT_CAP: u64 = 16_777_216;
const EIP3860_MAX_INITCODE_SIZE: usize = 49_152;
const READONLY_SEED_VALUE: u64 = 0x57a7_1c01;
const STATICCALL_SENTINEL: u32 = 0x1111_57a7;

type AccountMap = BTreeMap<H256, AccountState>;
type StorageMap = BTreeMap<H256, BTreeMap<H256, U256>>;

// ---------------------------------------------------------------------------
// External storage-path isolation & store helpers
// ---------------------------------------------------------------------------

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

fn open_memory_store(path: &Path) -> Store {
    Store::new_with_config(
        path,
        EngineType::InMemory,
        StoreConfig {
            history_cache_size: SMALL_BLOCK_CACHE_BYTES,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("open in-memory MPT at {}: {e}", path.display()))
}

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

fn assert_ethrexdb_lidx_attached(label: &str, datadir: &Path, backend: &EthrexDbHybridBackend) {
    let lidx_path = datadir.join("ethrexdb.dat.lidx");
    let meta = std::fs::metadata(&lidx_path).unwrap_or_else(|e| {
        panic!(
            "{label}: expected .lidx sidecar at {} (run with ETHREXDB_LIDX=1): {e}",
            lidx_path.display()
        )
    });
    assert!(meta.len() > 0, "{label}: .lidx sidecar must be non-empty");
    let stats = backend
        .leaf_directory_stats()
        .unwrap_or_else(|| panic!("{label}: .lidx not attached in memory"));
    assert!(
        stats.leaf_count > 0 && stats.memory_bytes > 0,
        "{label}: .lidx stats must report non-zero leaves & RAM (got {stats:?})"
    );
}

/// Hash-addressed physical `CodeSlab` residency check: verifies every live contract code hash is
/// served byte-identically from `CodeSlab` with matching `ACCOUNT_CODE_METADATA` length, cleanly
/// closes the primary EthrexDB/in-memory MPT writer handles (eliminating any background compaction race
/// against `open_read_only`), and proves every live code hash is absent from in-memory MPT's
/// `ACCOUNT_CODES` CF (so in-memory MPT fallback is impossible).
fn assert_codeslab_hash_addressed_residency(
    label: &str,
    edb_dir: &Path,
    edb_bc: Blockchain,
    edb_backend: Arc<EthrexDbHybridBackend>,
    edb_store: Store,
    serial_mpt_store: &Store,
    accounts: &AccountMap,
) {
    let live_hashes: BTreeSet<H256> = accounts
        .values()
        .map(|a| a.code_hash)
        .filter(|h| *h != *EMPTY_KECCAK_HASH)
        .collect();
    assert!(
        !live_hashes.is_empty(),
        "{label}: expected live contract code hashes"
    );

    for &code_hash in &live_hashes {
        let ref_code = serial_mpt_store
            .get_account_code_no_cache(code_hash)
            .unwrap_or_else(|e| panic!("{label}: serial_mpt get_account_code({code_hash:#x}): {e}"))
            .unwrap_or_else(|| panic!("{label}: serial_mpt missing live code {code_hash:#x}"));

        let raw_opt = edb_backend
            .get_raw_code_typed(&code_hash.0)
            .unwrap_or_else(|| panic!("{label}: CodeSlab disabled"))
            .unwrap_or_else(|e| panic!("{label}: get_raw_code_typed({code_hash:#x}): {e}"))
            .unwrap_or_else(|| panic!("{label}: CodeSlab missing live code {code_hash:#x}"));
        assert_eq!(
            raw_opt.as_ref(),
            ref_code.code(),
            "{label}: CodeSlab bytes mismatch for {code_hash:#x}"
        );
        assert_eq!(
            keccak(&raw_opt),
            code_hash,
            "{label}: CodeSlab keccak mismatch for {code_hash:#x}"
        );

        let mut seen_meta = None;
        let found_meta = edb_backend
            .get_pinned_with(ACCOUNT_CODE_METADATA, code_hash.as_bytes(), &mut |b| {
                seen_meta = Some(b.to_vec());
            })
            .unwrap_or_else(|e| panic!("{label}: ACCOUNT_CODE_METADATA({code_hash:#x}): {e}"));
        assert!(found_meta, "{label}: missing metadata for {code_hash:#x}");
        assert_eq!(
            seen_meta.as_deref(),
            Some((ref_code.code().len() as u64).to_be_bytes().as_slice()),
            "{label}: ACCOUNT_CODE_METADATA len mismatch for {code_hash:#x}"
        );
    }

    edb_store
        .flush_all_cfs()
        .unwrap_or_else(|e| panic!("{label}: edb flush_all_cfs: {e}"));
    edb_store
        .flush_code_slab()
        .unwrap_or_else(|e| panic!("{label}: edb flush_code_slab: {e}"));
    // Close primary writer handles BEFORE opening in-memory MPT read-only so background compaction
    // cannot delete SSTs mid-open!
    drop(edb_bc);
    drop(edb_store);
    drop(edb_backend);

    let serial_mpt_ro = HistorySnapshot::open(edb_dir).unwrap_or_else(|e| {
        panic!(
            "{label}: HistorySnapshot::open({}) failed: {e}",
            edb_dir.display()
        )
    });
    let serial_mpt_ro_view = serial_mpt_ro
        .begin_read()
        .unwrap_or_else(|e| panic!("{label}: serial_mpt_ro.begin_read: {e}"));
    for &code_hash in &live_hashes {
        let serial_mpt_entry = serial_mpt_ro_view
            .get(ACCOUNT_CODES, code_hash.as_bytes())
            .unwrap_or_else(|e| {
                panic!("{label}: serial_mpt_ro ACCOUNT_CODES({code_hash:#x}): {e}")
            });
        assert!(
            serial_mpt_entry.is_none(),
            "{label}: live bytecode {code_hash:#x} unexpectedly persisted in in-memory MPT ACCOUNT_CODES instead of CodeSlab-only storage"
        );
    }

    let slab_meta = std::fs::metadata(edb_dir.join(ETHREXDB_CODE_FILENAME))
        .unwrap_or_else(|e| panic!("{label}: stat ethrexdb.code: {e}"));
    // Bytecode is compressed there: the file header, and per record its header, a tag and a byte or more.
    let least = 64 + live_hashes.len() as u64 * (40 + 4 + 1);
    assert!(
        slab_meta.len() >= least,
        "{label}: ethrexdb.code len ({}) too small for {} live bytecodes ({least})",
        slab_meta.len(),
        live_hashes.len()
    );
}

// ---------------------------------------------------------------------------
// Deterministic PRNG (`SplitMix64`)
// ---------------------------------------------------------------------------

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
        let mut bytes = [0u8; 32];
        for chunk in bytes.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&self.next_u64().to_be_bytes());
        }
        U256::from_big_endian(&bytes)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() % (bound as u64)) as usize
    }
}

/// Independent pure-Rust FIPS 180-4 SHA-256 (`#![forbid(unsafe_code)]`) used by the `revm`
/// oracle to compute EIP-7685 `requests_hash` and verify `0x02` precompile outputs without
/// sharing production hashing helpers.
fn sha256_independent(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Independent EIP-7685 `requests_hash = sha256(concat(sha256(req) for req in non_empty_reqs))`.
fn compute_requests_hash_independent(non_empty_requests: &[Bytes]) -> H256 {
    let mut concat = Vec::with_capacity(non_empty_requests.len() * 32);
    for req in non_empty_requests {
        assert!(
            req.len() > 1,
            "EIP-7685 non-empty request entry must contain type byte + payload"
        );
        concat.extend_from_slice(&sha256_independent(req));
    }
    H256::from_slice(&sha256_independent(&concat))
}

// ---------------------------------------------------------------------------
// Transaction signing helpers (Legacy, EIP-2930, EIP-1559, Create, EIP-7702)
// ---------------------------------------------------------------------------

fn sign_digest(acct: &TestAccount, payload: &[u8]) -> (u8, U256, U256) {
    let digest = keccak(payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &acct.secret_key)
        .serialize_compact();
    (
        u8::from(i32::from(rec_id) != 0),
        U256::from_big_endian(&sig[..32]),
        U256::from_big_endian(&sig[32..]),
    )
}

#[allow(clippy::too_many_arguments)]
fn sign_legacy_tx(
    acct: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    gas_price: u64,
) -> Transaction {
    let mut tx = Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(gas_price),
        gas: gas_limit,
        to,
        value,
        data: Bytes::from(data),
        v: U256::from(chain_id * 2 + 35),
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("legacy signing_payload: {e}"))
        .unwrap_or_else(|| panic!("legacy tx must have signing payload"));
    let (y_parity, r, s) = sign_digest(acct, &payload);
    if let Transaction::LegacyTransaction(inner) = &mut tx {
        inner.v = U256::from(chain_id * 2 + 35 + u64::from(y_parity));
        inner.r = r;
        inner.s = s;
    }
    tx
}

#[allow(clippy::too_many_arguments)]
fn sign_eip2930_tx(
    acct: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    gas_price: u64,
    access_list: Vec<(Address, Vec<H256>)>,
) -> Transaction {
    let mut tx = Transaction::EIP2930Transaction(EIP2930Transaction {
        chain_id,
        nonce,
        gas_price: U256::from(gas_price),
        gas_limit,
        to,
        value,
        data: Bytes::from(data),
        access_list,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip2930 signing_payload: {e}"))
        .unwrap_or_else(|| panic!("eip2930 tx must have signing payload"));
    let (y_parity, r, s) = sign_digest(acct, &payload);
    if let Transaction::EIP2930Transaction(inner) = &mut tx {
        inner.signature_y_parity = U256::from(y_parity);
        inner.signature_r = r;
        inner.signature_s = s;
    }
    tx
}

#[allow(clippy::too_many_arguments)]
fn sign_eip1559_custom(
    acct: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: TxKind,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    max_fee_per_gas: u64,
    max_priority_fee_per_gas: u64,
    access_list: Vec<(Address, Vec<H256>)>,
) -> Transaction {
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(max_priority_fee_per_gas),
        max_fee_per_gas: U256::from(max_fee_per_gas),
        gas_limit,
        to,
        value,
        data: Bytes::from(data),
        access_list,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip1559 signing_payload: {e}"))
        .unwrap_or_else(|| panic!("eip1559 tx must have signing payload"));
    let (y_parity, r, s) = sign_digest(acct, &payload);
    if let Transaction::EIP1559Transaction(inner) = &mut tx {
        inner.signature_y_parity = U256::from(y_parity);
        inner.signature_r = r;
        inner.signature_s = s;
    }
    tx
}

fn sign_eip7702_empty_auth_tx(
    acct: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
) -> Transaction {
    let mut tx = Transaction::EIP7702Transaction(EIP7702Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(2_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas_limit: 100_000,
        to,
        value: U256::zero(),
        data: Bytes::new(),
        access_list: Vec::new(),
        authorization_list: Vec::new(),
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip7702 empty auth signing_payload: {e}"))
        .unwrap_or_else(|| panic!("eip7702 tx must have signing payload"));
    let (y_parity, r, s) = sign_digest(acct, &payload);
    if let Transaction::EIP7702Transaction(inner) = &mut tx {
        inner.signature_y_parity = U256::from(y_parity);
        inner.signature_r = r;
        inner.signature_s = s;
    }
    tx
}

// ---------------------------------------------------------------------------
// Minimal label-resolving EVM assembler & multi-feature test contracts
// ---------------------------------------------------------------------------

struct EvmAsm {
    code: Vec<u8>,
    patches: Vec<(usize, &'static str)>,
    labels: BTreeMap<&'static str, usize>,
}

impl EvmAsm {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            patches: Vec::new(),
            labels: BTreeMap::new(),
        }
    }

    fn op(&mut self, byte: u8) -> &mut Self {
        self.code.push(byte);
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

    fn push4(&mut self, v: u32) -> &mut Self {
        self.code.push(0x63);
        self.code.extend_from_slice(&v.to_be_bytes());
        self
    }

    fn push20(&mut self, addr: Address) -> &mut Self {
        self.code.push(0x73);
        self.code.extend_from_slice(addr.as_bytes());
        self
    }

    fn push22(&mut self, bytes: &[u8; 22]) -> &mut Self {
        self.code.push(0x75);
        self.code.extend_from_slice(bytes);
        self
    }

    fn push_label(&mut self, label: &'static str) -> &mut Self {
        self.code.push(0x61);
        let patch_at = self.code.len();
        self.code.extend_from_slice(&[0x00, 0x00]);
        self.patches.push((patch_at, label));
        self
    }

    fn label(&mut self, name: &'static str) -> &mut Self {
        let pc = self.code.len();
        self.labels.insert(name, pc);
        self.code.push(0x5b); // JUMPDEST
        self
    }

    fn finish(mut self) -> Bytes {
        for (pos, name) in self.patches {
            let target = *self
                .labels
                .get(name)
                .unwrap_or_else(|| panic!("undefined EVM label `{name}`"));
            let target_u16 =
                u16::try_from(target).unwrap_or_else(|e| panic!("EVM label overflow: {e}"));
            let bytes = target_u16.to_be_bytes();
            self.code[pos] = bytes[0];
            self.code[pos + 1] = bytes[1];
        }
        Bytes::from(self.code)
    }
}

/// Pure read-only contract at `READONLY_TARGET_ADDR`:
/// `CALLDATALOAD(0) -> SLOAD -> MSTORE(0, val) -> RETURN(0, 32)` (safe inside `STATICCALL`!).
fn readonly_target_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0)
        .op(0x35) // CALLDATALOAD(0)
        .op(0x54) // SLOAD
        .push1(0)
        .op(0x52) // MSTORE(0, val)
        .push1(32)
        .push1(0)
        .op(0xf3); // RETURN(0, 32)
    a.finish()
}

/// Deterministic gas burner at `GAS_BURNER_ADDR`: executes `CALLDATALOAD(0)` iterations of
/// `SSTORE(i + 1, i + 1)` (each cold SSTORE burns ~22,100 gas, so 16 iterations burn ~360k gas
/// in microseconds, cleanly enabling parent-compatible cumulative block gas exhaustion tests).
fn gas_burner_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0)
        .op(0x35) // count = CALLDATALOAD(0)
        .label("loop")
        .op(0x80) // DUP1
        .op(0x15) // ISZERO
        .push_label("done")
        .op(0x57) // JUMPI done
        .op(0x80) // DUP1 (val = count)
        .op(0x80) // DUP1 (slot = count)
        .op(0x55) // SSTORE(count, count)
        .push1(1)
        .op(0x90) // SWAP1
        .op(0x03) // SUB (count - 1)
        .push_label("loop")
        .op(0x56) // JUMP loop
        .label("done")
        .op(0x50)
        .op(0x00);
    a.finish()
}

/// Reverting contract at `REVERTER_ADDR`: writes poison `0xbad0` to slot 0, emits `LOG1`, then
/// executes `REVERT(0, 32)` so every state mutation & log MUST be rolled back cleanly.
fn reverter_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push2(0xbad0)
        .push1(0x00)
        .op(0x55) // SSTORE(0, 0xbad0)
        .push2(0xdead)
        .push1(0x00)
        .op(0x52) // MSTORE(0, 0xdead)
        .push1(0xee) // topic0
        .push1(0x20) // size
        .push1(0x00) // offset
        .op(0xa1) // LOG1
        .push1(0x20)
        .push1(0x00)
        .op(0xfd); // REVERT(0, 32)
    a.finish()
}

/// 22-byte CREATE2 child initcode returning `deployed_child_runtime_code()` (13 bytes).
fn create2_child_initcode() -> [u8; 22] {
    let runtime = deployed_child_runtime_code();
    assert_eq!(runtime.len(), 13);
    let mut init = [0u8; 22];
    init[0] = 0x6c; // PUSH13
    init[1..14].copy_from_slice(&runtime);
    init[14..22].copy_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x0d, 0x60, 0x13, 0xf3]);
    init
}

fn derive_create2_address(deployer: Address, salt: u64, initcode: &[u8]) -> Address {
    let mut buf = [0u8; 85];
    buf[0] = 0xff;
    buf[1..21].copy_from_slice(deployer.as_bytes());
    buf[21..53].copy_from_slice(&U256::from(salt).to_big_endian());
    buf[53..85].copy_from_slice(keccak(initcode).as_bytes());
    let h = keccak(buf);
    Address::from_slice(&h.as_bytes()[12..])
}

/// Multi-feature dispatcher at `MULTITX_HUB_ADDR`:
/// `mode = CALLDATALOAD(0)`:
/// - `0`: `SSTORE(slot=cd[32], val=cd[64])` + `LOG2(0, 32, topic0=slot, topic1=val)`
/// - `1`: `DELEGATECALL` to `STORAGE_RW_ADDR` with `cd[32..]` -> store success in slot 100
/// - `2`: `STATICCALL` reserving 50,000 gas (`GAS - 50_000`) to `target = cd[32]` with
///   `cd[96..]`, storing `success` in `slot = cd[64]`, returned 32-byte word in `slot + 1`, and
///   completion sentinel `STATICCALL_SENTINEL` in `slot + 2` (proving outer frame completed even
///   when inner `STATICCALL` halts on forbidden `SSTORE`!)
/// - `3`: Gas-limited `CALL(gas=cd[32], addr=STORAGE_RW_ADDR, value=0, args=cd[64..])` ->
///   store `success` in slot 103 and completion sentinel in slot 109
/// - `4`: `CALL` to `REVERTER_ADDR` -> store `success` (must be 0) in slot 104 + `LOG1`
/// - `5`: `TSTORE(slot=cd[32], val=cd[64])`; if `cd[96] != 0` self-`CALL(mode=6, slot=cd[32],
///   dest_slot=cd[128])` to verify intra-tx `TLOAD` persistence across nested call frames!
/// - `6`: `TLOAD(slot=cd[32])` -> store in persistent slot `cd[64]` + `LOG1`
/// - `7`: `MCOPY` + `PUSH0` + `BLOCKHASH(NUMBER - 1)` + `BLOBBASEFEE` -> hash 128 bytes ->
///   `SSTORE(300, hash)` + `LOG1`
/// - `8`: `CREATE2` with `salt = cd[32]`: if `cd[64] == 0` deploys persistent child (stored at
///   slot `400`), else deploys `sweep_selfdestruct_bytecode()` forwarding `CALLVALUE`
///   (EIP-6780 same-tx `CREATE2` + `SELFDESTRUCT`, recorded at slot `401`).
fn multitx_hub_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0).op(0x35);

    for (mode, lbl) in [
        (0u8, "m0"),
        (1, "m1"),
        (2, "m2"),
        (3, "m3"),
        (4, "m4"),
        (5, "m5"),
        (6, "m6"),
        (7, "m7"),
        (8, "m8"),
    ] {
        a.op(0x80).push1(mode).op(0x14).push_label(lbl).op(0x57);
    }
    a.op(0x00);

    // m0: SSTORE(cd[32], cd[64]) + LOG2
    a.label("m0")
        .op(0x50)
        .push1(64)
        .op(0x35)
        .push1(32)
        .op(0x35)
        .op(0x81)
        .op(0x81)
        .op(0x55)
        .op(0x81)
        .push1(0)
        .op(0x52)
        .push1(32)
        .push1(0)
        .op(0xa2)
        .op(0x00);

    // m1: DELEGATECALL to STORAGE_RW_ADDR with cd[32..]
    a.label("m1")
        .op(0x50)
        .push1(32)
        .op(0x36)
        .op(0x03)
        .op(0x80)
        .push1(32)
        .push1(0)
        .op(0x37)
        .push1(32)
        .push1(0)
        .op(0x82)
        .push1(0)
        .push20(STORAGE_RW_ADDR)
        .op(0x5a)
        .op(0xf4)
        .push1(100)
        .op(0x55)
        .op(0x00);

    // m2: STATICCALL reserving 50,000 gas to target=cd[32], storing success at cd[64],
    //     ret_word at cd[64]+1, and STATICCALL_SENTINEL at cd[64]+2!
    a.label("m2")
        .op(0x50)
        .push1(96)
        .op(0x36)
        .op(0x03) // size = CALLDATASIZE - 96
        .op(0x80)
        .push1(96)
        .push1(0)
        .op(0x37) // CALLDATACOPY(0, 96, size)
        .push1(0)
        .push2(256)
        .op(0x52) // zero ret buffer mem[256..288]
        // STATICCALL(gas = GAS - 50_000, addr = cd[32], argsOff = 0, argsSize = size, retOff = 256, retSize = 32)
        .push1(32)
        .push2(256)
        .op(0x82) // size
        .push1(0)
        .push1(32)
        .op(0x35) // target addr
        .push2(50_000)
        .op(0x5a) // GAS
        .op(0x03) // GAS - 50_000
        .op(0xfa) // STATICCALL
        .push1(64)
        .op(0x35) // dest_slot
        .op(0x55) // SSTORE(dest_slot, success)
        .push2(256)
        .op(0x51) // MLOAD(256)
        .push1(64)
        .op(0x35)
        .push1(1)
        .op(0x01)
        .op(0x55) // SSTORE(dest_slot + 1, ret_word)
        .push4(STATICCALL_SENTINEL)
        .push1(64)
        .op(0x35)
        .push1(2)
        .op(0x01)
        .op(0x55) // SSTORE(dest_slot + 2, sentinel)
        .op(0x00);

    // m3: Gas-limited CALL(gas=cd[32], addr=STORAGE_RW_ADDR, value=0, args=cd[64..])
    a.label("m3")
        .op(0x50)
        .push1(64)
        .op(0x36)
        .op(0x03)
        .op(0x80)
        .push1(64)
        .push1(0)
        .op(0x37)
        .push1(0)
        .push1(0)
        .op(0x82)
        .push1(0)
        .push1(0)
        .push20(STORAGE_RW_ADDR)
        .push1(32)
        .op(0x35)
        .op(0xf1)
        .push1(103)
        .op(0x55)
        .push4(STATICCALL_SENTINEL)
        .push1(109)
        .op(0x55)
        .op(0x00);

    // m4: CALL to REVERTER_ADDR -> SSTORE(104, success) + sentinel at 108 + LOG1
    a.label("m4")
        .op(0x50)
        .push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push20(REVERTER_ADDR)
        .op(0x5a)
        .op(0xf1)
        .op(0x80)
        .push1(104)
        .op(0x55)
        .push4(STATICCALL_SENTINEL)
        .push1(108)
        .op(0x55)
        .push1(0)
        .op(0x52)
        .push1(0x44)
        .push1(32)
        .push1(0)
        .op(0xa1)
        .op(0x00);

    // m5: TSTORE(cd[32], cd[64]); if cd[96] != 0 self-CALL(mode=6, slot=cd[32], dest=cd[128])
    a.label("m5")
        .op(0x50)
        .push1(64)
        .op(0x35)
        .push1(32)
        .op(0x35)
        .op(0x5d) // TSTORE
        .push1(96)
        .op(0x35)
        .op(0x15)
        .push_label("m5_done")
        .op(0x57)
        .push1(6)
        .push1(0)
        .op(0x52)
        .push1(32)
        .op(0x35)
        .push1(32)
        .op(0x52)
        .push1(128)
        .op(0x35)
        .push1(64)
        .op(0x52)
        .push1(0)
        .push1(0)
        .push1(96)
        .push1(0)
        .push1(0)
        .op(0x30)
        .op(0x5a)
        .op(0xf1)
        .op(0x50)
        .label("m5_done")
        .op(0x00);

    // m6: TLOAD(cd[32]) -> SSTORE(dest=cd[64], tval) + LOG1
    a.label("m6")
        .op(0x50)
        .push1(32)
        .op(0x35)
        .op(0x5c) // TLOAD
        .op(0x80)
        .push1(0)
        .op(0x52)
        .push1(64)
        .op(0x35)
        .op(0x55) // SSTORE(cd[64], tval)
        .push1(0x66)
        .push1(32)
        .push1(0)
        .op(0xa1) // LOG1
        .op(0x00);

    // m7: PUSH0 + BLOCKHASH(NUMBER - 1) + BLOBBASEFEE + MCOPY -> KECCAK256(0, 128) -> SSTORE(300) + LOG1
    a.label("m7")
        .op(0x50)
        .push1(1)
        .op(0x43)
        .op(0x03)
        .op(0x40)
        .op(0x5f)
        .op(0x52)
        .op(0x4a)
        .push1(32)
        .op(0x52)
        .push1(64)
        .op(0x5f)
        .push1(64)
        .op(0x5e)
        .push1(128)
        .op(0x5f)
        .op(0x20)
        .op(0x80)
        .push2(300)
        .op(0x55)
        .op(0x5f)
        .op(0x52)
        .push1(0x77)
        .push1(32)
        .op(0x5f)
        .op(0xa1)
        .op(0x00);

    // m8: CREATE2 (cd[64] == 0 -> persistent child in slot 400; != 0 -> ephemeral selfdestruct in 401)
    let persistent_init = create2_child_initcode();
    let ephemeral_init = sweep_selfdestruct_bytecode();
    a.label("m8")
        .op(0x50)
        .push1(64)
        .op(0x35)
        .op(0x15)
        .push_label("m8_persist")
        .op(0x57)
        .push22(&ephemeral_init)
        .push1(0)
        .op(0x52)
        .push1(32)
        .op(0x35)
        .push1(22)
        .push1(10)
        .op(0x34)
        .op(0xf5)
        .push2(401)
        .op(0x55)
        .op(0x00)
        .label("m8_persist")
        .push22(&persistent_init)
        .push1(0)
        .op(0x52)
        .push1(32)
        .op(0x35)
        .push1(22)
        .push1(10)
        .push1(0)
        .op(0xf5)
        .push2(400)
        .op(0x55)
        .op(0x00);

    a.finish()
}

/// Precompile runner at `PRECOMPILE_RUNNER_ADDR`:
/// Calldata layout: `[slot_base (32B), precompile_addr (32B), input_bytes...]`
/// Calls `STATICCALL(GAS - 60_000, precompile_addr, input)` — reserving 60,000 gas so even an
/// exceptional precompile halt cleanly records all 3 storage slots + `LOG2` in a succeeding outer tx:
/// - `SSTORE(slot_base, success)`
/// - `SSTORE(slot_base + 1, RETURNDATASIZE)`
/// - `SSTORE(slot_base + 2, KECCAK256(returndata))`
///
/// Plus emits `LOG2(returndata, topic0=precompile_addr, topic1=success)`.
fn precompile_runner_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(64)
        .op(0x36)
        .op(0x03) // input_len
        .op(0x80)
        .push1(64)
        .push1(0)
        .op(0x37) // CALLDATACOPY(0, 64, input_len)
        // STATICCALL(GAS - 60_000, cd[32], 0, input_len, 0, 0)
        .push1(0)
        .push1(0)
        .op(0x82)
        .push1(0)
        .push1(32)
        .op(0x35)
        .push2(60_000)
        .op(0x5a)
        .op(0x03) // GAS - 60_000
        .op(0xfa) // STATICCALL
        .op(0x80)
        .push1(0)
        .op(0x35)
        .op(0x55) // SSTORE(slot_base, success)
        .op(0x3d) // RETURNDATASIZE
        .op(0x80)
        .push1(0)
        .push1(0)
        .op(0x3e) // RETURNDATACOPY
        .op(0x80)
        .push1(0)
        .op(0x35)
        .push1(1)
        .op(0x01)
        .op(0x55) // SSTORE(slot_base + 1, rds)
        .op(0x80)
        .push1(0)
        .op(0x20) // KECCAK256(0, rds)
        .push1(0)
        .op(0x35)
        .push1(2)
        .op(0x01)
        .op(0x55) // SSTORE(slot_base + 2, digest)
        .op(0x81) // DUP2 (success)
        .push1(32)
        .op(0x35) // precompile_addr
        .op(0x82) // DUP3 (rds)
        .push1(0)
        .op(0xa2) // LOG2
        .op(0x00);
    a.finish()
}

/// Osaka arithmetic & EIP-7939 `CLZ` (`0x1e`) differential contract at `OSAKA_ARITH_ADDR`:
/// Calldata layout: `[op (32B), slot (32B), a (32B), b (32B), c (32B)]`
/// - `op == 0`: `CLZ(a)` (opcode `0x1e`, Osaka EIP-7939)
/// - `op == 1`: `MULMOD(a, b, c)` (opcode `0x09`)
/// - `op == 2`: `ADDMOD(a, b, c)` (opcode `0x08`)
/// - `op == 3`: `EXP(a, b)` (opcode `0x0a`)
/// - `op == 4`: `SDIV(a, b)` (opcode `0x05`)
/// - `op == 5`: `SMOD(a, b)` (opcode `0x07`)
/// - `op == 6`: `SAR(a, b)` (opcode `0x1d`)
/// - `op == 7`: `SIGNEXTEND(a, b)` (opcode `0x0b`)
///
/// Stores result in `SSTORE(slot, res)` and emits `LOG1(res, topic0=op)`.
fn osaka_arith_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0).op(0x35);
    for (op_id, lbl) in [
        (0u8, "clz"),
        (1, "mulmod"),
        (2, "addmod"),
        (3, "exp"),
        (4, "sdiv"),
        (5, "smod"),
        (6, "sar"),
        (7, "signextend"),
    ] {
        a.op(0x80).push1(op_id).op(0x14).push_label(lbl).op(0x57);
    }
    a.op(0x00);

    a.label("clz")
        .push1(64)
        .op(0x35)
        .op(0x1e)
        .push_label("store_res")
        .op(0x56);
    a.label("mulmod")
        .push1(128)
        .op(0x35)
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x09)
        .push_label("store_res")
        .op(0x56);
    a.label("addmod")
        .push1(128)
        .op(0x35)
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x08)
        .push_label("store_res")
        .op(0x56);
    a.label("exp")
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x0a)
        .push_label("store_res")
        .op(0x56);
    a.label("sdiv")
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x05)
        .push_label("store_res")
        .op(0x56);
    a.label("smod")
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x07)
        .push_label("store_res")
        .op(0x56);
    a.label("sar")
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x1d)
        .push_label("store_res")
        .op(0x56);
    a.label("signextend")
        .push1(96)
        .op(0x35)
        .push1(64)
        .op(0x35)
        .op(0x0b)
        .push_label("store_res")
        .op(0x56);

    a.label("store_res")
        .op(0x80)
        .push1(0)
        .op(0x52)
        .push1(32)
        .op(0x35)
        .op(0x55)
        .push1(32)
        .push1(0)
        .op(0xa1)
        .op(0x00);

    a.finish()
}

fn encode_words(words: &[U256]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 32);
    for w in words {
        out.extend_from_slice(&w.to_big_endian());
    }
    out
}

fn encode_hub_call(mode: u64, rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + rest.len());
    out.extend_from_slice(&encode_u256(mode));
    out.extend_from_slice(rest);
    out
}

fn encode_hub_staticcall(target: Address, dest_slot: u64, inner_calldata: &[u8]) -> Vec<u8> {
    let mut rest = Vec::with_capacity(64 + inner_calldata.len());
    let mut addr_word = [0u8; 32];
    addr_word[12..32].copy_from_slice(target.as_bytes());
    rest.extend_from_slice(&addr_word);
    rest.extend_from_slice(&encode_u256(dest_slot));
    rest.extend_from_slice(inner_calldata);
    encode_hub_call(2, &rest)
}

fn encode_precompile_call(slot_base: u64, precompile: Address, input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + input.len());
    out.extend_from_slice(&encode_u256(slot_base));
    let mut addr_word = [0u8; 32];
    addr_word[12..32].copy_from_slice(precompile.as_bytes());
    out.extend_from_slice(&addr_word);
    out.extend_from_slice(input);
    out
}

fn encode_osaka_arith(op: u64, slot: u64, a: U256, b: U256, c: U256) -> Vec<u8> {
    encode_words(&[U256::from(op), U256::from(slot), a, b, c])
}

/// 56-byte EIP-7002 withdrawal request calldata (`48B validator pubkey || 8B amount_gwei`).
fn encode_eip7002_withdrawal_request(pubkey_byte: u8, amount_gwei: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(56);
    out.extend_from_slice(&[pubkey_byte; 48]);
    out.extend_from_slice(&amount_gwei.to_be_bytes());
    out
}

// ---------------------------------------------------------------------------
// Independent Full-Block Multi-Tx Reference Oracle backed by `revm 43.0.3`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BlockHashDbError(String);

impl std::fmt::Display for BlockHashDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BlockHashDbError {}

impl DBErrorMarker for BlockHashDbError {}

#[derive(Clone, Default)]
struct BlockHashDb {
    block_hashes: BTreeMap<u64, RB256>,
}

impl DatabaseRef for BlockHashDb {
    type Error = BlockHashDbError;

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
        self.block_hashes
            .get(&number)
            .copied()
            .ok_or_else(|| BlockHashDbError(format!("missing block hash for height {number}")))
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

fn from_ru256(v: RU256) -> U256 {
    U256::from_big_endian(&v.to_be_bytes::<32>())
}

fn to_rb256(h: H256) -> RB256 {
    RB256::from(h.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxExecKind {
    Success,
    Revert,
    Halt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TxOracleOutcome {
    kind: TxExecKind,
    succeeded: bool,
    gas_used: u64,
    cumulative_gas_used: u64,
    logs: Vec<Log>,
}

#[derive(Debug, Clone)]
struct RevmBlockOutcome {
    tx_outcomes: Vec<TxOracleOutcome>,
    receipts: Vec<Receipt>,
    total_gas_used: u64,
    receipts_root: H256,
    logs_bloom: ethrex_common::Bloom,
    raw_requests: Vec<Bytes>,
    requests_hash: H256,
    state_root: H256,
    accounts: AccountMap,
    storages: StorageMap,
}

#[allow(dead_code)]
#[derive(Debug)]
enum RevmBlockError {
    InvalidTx {
        tx_idx: usize,
        err: InvalidTransaction,
    },
    InvalidHeader(InvalidHeader),
    SenderRecoveryFailed {
        tx_idx: usize,
        detail: String,
    },
    BlockGasLimitExceeded {
        tx_idx: usize,
        cumulative: u64,
        tx_gas_limit: u64,
        block_gas_limit: u64,
    },
    Internal(String),
}

#[derive(Clone)]
struct RevmChainOracle {
    db: CacheDB<BlockHashDb>,
    spec: SpecId,
    chain_id: u64,
}

impl RevmChainOracle {
    fn from_genesis(genesis: &Genesis, genesis_hash: H256, spec: SpecId) -> Self {
        let mut base = BlockHashDb::default();
        base.block_hashes.insert(0, to_rb256(genesis_hash));
        let mut db = CacheDB::new(base);

        for (&addr, gacct) in &genesis.alloc {
            let code_bytes = RBytes::copy_from_slice(gacct.code.as_ref());
            let code = RBytecode::new_raw(code_bytes);
            let code_hash = code.hash_slow();
            db.insert_account_info(
                to_raddr(addr),
                RAccountInfo {
                    balance: to_ru256(gacct.balance),
                    nonce: gacct.nonce,
                    code_hash,
                    account_id: None,
                    code: Some(code),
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
        }
    }

    fn execute_block(&mut self, block: &Block) -> Result<RevmBlockOutcome, RevmBlockError> {
        let header = &block.header;
        let base_fee = header
            .base_fee_per_gas
            .ok_or_else(|| RevmBlockError::Internal("missing header.base_fee_per_gas".into()))?;
        let excess_blob_gas = header
            .excess_blob_gas
            .ok_or_else(|| RevmBlockError::Internal("missing header.excess_blob_gas".into()))?;
        let beacon_root = header.parent_beacon_block_root.ok_or_else(|| {
            RevmBlockError::Internal("missing header.parent_beacon_block_root".into())
        })?;

        let mut cfg = CfgEnv::new_with_spec(self.spec);
        cfg.chain_id = self.chain_id;
        cfg.blob_base_fee_update_fraction = Some(PRAGUE_BLOB_BASE_FEE_UPDATE_FRACTION);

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
                PRAGUE_BLOB_BASE_FEE_UPDATE_FRACTION,
            )),
            slot_num: 0,
        };

        let db_clone = self.db.clone();
        let mut evm = Context::mainnet()
            .with_db(db_clone)
            .with_cfg(cfg)
            .with_block(block_env)
            .build_mainnet();

        // 1. Pre-execution system calls (EIP-4788 beacon roots & EIP-2935 block hash history).
        //    Per Prague/Osaka Execution Specs, EIP-4788 & EIP-2935 are unchecked system calls
        //    (no-op if contract has no code, ignore revert), while EIP-7002 & EIP-7251 are
        //    checked system calls (must have code and return Success).
        let run_sys_call = |evm: &mut revm::MainnetEvm<
            revm::Context<BlockEnv, TxEnv, CfgEnv, CacheDB<BlockHashDb>>,
        >,
                            label: &str,
                            addr: Address,
                            input: RBytes,
                            checked: bool|
         -> Result<RBytes, RevmBlockError> {
            let has_code = evm
                .ctx
                .journaled_state
                .database
                .cache
                .accounts
                .get(&to_raddr(addr))
                .is_some_and(|a| a.info.code_hash != revm::primitives::KECCAK_EMPTY);
            if !has_code {
                if checked {
                    return Err(RevmBlockError::Internal(format!(
                        "{label}: mandatory system contract {addr:?} missing code"
                    )));
                }
                return Ok(RBytes::new());
            }
            let res = evm
                .system_call_commit(to_raddr(addr), input)
                .map_err(|e| RevmBlockError::Internal(format!("{label}: {e:?}")))?;
            match res {
                ExecutionResult::Success { output, .. } => Ok(output.into_data()),
                other if !checked => {
                    let _ = other;
                    Ok(RBytes::new())
                }
                other => Err(RevmBlockError::Internal(format!(
                    "{label}: checked system call did not succeed: {other:?}"
                ))),
            }
        };

        // Fixture prerequisite sanity: our test genesis deploys both EIP-4788 & EIP-2935 contracts.
        debug_assert!(
            evm.ctx
                .journaled_state
                .database
                .cache
                .accounts
                .get(&to_raddr(BEACON_ROOTS_ADDR))
                .is_some_and(|a| a.info.code_hash != revm::primitives::KECCAK_EMPTY),
            "test fixture genesis must deploy EIP-4788 beacon roots contract"
        );
        run_sys_call(
            &mut evm,
            "EIP-4788 beacon roots",
            BEACON_ROOTS_ADDR,
            RBytes::copy_from_slice(beacon_root.as_bytes()),
            false,
        )?;
        if header.number > 0 {
            debug_assert!(
                evm.ctx
                    .journaled_state
                    .database
                    .cache
                    .accounts
                    .get(&to_raddr(HISTORY_STORAGE_ADDR))
                    .is_some_and(|a| a.info.code_hash != revm::primitives::KECCAK_EMPTY),
                "test fixture genesis must deploy EIP-2935 history storage contract"
            );
            run_sys_call(
                &mut evm,
                "EIP-2935 block hash history",
                HISTORY_STORAGE_ADDR,
                RBytes::copy_from_slice(header.parent_hash.as_bytes()),
                false,
            )?;
        }

        // 2. Multi-tx execution loop with cumulative block gas accounting.
        let mut tx_outcomes = Vec::with_capacity(block.body.transactions.len());
        let mut receipts = Vec::with_capacity(block.body.transactions.len());
        let mut cumulative_gas_used = 0u64;

        for (tx_idx, tx) in block.body.transactions.iter().enumerate() {
            let tx_gas_limit = tx.gas_limit();
            if cumulative_gas_used.saturating_add(tx_gas_limit) > header.gas_limit {
                return Err(RevmBlockError::BlockGasLimitExceeded {
                    tx_idx,
                    cumulative: cumulative_gas_used,
                    tx_gas_limit,
                    block_gas_limit: header.gas_limit,
                });
            }

            let tx_env = tx_to_revm_env(tx_idx, tx)?;
            let exec_res = match evm.transact_commit(tx_env) {
                Ok(res) => res,
                Err(EVMError::Transaction(err)) => {
                    return Err(RevmBlockError::InvalidTx { tx_idx, err });
                }
                Err(EVMError::Header(err)) => {
                    return Err(RevmBlockError::InvalidHeader(err));
                }
                Err(err) => {
                    return Err(RevmBlockError::Internal(format!("{err:?}")));
                }
            };

            let (kind, succeeded, gas_used, revm_logs) = match exec_res {
                ExecutionResult::Success { gas, logs, .. } => {
                    (TxExecKind::Success, true, gas.tx_gas_used(), logs)
                }
                ExecutionResult::Revert { gas, logs, .. } => {
                    (TxExecKind::Revert, false, gas.tx_gas_used(), logs)
                }
                ExecutionResult::Halt { gas, logs, .. } => {
                    (TxExecKind::Halt, false, gas.tx_gas_used(), logs)
                }
            };
            cumulative_gas_used = cumulative_gas_used.saturating_add(gas_used);
            let ethrex_logs: Vec<Log> = revm_logs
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

            receipts.push(Receipt::new(
                tx.tx_type(),
                succeeded,
                cumulative_gas_used,
                ethrex_logs.clone(),
            ));
            tx_outcomes.push(TxOracleOutcome {
                kind,
                succeeded,
                gas_used,
                cumulative_gas_used,
                logs: ethrex_logs,
            });
        }

        // 3. Post-execution EIP-4895 withdrawals FIRST (per Prague & Osaka Execution Specs!).
        //    Zero-amount withdrawal does not create an absent account, and touches/prunes an
        //    already-present EIP-161 empty account.
        if let Some(withdrawals) = &block.body.withdrawals {
            for w in withdrawals {
                let raddr = to_raddr(w.address);
                if w.amount == 0 {
                    if let Some(existing) = evm
                        .ctx
                        .journaled_state
                        .database
                        .cache
                        .accounts
                        .get_mut(&raddr)
                        && existing.info.nonce == 0
                        && existing.info.balance.is_zero()
                        && existing.info.code_hash == revm::primitives::KECCAK_EMPTY
                    {
                        existing.account_state = revm::database::AccountState::NotExisting;
                    }
                    continue;
                }
                let wei = U256::from(w.amount).saturating_mul(U256::from(1_000_000_000u64));
                let existing = evm
                    .ctx
                    .journaled_state
                    .database
                    .cache
                    .accounts
                    .get(&raddr)
                    .map(|a| a.info.clone());
                let mut info = existing.unwrap_or_default();
                info.balance = info.balance.saturating_add(to_ru256(wei));
                evm.ctx
                    .journaled_state
                    .database
                    .insert_account_info(raddr, info);
            }
        }

        // 4. Post-execution EIP-7685 requests AFTER withdrawals (strict checked system calls!).
        //    Guard: our corpus emits zero EIP-6110 deposit contract logs; fail loudly if a future
        //    fixture ever emits logs from the deposit contract (`0x00000000219ab540356cbb839cbe05303d7705fa`)
        //    rather than silently omitting EIP-6110 extraction.
        let deposit_contract =
            Address::from_slice(&hex_to_bytes("00000000219ab540356cbb839cbe05303d7705fa"));
        for r in &receipts {
            if r.logs.iter().any(|l| l.address == deposit_contract) {
                return Err(RevmBlockError::Internal(
                    "EIP-6110 deposit log observed but oracle omits deposit extraction".into(),
                ));
            }
        }
        //    Retain non-empty raw request bytes (`len > 1`) and hash them independently via our
        //    pure-Rust FIPS 180-4 SHA-256 implementation (zero shared `compute_requests_hash`).
        let mut raw_requests: Vec<Bytes> = Vec::new();
        for (req_type, label, addr) in [
            (
                0x01u8,
                "EIP-7002 withdrawal requests",
                WITHDRAWAL_REQUEST_ADDR,
            ),
            (
                0x02u8,
                "EIP-7251 consolidation requests",
                CONSOLIDATION_REQUEST_ADDR,
            ),
        ] {
            let output = run_sys_call(&mut evm, label, addr, RBytes::new(), true)?;
            if !output.is_empty() {
                let mut raw = Vec::with_capacity(1 + output.len());
                raw.push(req_type);
                raw.extend_from_slice(output.as_ref());
                raw_requests.push(Bytes::from(raw));
            }
        }
        let requests_hash = compute_requests_hash_independent(&raw_requests);

        // 5. Commit updated `revm` DB and record this block's hash for future `BLOCKHASH` reads.
        let mut updated_db = evm.ctx.journaled_state.database;
        updated_db
            .db
            .block_hashes
            .insert(header.number, to_rb256(header.hash()));
        self.db = updated_db;

        // 6. Compute receipts root, logs bloom, and full MPT world state directly from `revm` DB.
        let (receipts_root, logs_bloom) =
            compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
        let (state_root, accounts, storages) = self.compute_mpt_world_state();

        Ok(RevmBlockOutcome {
            tx_outcomes,
            receipts,
            total_gas_used: cumulative_gas_used,
            receipts_root,
            logs_bloom,
            raw_requests,
            requests_hash,
            state_root,
            accounts,
            storages,
        })
    }

    fn compute_mpt_world_state(&self) -> (H256, AccountMap, StorageMap) {
        let mut accounts = BTreeMap::new();
        let mut storages = BTreeMap::new();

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
                    let slot_bytes = slot_u256.to_be_bytes::<32>();
                    acct_slots.insert(keccak(slot_bytes), val);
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
            if !acct_slots.is_empty() {
                storages.insert(acct_hash, acct_slots);
            }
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
        let state_root = acct_trie.hash_no_commit(&NativeCrypto);
        (state_root, accounts, storages)
    }
}

fn tx_to_revm_env(tx_idx: usize, tx: &Transaction) -> Result<TxEnv, RevmBlockError> {
    let caller = tx
        .sender(&NativeCrypto)
        .map_err(|e| RevmBlockError::SenderRecoveryFailed {
            tx_idx,
            detail: e.to_string(),
        })?;

    let to_rkind = |k: &TxKind| match k {
        TxKind::Call(addr) => RTxKind::Call(to_raddr(*addr)),
        TxKind::Create => RTxKind::Create,
    };
    let to_access_list = |al: &[(Address, Vec<H256>)]| {
        RAccessList(
            al.iter()
                .map(|(addr, keys)| RAccessListItem {
                    address: to_raddr(*addr),
                    storage_keys: keys.iter().map(|k| to_rb256(*k)).collect(),
                })
                .collect(),
        )
    };

    match tx {
        Transaction::LegacyTransaction(t) => {
            let gas_price = u128::try_from(t.gas_price)
                .map_err(|_| RevmBlockError::Internal("legacy gas_price overflows u128".into()))?;
            Ok(TxEnv {
                tx_type: 0,
                caller: to_raddr(caller),
                gas_limit: t.gas,
                gas_price,
                kind: to_rkind(&t.to),
                value: to_ru256(t.value),
                data: RBytes::copy_from_slice(t.data.as_ref()),
                nonce: t.nonce,
                chain_id: tx.chain_id(),
                access_list: RAccessList::default(),
                gas_priority_fee: None,
                blob_hashes: Vec::new(),
                max_fee_per_blob_gas: 0,
                authorization_list: Vec::new(),
            })
        }
        Transaction::EIP2930Transaction(t) => {
            let gas_price = u128::try_from(t.gas_price).map_err(|_| {
                RevmBlockError::Internal("EIP-2930 gas_price overflows u128".into())
            })?;
            Ok(TxEnv {
                tx_type: 1,
                caller: to_raddr(caller),
                gas_limit: t.gas_limit,
                gas_price,
                kind: to_rkind(&t.to),
                value: to_ru256(t.value),
                data: RBytes::copy_from_slice(t.data.as_ref()),
                nonce: t.nonce,
                chain_id: Some(t.chain_id),
                access_list: to_access_list(&t.access_list),
                gas_priority_fee: None,
                blob_hashes: Vec::new(),
                max_fee_per_blob_gas: 0,
                authorization_list: Vec::new(),
            })
        }
        Transaction::EIP1559Transaction(t) => Ok(TxEnv {
            tx_type: 2,
            caller: to_raddr(caller),
            gas_limit: t.gas_limit,
            gas_price: u128::try_from(t.max_fee_per_gas).map_err(|_| {
                RevmBlockError::Internal("EIP-1559 max_fee_per_gas overflows u128".into())
            })?,
            kind: to_rkind(&t.to),
            value: to_ru256(t.value),
            data: RBytes::copy_from_slice(t.data.as_ref()),
            nonce: t.nonce,
            chain_id: Some(t.chain_id),
            access_list: to_access_list(&t.access_list),
            gas_priority_fee: Some(u128::try_from(t.max_priority_fee_per_gas).map_err(|_| {
                RevmBlockError::Internal("EIP-1559 max_priority_fee_per_gas overflows u128".into())
            })?),
            blob_hashes: Vec::new(),
            max_fee_per_blob_gas: 0,
            authorization_list: Vec::new(),
        }),
        Transaction::EIP7702Transaction(t) => {
            let mut auth_list = Vec::with_capacity(t.authorization_list.len());
            for auth in &t.authorization_list {
                let y_parity = u8::try_from(auth.y_parity).map_err(|_| {
                    RevmBlockError::Internal("EIP-7702 auth y_parity overflows u8".into())
                })?;
                auth_list.push(Either::Left(RSignedAuthorization::new_unchecked(
                    RAuthorization {
                        chain_id: to_ru256(auth.chain_id),
                        address: to_raddr(auth.address),
                        nonce: auth.nonce,
                    },
                    y_parity,
                    to_ru256(auth.r_signature),
                    to_ru256(auth.s_signature),
                )));
            }
            Ok(TxEnv {
                tx_type: 4,
                caller: to_raddr(caller),
                gas_limit: t.gas_limit,
                gas_price: u128::try_from(t.max_fee_per_gas).map_err(|_| {
                    RevmBlockError::Internal("EIP-7702 max_fee_per_gas overflows u128".into())
                })?,
                kind: RTxKind::Call(to_raddr(t.to)),
                value: to_ru256(t.value),
                data: RBytes::copy_from_slice(t.data.as_ref()),
                nonce: t.nonce,
                chain_id: Some(t.chain_id),
                access_list: to_access_list(&t.access_list),
                gas_priority_fee: Some(u128::try_from(t.max_priority_fee_per_gas).map_err(
                    |_| {
                        RevmBlockError::Internal(
                            "EIP-7702 max_priority_fee_per_gas overflows u128".into(),
                        )
                    },
                )?),
                blob_hashes: Vec::new(),
                max_fee_per_blob_gas: 0,
                authorization_list: auth_list,
            })
        }
        other => Err(RevmBlockError::Internal(format!(
            "unsupported tx variant in P0.G6 oracle: {:?}",
            other.tx_type()
        ))),
    }
}

// ---------------------------------------------------------------------------
// Genesis, state inspection, Block-STM & 6-way chain differential helpers
// ---------------------------------------------------------------------------

fn build_diff_genesis(osaka_enabled: bool, senders: &[TestAccount]) -> Genesis {
    let mut genesis = build_test_genesis("fixtures/genesis/l1.json", senders);
    genesis.config.prague_time = Some(0);
    genesis.config.osaka_time = if osaka_enabled { Some(0) } else { None };
    genesis.config.amsterdam_time = None;

    for (addr, code) in [
        (CODE_FACTORY_ADDR, code_factory_code()),
        (MULTITX_HUB_ADDR, multitx_hub_code()),
        (PRECOMPILE_RUNNER_ADDR, precompile_runner_code()),
        (OSAKA_ARITH_ADDR, osaka_arith_code()),
        (REVERTER_ADDR, reverter_code()),
        (GAS_BURNER_ADDR, gas_burner_code()),
    ] {
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code,
                storage: BTreeMap::new(),
                balance: U256::from(10_000_000_000_000_000_000u128),
                nonce: 1,
            },
        );
    }

    let mut ro_storage = BTreeMap::new();
    ro_storage.insert(U256::from(7u64), U256::from(READONLY_SEED_VALUE));
    genesis.alloc.insert(
        READONLY_TARGET_ADDR,
        GenesisAccount {
            code: readonly_target_code(),
            storage: ro_storage,
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis
}

fn build_block_args(
    parent_hash: H256,
    timestamp: u64,
    withdrawals: Vec<Withdrawal>,
    seed_byte: u8,
) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent: parent_hash,
        timestamp,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(seed_byte),
        withdrawals: Some(withdrawals),
        beacon_root: Some(H256::repeat_byte(seed_byte.wrapping_add(1))),
        version: 3,
        slot_number: None,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    }
}

fn collect_memory_world_state(
    label: &str,
    store: &Store,
    state_root: H256,
) -> (AccountMap, StorageMap) {
    let mut accounts = BTreeMap::new();
    let mut storages = BTreeMap::new();
    for (acct_hash, acct) in store
        .iter_accounts_from(state_root, H256::zero())
        .unwrap_or_else(|e| panic!("{label}: serial_mpt iter_accounts_from: {e}"))
    {
        if acct.storage_root != *EMPTY_TRIE_HASH
            && let Some(iter) = store
                .iter_storage_from(state_root, acct_hash, H256::zero())
                .unwrap_or_else(|e| {
                    panic!("{label}: serial_mpt iter_storage_from({acct_hash:#x}): {e}")
                })
        {
            let mut slots = BTreeMap::new();
            for (sh, v) in iter {
                slots.insert(sh, v);
            }
            if !slots.is_empty() {
                storages.insert(acct_hash, slots);
            }
        }
        accounts.insert(acct_hash, acct);
    }
    (accounts, storages)
}

fn collect_ethrexdb_accounts(label: &str, store: &Store) -> AccountMap {
    let mut accounts = BTreeMap::new();
    let visited = store
        .visit_inline_merkle_v2_accounts(&mut |acct_hash, acct| {
            accounts.insert(acct_hash, acct);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{label}: visit_inline_merkle_v2_accounts: {e}"));
    assert!(visited, "{label}: EthrexDbHybrid v2 visitor did not run");
    accounts
}

fn assert_ethrexdb_flat_storage_matches_revm(
    label: &str,
    edb_backend: &EthrexDbHybridBackend,
    prev_storages: &StorageMap,
    revm_storages: &StorageMap,
) {
    let snap = edb_backend
        .begin_snapshot_read()
        .unwrap_or_else(|e| panic!("{label}: edb begin_snapshot_read: {e}"));
    // 1. Every expected non-zero slot in revm MUST match EthrexDB flat storage exactly.
    for (&acct_hash, slots) in revm_storages {
        for (&slot_hash, &expected_val) in slots {
            let actual = snap
                .get_flat_storage_typed(&acct_hash.0, &slot_hash.0)
                .unwrap_or_else(|| panic!("{label}: edb get_flat_storage_typed unsupported"))
                .unwrap_or_else(|e| {
                    panic!("{label}: edb flat storage({acct_hash:#x}, {slot_hash:#x}): {e}")
                })
                .filter(|v| !v.is_zero());
            assert_eq!(
                actual,
                Some(expected_val),
                "{label}: EthrexDB v6 flat storage diverged from revm at ({acct_hash:#x}, {slot_hash:#x})"
            );
        }
    }
    // 2. Every slot that existed in the parent block but was deleted in this block MUST be
    //    physically absent (`None`, not a zero-valued row!) in EthrexDB flat storage.
    for (&acct_hash, prev_slots) in prev_storages {
        let cur_slots = revm_storages.get(&acct_hash);
        for &slot_hash in prev_slots.keys() {
            if cur_slots.is_some_and(|m| m.contains_key(&slot_hash)) {
                continue;
            }
            let actual_raw = snap
                .get_flat_storage_typed(&acct_hash.0, &slot_hash.0)
                .unwrap_or_else(|| panic!("{label}: edb get_flat_storage_typed unsupported"))
                .unwrap_or_else(|e| {
                    panic!("{label}: edb deleted flat storage({acct_hash:#x}, {slot_hash:#x}): {e}")
                });
            assert_eq!(
                actual_raw, None,
                "{label}: stale row survived deletion in EthrexDB flat storage at ({acct_hash:#x}, {slot_hash:#x})"
            );
        }
    }
}

/// Independently applies a merged `AccountUpdate` transition map onto a parent `(AccountMap,
/// StorageMap)` and recomputes the full MPT `state_root` from scratch. Used to verify explicit
/// Block-STM's streamed `merkle_rx` updates directly against `revm_out.state_root`!
fn compute_mpt_root_applying_updates(
    parent_accounts: &AccountMap,
    parent_storages: &StorageMap,
    updates: &BTreeMap<Address, CanonicalAccountUpdate>,
) -> H256 {
    let mut accounts = parent_accounts.clone();
    let mut storages = parent_storages.clone();

    for (&addr, upd) in updates {
        let ah = keccak(addr.as_bytes());
        if upd.removed {
            accounts.remove(&ah);
            storages.remove(&ah);
            continue;
        }
        if upd.removed_storage {
            storages.remove(&ah);
        }
        if !upd.storage.is_empty() {
            let entry = storages.entry(ah).or_default();
            for (&slot, &val) in &upd.storage {
                let sh = keccak(slot.as_bytes());
                if val.is_zero() {
                    entry.remove(&sh);
                } else {
                    entry.insert(sh, val);
                }
            }
            if entry.is_empty() {
                storages.remove(&ah);
            }
        }
        let storage_root = match storages.get(&ah) {
            None => *EMPTY_TRIE_HASH,
            Some(slots) if slots.is_empty() => *EMPTY_TRIE_HASH,
            Some(slots) => {
                let mut st_trie = Trie::empty_in_memory();
                for (&sh, &v) in slots {
                    st_trie
                        .insert(sh.0.to_vec(), v.encode_to_vec())
                        .unwrap_or_else(|e| panic!("stm preview storage trie insert: {e}"));
                }
                st_trie.hash_no_commit(&NativeCrypto)
            }
        };
        let mut acct = accounts.get(&ah).copied().unwrap_or(AccountState {
            nonce: 0,
            balance: U256::zero(),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        });
        if let Some(ref info) = upd.info {
            acct.nonce = info.nonce;
            acct.balance = info.balance;
            acct.code_hash = info.code_hash;
            if let Some((ch, _)) = &upd.code {
                assert_eq!(
                    info.code_hash, *ch,
                    "AccountUpdate code.hash must match info.code_hash for {addr:?}"
                );
            }
        } else if let Some((ch, _)) = &upd.code {
            acct.code_hash = *ch;
        }
        acct.storage_root = storage_root;
        accounts.insert(ah, acct);
    }

    let mut acct_trie = Trie::empty_in_memory();
    for (&ah, acct) in &accounts {
        acct_trie
            .insert(ah.0.to_vec(), acct.encode_to_vec())
            .unwrap_or_else(|e| panic!("stm preview account trie insert: {e}"));
    }
    acct_trie.hash_no_commit(&NativeCrypto)
}

#[derive(Debug, PartialEq, Eq)]
struct CanonicalAccountUpdate {
    removed: bool,
    removed_storage: bool,
    info: Option<AccountInfo>,
    code: Option<(H256, Bytes)>,
    storage: BTreeMap<H256, U256>,
}

fn merge_and_canonicalize_updates(
    batches: Vec<Vec<AccountUpdate>>,
) -> BTreeMap<Address, CanonicalAccountUpdate> {
    let mut merged: BTreeMap<Address, AccountUpdate> = BTreeMap::new();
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
}

#[allow(clippy::too_many_arguments)]
fn assert_block_stm_parity_on_block(
    label: &str,
    store: &Store,
    parent_header: &BlockHeader,
    parent_revm_accounts: &AccountMap,
    parent_revm_storages: &StorageMap,
    block: &Block,
    revm_out: &RevmBlockOutcome,
    min_warmed_senders: usize,
) {
    let vm_db = StoreVmDatabase::new(store.clone(), parent_header.clone())
        .unwrap_or_else(|e| panic!("{label}: StoreVmDatabase for Block-STM: {e}"));
    let mut stm_evm = Evm::new_for_l1(vm_db, Arc::new(NativeCrypto));
    let store_for_warm = Arc::clone(&stm_evm.db.store);
    let warmed = Arc::new(WarmedTxs::new(block.body.transactions.len()));
    warmed.set_parent_store(&store_for_warm);

    let cancelled = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let warm_ref = &warmed;
        let cancel_ref = &cancelled;
        let warming = scope.spawn(move || {
            LEVM::warm_block(
                block,
                store_for_warm,
                VMType::L1,
                &NativeCrypto,
                cancel_ref,
                None,
                Some(warm_ref),
                false,
                None,
                None,
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while warmed.warmed_count() < min_warmed_senders && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let reached = warmed.warmed_count() >= min_warmed_senders;
        warmed.finish();
        warming
            .join()
            .unwrap_or_else(|_| panic!("{label}: Block-STM warm_block thread panicked"))
            .unwrap_or_else(|e| panic!("{label}: LEVM::warm_block: {e}"));
        assert!(
            reached,
            "{label}: Block-STM warmer timed out before capturing >= {min_warmed_senders} txs (got {})",
            warmed.warmed_count()
        );
    });

    let queue_len = AtomicUsize::new(0);
    let (merkle_tx, merkle_rx) = std::sync::mpsc::channel();
    let (stm_res, _) = stm_evm
        .execute_block_pipeline(
            block,
            Some(merkle_tx),
            &queue_len,
            None,
            false,
            Some(&warmed),
        )
        .unwrap_or_else(|e| panic!("{label}: Block-STM execute_block_pipeline: {e}"));
    assert!(
        warmed.reused_holds_passed() >= 1,
        "{label}: Block-STM canonical execution MUST reuse >= 1 speculatively warmed capture (reused_holds_passed={})",
        warmed.reused_holds_passed()
    );
    assert!(
        !warmed.is_conflict_circuit_tripped(),
        "{label}: Block-STM conflict circuit breaker should not trip"
    );
    let streamed_batches: Vec<Vec<AccountUpdate>> = merkle_rx.into_iter().collect();
    assert!(
        !streamed_batches.is_empty(),
        "{label}: execute_block_pipeline must stream AccountUpdate batches to merkle_rx"
    );
    let residual = stm_evm
        .get_state_transitions()
        .unwrap_or_else(|e| panic!("{label}: Block-STM residual get_state_transitions: {e}"));
    assert!(
        residual.is_empty(),
        "{label}: execute_block_pipeline must flush ALL transitions to merkle_rx (residual={})",
        residual.len()
    );

    let serial_db = StoreVmDatabase::new(store.clone(), parent_header.clone())
        .unwrap_or_else(|e| panic!("{label}: StoreVmDatabase for serial ref: {e}"));
    let mut serial_evm = Evm::new_for_l1(serial_db, Arc::new(NativeCrypto));
    let (serial_res, _) = serial_evm
        .execute_block(block)
        .unwrap_or_else(|e| panic!("{label}: serial execute_block: {e}"));

    // Direct parity against BOTH serial LEVM AND independent `revm` oracle!
    assert_eq!(
        stm_res.receipts, serial_res.receipts,
        "{label}: Block-STM receipts diverged from serial LEVM"
    );
    assert_eq!(
        stm_res.receipts, revm_out.receipts,
        "{label}: Block-STM receipts diverged directly from revm!"
    );
    assert_eq!(
        stm_res.block_gas_used, revm_out.total_gas_used,
        "{label}: Block-STM gas_used diverged from revm"
    );
    let stm_reqs: Vec<EncodedRequests> = stm_res.requests.iter().map(|r| r.encode()).collect();
    let serial_reqs: Vec<EncodedRequests> =
        serial_res.requests.iter().map(|r| r.encode()).collect();
    let stm_non_empty_reqs: Vec<Bytes> = stm_reqs
        .iter()
        .filter(|r| r.0.len() > 1)
        .map(|r| r.0.clone())
        .collect();
    let serial_non_empty_reqs: Vec<Bytes> = serial_reqs
        .iter()
        .filter(|r| r.0.len() > 1)
        .map(|r| r.0.clone())
        .collect();
    assert_eq!(
        stm_non_empty_reqs, serial_non_empty_reqs,
        "{label}: Block-STM EIP-7685 raw requests diverged from serial LEVM"
    );
    assert_eq!(
        stm_non_empty_reqs, revm_out.raw_requests,
        "{label}: Block-STM EIP-7685 raw requests diverged directly from revm!"
    );
    assert_eq!(
        Some(compute_requests_hash_independent(&stm_non_empty_reqs)),
        block.header.requests_hash,
        "{label}: Block-STM independent requests_hash diverged from block header"
    );

    let strip_pre_zero_noops = |updates: &mut BTreeMap<Address, CanonicalAccountUpdate>| {
        for (&addr, upd) in updates.iter_mut() {
            upd.storage.retain(|&slot, &mut val| {
                if !val.is_zero() {
                    return true;
                }
                // Preserve EVERY genuine non-zero -> 0 deletion! Only drop transient
                // `0 -> X -> 0` writes (e.g. EIP-7002 queue head/tail written by a tx
                // and cleared back to 0 by the end-of-block system call) whose pre-block
                // value was already 0.
                let prev = store
                    .get_storage_at_root(parent_header.state_root, addr, slot)
                    .unwrap_or_else(|e| panic!("{label}: pre-block storage lookup: {e}"))
                    .unwrap_or_default();
                !prev.is_zero()
            });
        }
    };

    let mut stm_updates = merge_and_canonicalize_updates(streamed_batches);
    let mut serial_updates = merge_and_canonicalize_updates(vec![
        serial_evm
            .get_state_transitions()
            .unwrap_or_else(|e| panic!("{label}: serial get_state_transitions: {e}")),
    ]);
    strip_pre_zero_noops(&mut stm_updates);
    strip_pre_zero_noops(&mut serial_updates);
    assert!(
        !stm_updates.is_empty(),
        "{label}: Block-STM streamed updates must be non-empty"
    );
    assert_eq!(
        stm_updates, serial_updates,
        "{label}: Block-STM streamed AccountUpdate transitions diverged from serial LEVM"
    );

    // Direct independent MPT state_root preview from Block-STM's merged transition stream vs revm!
    let stm_preview_root =
        compute_mpt_root_applying_updates(parent_revm_accounts, parent_revm_storages, &stm_updates);
    assert_eq!(
        stm_preview_root, revm_out.state_root,
        "{label}: independent MPT root computed directly from Block-STM streamed updates diverged from revm!"
    );
}

struct ChainDiffResult {
    blocks: Vec<Block>,
    per_block_revm: Vec<RevmBlockOutcome>,
    final_revm: RevmBlockOutcome,
    total_txs: usize,
    reverted_txs: usize,
    halted_txs: usize,
    non_empty_requests_blocks: usize,
}

/// Core 6-way differential runner executing a sequence of multi-tx blocks across:
///   1. `build_payload_with_transactions` (in-memory MPT & EthrexDB v6 — full `PayloadBuildResult` parity!)
///   2. Independent `revm 43.0.3` full-block reference oracle
///   3. Serial LEVM on `in-memory MPT` (`add_block`)
///   4. Optimized pipeline on `EthrexDbHybrid` v6 + `.lidx` + `CodeSlab` (`add_block_pipeline` +
///      `FlatStateCache` + `verify_inline_merkle_v2()` + flat storage + hash-addressed CodeSlab)
///   5. Explicit Block-STM (`WarmedTxs` + `LEVM::warm_block` + `execute_block_pipeline`)
///   6. Stateless `ethrex-guest-program` (per-block on EthrexDB + full 8-block chain on in-memory MPT +
///      1-bit `InvalidFinalStateTrie` negative probe)
async fn run_six_way_chain_differential(
    suite_label: &str,
    genesis: Genesis,
    spec: SpecId,
    block_specs: Vec<(BuildPayloadArgs, Vec<Transaction>, usize)>,
) -> ChainDiffResult {
    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));

    let mut serial_mpt_store = open_memory_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("{suite_label}: serial_mpt genesis: {e}"));
    let (mut edb_store, edb_backend) = open_hybrid_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("{suite_label}: edb genesis: {e}"));

    let genesis_hdr = serial_mpt_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("{suite_label}: genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("{suite_label}: missing genesis hdr"));
    let genesis_hash = genesis_hdr.hash();

    let mut revm_oracle = RevmChainOracle::from_genesis(&genesis, genesis_hash, spec);
    let (revm_gen_root, mut parent_revm_accounts, mut parent_revm_storages) =
        revm_oracle.compute_mpt_world_state();
    assert_eq!(
        revm_gen_root, genesis_hdr.state_root,
        "{suite_label}: revm genesis state_root MUST match ethrex genesis state_root"
    );

    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
    let edb_bc = Blockchain::default_with_store(edb_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );

    let empty_requests_hash = compute_requests_hash_independent(&[]);
    assert_eq!(
        empty_requests_hash,
        H256::from_slice(&hex_to_bytes(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        )),
        "independent FIPS 180-4 SHA-256 empty digest sanity check"
    );
    let expected_blobs_bundle_version = match spec {
        SpecId::PRAGUE => 0u8,
        SpecId::OSAKA => 1u8,
        other => panic!("unexpected spec for blobs_bundle version check: {other:?}"),
    };
    let mut built_blocks = Vec::with_capacity(block_specs.len());
    let mut per_block_revm = Vec::with_capacity(block_specs.len());
    let mut parent_hdr = genesis_hdr;
    let mut total_txs = 0usize;
    let mut reverted_txs = 0usize;
    let mut halted_txs = 0usize;
    let mut non_empty_requests_blocks = 0usize;

    for (idx, (mut args, txs, min_warmed_senders)) in block_specs.into_iter().enumerate() {
        let block_label = format!("{suite_label}_block_{}", idx + 1);
        args.parent = parent_hdr.hash();

        // 1. Build block via `build_payload_with_transactions` on BOTH in-memory MPT and EthrexDB v6,
        //    asserting COMPLETE `PayloadBuildResult` parity (all 7 fields: payload, block_value,
        //    receipts, requests, account_updates, blobs_bundle + fork version, block_access_list)!
        let serial_mpt_tpl = create_payload(&args, &serial_mpt_store, Bytes::new())
            .unwrap_or_else(|e| panic!("{block_label}: serial_mpt create_payload: {e}"));
        let serial_mpt_built = serial_mpt_bc
            .build_payload_with_transactions(serial_mpt_tpl, txs.clone())
            .unwrap_or_else(|e| panic!("{block_label}: serial_mpt build_payload: {e}"));

        let edb_tpl = create_payload(&args, &edb_store, Bytes::new())
            .unwrap_or_else(|e| panic!("{block_label}: edb create_payload: {e}"));
        let edb_built = edb_bc
            .build_payload_with_transactions(edb_tpl, txs.clone())
            .unwrap_or_else(|e| panic!("{block_label}: edb build_payload: {e}"));

        assert_eq!(
            serial_mpt_built.payload.header, edb_built.payload.header,
            "{block_label}: build_payload header diverged between in-memory MPT and EthrexDB v6"
        );
        assert_eq!(
            serial_mpt_built.payload.body, edb_built.payload.body,
            "{block_label}: build_payload body diverged between in-memory MPT and EthrexDB v6"
        );
        assert_eq!(
            serial_mpt_built.payload.body.transactions, txs,
            "{block_label}: build_payload dropped or reordered input transactions"
        );
        assert_eq!(
            serial_mpt_built.block_value, edb_built.block_value,
            "{block_label}: build_payload block_value diverged"
        );
        assert_eq!(
            serial_mpt_built.receipts, edb_built.receipts,
            "{block_label}: build_payload receipts diverged"
        );
        let r_req_bytes: Vec<&[u8]> = serial_mpt_built
            .requests
            .iter()
            .map(|r| r.0.as_ref())
            .collect();
        let e_req_bytes: Vec<&[u8]> = edb_built.requests.iter().map(|r| r.0.as_ref()).collect();
        assert_eq!(
            r_req_bytes, e_req_bytes,
            "{block_label}: build_payload requests diverged"
        );
        assert_eq!(
            merge_and_canonicalize_updates(vec![serial_mpt_built.account_updates.clone()]),
            merge_and_canonicalize_updates(vec![edb_built.account_updates.clone()]),
            "{block_label}: build_payload account_updates diverged"
        );
        assert_eq!(
            serial_mpt_built.blobs_bundle, edb_built.blobs_bundle,
            "{block_label}: build_payload blobs_bundle diverged"
        );
        assert_eq!(
            serial_mpt_built.blobs_bundle.version, expected_blobs_bundle_version,
            "{block_label}: unexpected blobs_bundle fork version"
        );
        assert!(
            serial_mpt_built.blobs_bundle.blobs.is_empty()
                && serial_mpt_built.blobs_bundle.commitments.is_empty()
                && serial_mpt_built.blobs_bundle.proofs.is_empty(),
            "{block_label}: non-blob corpus must produce empty blobs_bundle contents"
        );
        assert_eq!(
            serial_mpt_built.block_access_list, edb_built.block_access_list,
            "{block_label}: build_payload block_access_list diverged"
        );
        assert!(
            serial_mpt_built.block_access_list.is_none(),
            "{block_label}: Prague/Osaka build_payload must have block_access_list == None"
        );
        let block = serial_mpt_built.payload;

        // 2. Execute the exact multi-tx block on the independent `revm 43.0.3` reference oracle!
        let revm_out = revm_oracle
            .execute_block(&block)
            .unwrap_or_else(|e| panic!("{block_label}: revm oracle rejected valid block: {e:?}"));
        assert_eq!(
            serial_mpt_built.receipts, revm_out.receipts,
            "{block_label}: build_payload receipts diverged vs revm"
        );
        let built_non_empty_reqs: Vec<Bytes> = serial_mpt_built
            .requests
            .iter()
            .filter(|r| r.0.len() > 1)
            .map(|r| r.0.clone())
            .collect();
        assert_eq!(
            built_non_empty_reqs, revm_out.raw_requests,
            "{block_label}: build_payload raw EIP-7685 requests diverged vs revm"
        );
        if !revm_out.raw_requests.is_empty() {
            assert_ne!(
                revm_out.requests_hash, empty_requests_hash,
                "{block_label}: non-empty raw requests must not hash to empty_requests_hash"
            );
            non_empty_requests_blocks += 1;
        } else {
            assert_eq!(
                revm_out.requests_hash, empty_requests_hash,
                "{block_label}: empty raw requests must hash to empty_requests_hash"
            );
        }

        // 3. Explicit Block-STM parallel speculative verification against BOTH serial LEVM AND revm!
        assert_block_stm_parity_on_block(
            &block_label,
            &edb_store,
            &parent_hdr,
            &parent_revm_accounts,
            &parent_revm_storages,
            &block,
            &revm_out,
            min_warmed_senders,
        );

        // 4. Import block on BOTH in-memory MPT (serial `add_block`) AND EthrexDB v6 (`add_block_pipeline`)!
        serial_mpt_bc
            .add_block(block.clone())
            .unwrap_or_else(|e| panic!("{block_label}: in-memory MPT serial add_block: {e}"));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, block.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{block_label}: in-memory MPT FCU: {e}"));

        edb_bc
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("{block_label}: EthrexDB pipeline add_block_pipeline: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, block.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("{block_label}: EthrexDB FCU: {e}"));

        // Per-block stateless validation on EthrexDB's own witness before checkpointing!
        let edb_block_witness = edb_bc
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .unwrap_or_else(|e| panic!("{block_label}: edb generate_witness_for_blocks: {e}"));
        validate_blocks_statelessly(
            std::slice::from_ref(&block),
            edb_block_witness,
            Arc::new(NativeCrypto),
        )
        .unwrap_or_else(|e| panic!("{block_label}: edb per-block stateless validation: {e}"));

        edb_store
            .checkpoint_inline_merkle_v2_through(block.hash())
            .unwrap_or_else(|e| panic!("{block_label}: EthrexDB checkpoint: {e}"));

        // 5. Assert BIT-IDENTICAL consensus outputs vs `revm` on EVERY tx AND full block!
        assert_eq!(
            block.header.gas_used, revm_out.total_gas_used,
            "{block_label}: block gas_used diverged vs revm"
        );
        assert_eq!(
            block.header.receipts_root, revm_out.receipts_root,
            "{block_label}: receipts_root diverged vs revm"
        );
        assert_eq!(
            block.header.logs_bloom, revm_out.logs_bloom,
            "{block_label}: logs_bloom diverged vs revm"
        );
        assert_eq!(
            block.header.requests_hash,
            Some(revm_out.requests_hash),
            "{block_label}: requests_hash diverged vs revm"
        );
        assert_eq!(
            block.header.state_root, revm_out.state_root,
            "{block_label}: FULL BLOCK MPT state_root diverged vs revm!"
        );

        let mut prev_cum_gas = 0u64;
        for (tx_idx, expected_tx) in revm_out.tx_outcomes.iter().enumerate() {
            let r_receipt = serial_mpt_store
                .get_receipt(block.header.number, tx_idx as u64)
                .await
                .unwrap_or_else(|e| panic!("{block_label}: serial_mpt get_receipt({tx_idx}): {e}"))
                .unwrap_or_else(|| panic!("{block_label}: serial_mpt missing receipt {tx_idx}"));
            let e_receipt = edb_store
                .get_receipt(block.header.number, tx_idx as u64)
                .await
                .unwrap_or_else(|e| panic!("{block_label}: edb get_receipt({tx_idx}): {e}"))
                .unwrap_or_else(|| panic!("{block_label}: edb missing receipt {tx_idx}"));
            assert_eq!(
                r_receipt, e_receipt,
                "{block_label} tx[{tx_idx}]: in-memory MPT vs EthrexDB receipt diverged"
            );
            assert_eq!(
                r_receipt, revm_out.receipts[tx_idx],
                "{block_label} tx[{tx_idx}]: ethrex receipt diverged from revm!"
            );
            let actual_tx_gas = r_receipt.cumulative_gas_used - prev_cum_gas;
            assert_eq!(
                r_receipt.succeeded, expected_tx.succeeded,
                "{block_label} tx[{tx_idx}]: tx status diverged vs revm"
            );
            assert_eq!(
                actual_tx_gas, expected_tx.gas_used,
                "{block_label} tx[{tx_idx}]: per-tx gas_used diverged vs revm"
            );
            assert_eq!(
                r_receipt.logs, expected_tx.logs,
                "{block_label} tx[{tx_idx}]: per-tx logs diverged vs revm"
            );
            prev_cum_gas = r_receipt.cumulative_gas_used;
            total_txs += 1;
            match expected_tx.kind {
                TxExecKind::Revert => reverted_txs += 1,
                TxExecKind::Halt => halted_txs += 1,
                TxExecKind::Success => {}
            }
        }

        // Full world-state AccountState + storage map equality: `revm` == `in-memory MPT` == `EthrexDB v6`!
        let (serial_mpt_accounts, serial_mpt_storages) =
            collect_memory_world_state(&block_label, &serial_mpt_store, block.header.state_root);
        let edb_accounts = collect_ethrexdb_accounts(&block_label, &edb_store);
        assert_eq!(
            serial_mpt_accounts, revm_out.accounts,
            "{block_label}: full world-state AccountState map diverged between in-memory MPT and revm!"
        );
        assert_eq!(
            edb_accounts, revm_out.accounts,
            "{block_label}: full world-state AccountState map diverged between EthrexDB v6 and revm!"
        );
        assert_eq!(
            serial_mpt_storages, revm_out.storages,
            "{block_label}: full world-state storage slots diverged between in-memory MPT and revm!"
        );
        assert_ethrexdb_flat_storage_matches_revm(
            &block_label,
            &edb_backend,
            &parent_revm_storages,
            &revm_out.storages,
        );
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("{block_label}: verify_inline_merkle_v2: {e}")),
            Some(revm_out.state_root),
            "{block_label}: EthrexDB v6 inline-Merkle root diverged from revm!"
        );

        parent_hdr = block.header.clone();
        parent_revm_accounts = revm_out.accounts.clone();
        parent_revm_storages = revm_out.storages.clone();
        per_block_revm.push(revm_out);
        built_blocks.push(block);
    }

    let final_revm = per_block_revm
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("{suite_label}: empty block sequence"));
    assert!(
        total_txs >= 96,
        "{suite_label}: expected >= 96 multi-tx executions verified against revm (got {total_txs})"
    );
    assert!(
        reverted_txs >= 1,
        "{suite_label}: corpus must include top-level REVERT txs verified against revm"
    );
    assert!(
        non_empty_requests_blocks >= 1,
        "{suite_label}: corpus must produce >= 1 block with a non-empty EIP-7685 requests_hash"
    );
    assert_ethrexdb_lidx_attached(suite_label, edb_dir.path(), &edb_backend);
    assert_ethrexdb_code_slab_attached(suite_label, edb_dir.path(), &edb_store);
    assert_codeslab_hash_addressed_residency(
        suite_label,
        edb_dir.path(),
        edb_bc,
        edb_backend,
        edb_store,
        &serial_mpt_store,
        &final_revm.accounts,
    );

    // 6. Full 8-block chain stateless `ethrex-guest-program` validation + negative 1-bit probe!
    let witness = serial_mpt_bc
        .generate_witness_for_blocks(&built_blocks)
        .await
        .unwrap_or_else(|e| panic!("{suite_label}: serial_mpt generate_witness_for_blocks: {e}"));
    validate_blocks_statelessly(&built_blocks, witness.clone(), Arc::new(NativeCrypto))
        .unwrap_or_else(|e| panic!("{suite_label}: validate_blocks_statelessly failed: {e}"));

    let mut tampered = built_blocks.clone();
    if let Some(last) = tampered.last_mut() {
        let mut bad_root = last.header.state_root.0;
        bad_root[0] ^= 0x01;
        last.header.state_root = H256::from(bad_root);
        last.header.hash = Default::default();
    }
    let err = validate_blocks_statelessly(&tampered, witness, Arc::new(NativeCrypto))
        .expect_err("1-bit tampered state_root MUST fail stateless guest validation");
    assert!(
        matches!(err, ExecutionError::InvalidFinalStateTrie),
        "{suite_label}: expected InvalidFinalStateTrie on tampered witness probe, got {err:?}"
    );

    ChainDiffResult {
        blocks: built_blocks,
        per_block_revm,
        final_revm,
        total_txs,
        reverted_txs,
        halted_txs,
        non_empty_requests_blocks,
    }
}

// ---------------------------------------------------------------------------
// Precompile test vectors (`0x01`–`0x09` + Osaka `0x100` P256VERIFY)
// ---------------------------------------------------------------------------

fn valid_ecrecover_input(signer: &TestAccount, msg_hash: H256) -> Vec<u8> {
    let msg = Message::from_digest(msg_hash.0);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &signer.secret_key)
        .serialize_compact();
    let v = 27u64 + u64::from(i32::from(rec_id) != 0);
    let mut input = Vec::with_capacity(128);
    input.extend_from_slice(msg_hash.as_bytes());
    input.extend_from_slice(&encode_u256(v));
    input.extend_from_slice(&sig[..32]);
    input.extend_from_slice(&sig[32..]);
    input
}

fn modexp_input(base: &[u8], exp: &[u8], modulus: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(96 + base.len() + exp.len() + modulus.len());
    out.extend_from_slice(&encode_u256(base.len() as u64));
    out.extend_from_slice(&encode_u256(exp.len() as u64));
    out.extend_from_slice(&encode_u256(modulus.len() as u64));
    out.extend_from_slice(base);
    out.extend_from_slice(exp);
    out.extend_from_slice(modulus);
    out
}

fn bn254_add_valid_input() -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&encode_u256(1));
    out.extend_from_slice(&encode_u256(2));
    out.extend_from_slice(&encode_u256(1));
    out.extend_from_slice(&encode_u256(2));
    out
}

fn bn254_mul_valid_input() -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&encode_u256(1));
    out.extend_from_slice(&encode_u256(2));
    out.extend_from_slice(&encode_u256(7));
    out
}

fn blake2f_valid_input() -> Vec<u8> {
    let mut out = vec![0u8; 213];
    out[0..4].copy_from_slice(&12u32.to_be_bytes());
    out[4..12].copy_from_slice(&0x6a09e667f3bcc908u64.to_le_bytes());
    out[68..71].copy_from_slice(b"abc");
    out[196..204].copy_from_slice(&3u64.to_le_bytes());
    out[212] = 1;
    out
}

// ---------------------------------------------------------------------------
// TEST 1: Prague 8-Block Multi-Tx (96 txs) 6-Way Differential Equivalence vs `revm`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prague_multitx_full_block_five_way_differential_vs_revm() {
    let senders: Vec<TestAccount> = (1u8..=8u8).map(TestAccount::from_seed_byte).collect();
    let genesis = build_diff_genesis(false, &senders);
    let chain_id = genesis.config.chain_id;
    let mut nonces = [0u64; 8];
    let next_nonce = |nonces: &mut [u64; 8], idx: usize| -> u64 {
        let n = nonces[idx];
        nonces[idx] += 1;
        n
    };

    let mut block_specs = Vec::new();
    let base_ts = 1_770_000_000u64;

    // Block 1 (12 txs): Parallel multi-sender writes + cross-tx dependencies + Legacy & EIP-2930 +
    //                   CREATE + CREATE2 persistent & ephemeral EIP-6780 SELFDESTRUCT +
    //                   pre-existing SELFDESTRUCT + non-zero & zero EIP-4895 withdrawals!
    {
        let mut txs = Vec::new();
        for (s, sender) in senders.iter().enumerate().take(4) {
            let n = next_nonce(&mut nonces, s);
            txs.push(sender.sign_eip1559(
                chain_id,
                n,
                MULTITX_HUB_ADDR,
                U256::zero(),
                encode_hub_call(
                    0,
                    &encode_words(&[U256::from(s as u64 + 1), U256::from(0x1000 + s as u64)]),
                ),
                150_000,
            ));
        }
        let n4 = next_nonce(&mut nonces, 4);
        txs.push(sign_legacy_tx(
            &senders[4],
            chain_id,
            n4,
            TxKind::Call(MULTITX_HUB_ADDR),
            U256::zero(),
            encode_hub_call(0, &encode_words(&[U256::from(1u64), U256::from(0x9999u64)])),
            150_000,
            80_000_000_000,
        ));
        let n5 = next_nonce(&mut nonces, 5);
        txs.push(sign_eip2930_tx(
            &senders[5],
            chain_id,
            n5,
            TxKind::Call(STORAGE_RW_ADDR),
            U256::zero(),
            encode_storage_rw_call(0, 7, 0x2930),
            150_000,
            80_000_000_000,
            vec![(STORAGE_RW_ADDR, vec![H256::from_low_u64_be(7)])],
        ));
        let n6 = next_nonce(&mut nonces, 6);
        txs.push(sign_eip1559_custom(
            &senders[6],
            chain_id,
            n6,
            TxKind::Create,
            U256::from(5_000u64),
            create2_child_initcode().to_vec(),
            200_000,
            100_000_000_000,
            2_000_000_000,
            vec![],
        ));
        let n7 = next_nonce(&mut nonces, 7);
        txs.push(senders[7].sign_eip1559(
            chain_id,
            n7,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(8, &encode_words(&[U256::from(1u64), U256::zero()])),
            200_000,
        ));
        let n7b = next_nonce(&mut nonces, 7);
        txs.push(senders[7].sign_eip1559(
            chain_id,
            n7b,
            MULTITX_HUB_ADDR,
            U256::from(77_777u64),
            encode_hub_call(8, &encode_words(&[U256::from(2u64), U256::one()])),
            200_000,
        ));
        let n0b = next_nonce(&mut nonces, 0);
        txs.push(senders[0].sign_eip1559(
            chain_id,
            n0b,
            PREEXISTING_DESTRUCT_ADDR,
            U256::from(12_345u64),
            vec![],
            100_000,
        ));
        // 2 more valid cross-tx writes to keep Block 1 at 12 txs
        let n1b = next_nonce(&mut nonces, 1);
        txs.push(senders[1].sign_eip1559(
            chain_id,
            n1b,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, 1), // adds 1 to slot 7 (0x2930 -> 0x2931)
            150_000,
        ));
        let n2b = next_nonce(&mut nonces, 2);
        txs.push(senders[2].sign_eip1559(
            chain_id,
            n2b,
            CODE_FACTORY_ADDR,
            U256::zero(),
            vec![],
            200_000,
        ));

        let withdrawals = vec![
            Withdrawal {
                index: 0,
                validator_index: 1,
                address: WITHDRAWAL_TARGET_A,
                amount: 1_000_000,
            },
            Withdrawal {
                index: 1,
                validator_index: 2,
                address: EMPTY_WITHDRAWAL_TARGET,
                amount: 0,
            },
        ];
        block_specs.push((
            build_block_args(H256::zero(), base_ts + 12, withdrawals, 0x11),
            txs,
            4,
        ));
    }

    // Block 2 (12 txs): DELEGATECALL + genuine read-only STATICCALL (succeeding) + forbidden SSTORE
    //                   STATICCALL (reverting inner, succeeding outer!) + gas-limited OOG inner
    //                   frame + reverting subcall + top-level REVERT + intra-tx & inter-tx TLOAD +
    //                   MCOPY/BLOCKHASH/BLOBBASEFEE + NESTED_CALLER!
    {
        let mut txs = Vec::new();
        let n0 = next_nonce(&mut nonces, 0);
        txs.push(senders[0].sign_eip1559(
            chain_id,
            n0,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(1, &encode_storage_rw_call(0, 55, 0xde1e_ca11)),
            200_000,
        ));
        // Genuine read-only STATICCALL to READONLY_TARGET_ADDR (slot 7 -> returns READONLY_SEED_VALUE!)
        // Writes slot 110=1, 111=READONLY_SEED_VALUE, 112=STATICCALL_SENTINEL.
        let n1 = next_nonce(&mut nonces, 1);
        txs.push(senders[1].sign_eip1559(
            chain_id,
            n1,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_staticcall(READONLY_TARGET_ADDR, 110, &encode_u256(7)),
            200_000,
        ));
        // Forbidden SSTORE inside STATICCALL to STORAGE_RW_ADDR -> inner halts (0), outer succeeds
        // and persists sentinel at slot 107!
        let n2 = next_nonce(&mut nonces, 2);
        txs.push(senders[2].sign_eip1559(
            chain_id,
            n2,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_staticcall(STORAGE_RW_ADDR, 105, &encode_storage_rw_call(0, 7, 0xbad)),
            200_000,
        ));
        // Gas-limited CALL (500 gas for SSTORE) -> inner OOG (0), outer succeeds & writes sentinel 109
        let n3 = next_nonce(&mut nonces, 3);
        let mut m3_payload = encode_u256(500).to_vec();
        m3_payload.extend_from_slice(&encode_storage_rw_call(0, 88, 0x1234));
        txs.push(senders[3].sign_eip1559(
            chain_id,
            n3,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(3, &m3_payload),
            200_000,
        ));
        // Reverting subcall to REVERTER_ADDR -> slot 104 == 0, sentinel 108 == STATICCALL_SENTINEL
        let n4 = next_nonce(&mut nonces, 4);
        txs.push(senders[4].sign_eip1559(
            chain_id,
            n4,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(4, &[]),
            200_000,
        ));
        // Top-level REVERT tx directly to REVERTER_ADDR (receipt.succeeded == false!)
        let n5 = next_nonce(&mut nonces, 5);
        txs.push(senders[5].sign_eip1559(
            chain_id,
            n5,
            REVERTER_ADDR,
            U256::zero(),
            vec![],
            150_000,
        ));
        // Intra-tx transient persistence: TSTORE(3, 0x5555) -> nested self-CALL(m6) stores into slot 204!
        let n6 = next_nonce(&mut nonces, 6);
        txs.push(senders[6].sign_eip1559(
            chain_id,
            n6,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(
                5,
                &encode_words(&[
                    U256::from(3u64),
                    U256::from(0x5555u64),
                    U256::one(),
                    U256::from(204u64),
                ]),
            ),
            250_000,
        ));
        // Inter-tx transient clearing: next tx calls m6 TLOAD(3) -> stores 0 into slot 203!
        let n7 = next_nonce(&mut nonces, 7);
        txs.push(senders[7].sign_eip1559(
            chain_id,
            n7,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(6, &encode_words(&[U256::from(3u64), U256::from(203u64)])),
            150_000,
        ));
        let n0b = next_nonce(&mut nonces, 0);
        txs.push(senders[0].sign_eip1559(
            chain_id,
            n0b,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(7, &[]),
            150_000,
        ));
        let n1b = next_nonce(&mut nonces, 1);
        txs.push(senders[1].sign_eip1559(
            chain_id,
            n1b,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(TRANSIENT_BOX_ADDR, &encode_u256(0x710a)),
            150_000,
        ));
        // Two additional txs (warm read/write + CREATE_DESTRUCT)
        let n2b = next_nonce(&mut nonces, 2);
        txs.push(senders[2].sign_eip1559(
            chain_id,
            n2b,
            CREATE_DESTRUCT_ADDR,
            U256::from(2_000u64),
            vec![],
            200_000,
        ));
        let n3b = next_nonce(&mut nonces, 3);
        txs.push(senders[3].sign_eip1559(
            chain_id,
            n3b,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 12, 0xcafe),
            150_000,
        ));

        block_specs.push((
            build_block_args(H256::zero(), base_ts + 24, vec![], 0x22),
            txs,
            4,
        ));
    }

    // Block 3 (12 txs): 9 legacy precompiles (`0x01`–`0x09` incl. RIPEMD-160 `0x03`) +
    //                   non-vacuous invalid `bn254_add` & `blake2f` + EIP-7002 withdrawal request
    //                   + same-block EIP-4895 withdrawal to `WITHDRAWAL_REQUEST_ADDR`!
    {
        let mut txs = Vec::new();
        let precompile_cases: Vec<(u64, Address, Vec<u8>)> = vec![
            (
                10,
                Address::from_low_u64_be(0x01),
                valid_ecrecover_input(&senders[0], H256::repeat_byte(0xab)),
            ),
            (
                20,
                Address::from_low_u64_be(0x02),
                b"ethrex-p0g6-sha256".to_vec(),
            ),
            (
                25,
                Address::from_low_u64_be(0x03),
                b"ethrex-p0g6-ripemd160".to_vec(),
            ),
            (
                30,
                Address::from_low_u64_be(0x04),
                b"identity-precompile-payload".to_vec(),
            ),
            (
                40,
                Address::from_low_u64_be(0x05),
                modexp_input(&[0x03], &[0x05], &[0x11]),
            ),
            (50, Address::from_low_u64_be(0x06), bn254_add_valid_input()),
            (60, Address::from_low_u64_be(0x07), bn254_mul_valid_input()),
            (70, Address::from_low_u64_be(0x08), vec![]),
            (80, Address::from_low_u64_be(0x09), blake2f_valid_input()),
            // Invalid bn254_add (x=1, y=3 not on curve) -> runner reserves 60k gas & records failure!
            (
                90,
                Address::from_low_u64_be(0x06),
                encode_words(&[
                    U256::from(1u64),
                    U256::from(3u64),
                    U256::from(1u64),
                    U256::from(2u64),
                ]),
            ),
            // Invalid blake2f final byte (= 2) -> runner reserves 60k gas & records failure!
            (95, Address::from_low_u64_be(0x09), {
                let mut bad = blake2f_valid_input();
                bad[212] = 2;
                bad
            }),
        ];
        for (i, (slot_base, paddr, input)) in precompile_cases.into_iter().enumerate() {
            let s = i % senders.len();
            let n = next_nonce(&mut nonces, s);
            txs.push(senders[s].sign_eip1559(
                chain_id,
                n,
                PRECOMPILE_RUNNER_ADDR,
                U256::zero(),
                encode_precompile_call(slot_base, paddr, &input),
                350_000,
            ));
        }
        // 12th tx: Real EIP-7002 withdrawal request -> produces NON-EMPTY `requests_hash`!
        let n7 = next_nonce(&mut nonces, 7);
        txs.push(senders[7].sign_eip1559(
            chain_id,
            n7,
            WITHDRAWAL_REQUEST_ADDR,
            U256::from(10_000u64), // covers queue fee (>= 1 wei)
            encode_eip7002_withdrawal_request(0xaa, 32_000_000_000),
            200_000,
        ));
        // Same-block EIP-4895 withdrawal crediting `WITHDRAWAL_REQUEST_ADDR` exercises both
        // post-execution phases (withdrawals before EIP-7685 request extraction) on the same account.
        let b3_withdrawals = vec![Withdrawal {
            index: 30,
            validator_index: 3,
            address: WITHDRAWAL_REQUEST_ADDR,
            amount: 777,
        }];
        block_specs.push((
            build_block_args(H256::zero(), base_ts + 36, b3_withdrawals, 0x33),
            txs,
            4,
        ));
    }

    // Block 4 (12 txs): EIP-3529 SSTORE gas refund deletions + EIP-7702 delegation lifecycle
    //                   (set, cross-tx call, clear) + EIP-7623 high-calldata floor gas!
    {
        let mut txs = Vec::new();
        let authority_idx = 6;
        for (s, sender) in senders.iter().enumerate().take(4) {
            let n = next_nonce(&mut nonces, s);
            txs.push(sender.sign_eip1559(
                chain_id,
                n,
                MULTITX_HUB_ADDR,
                U256::zero(),
                encode_hub_call(0, &encode_words(&[U256::from(s as u64 + 1), U256::zero()])),
                150_000,
            ));
        }
        let auth_nonce = next_nonce(&mut nonces, authority_idx);
        let auth = sign_eip7702_authorization(
            &senders[authority_idx],
            chain_id,
            STORAGE_RW_ADDR,
            auth_nonce,
        );
        let n4 = next_nonce(&mut nonces, 4);
        txs.push(sign_eip7702_tx(
            &senders[4],
            chain_id,
            n4,
            senders[authority_idx].address,
            U256::zero(),
            encode_storage_rw_call(0, 42, 0x7702),
            250_000,
            vec![auth],
        ));
        let n5 = next_nonce(&mut nonces, 5);
        txs.push(senders[5].sign_eip1559(
            chain_id,
            n5,
            senders[authority_idx].address,
            U256::zero(),
            encode_storage_rw_call(0, 43, 0x7702_0002),
            150_000,
        ));
        let n7 = next_nonce(&mut nonces, 7);
        let mut big_calldata = vec![0xaa; 512];
        big_calldata.extend_from_slice(&[0x00; 512]);
        txs.push(senders[7].sign_eip1559(
            chain_id,
            n7,
            WITHDRAWAL_TARGET_B,
            U256::from(1_000u64),
            big_calldata,
            150_000,
        ));
        let clear_auth_nonce = next_nonce(&mut nonces, authority_idx);
        let clear_auth = sign_eip7702_authorization(
            &senders[authority_idx],
            chain_id,
            Address::zero(),
            clear_auth_nonce,
        );
        let n4b = next_nonce(&mut nonces, 4);
        txs.push(sign_eip7702_tx(
            &senders[4],
            chain_id,
            n4b,
            senders[authority_idx].address,
            U256::zero(),
            vec![],
            150_000,
            vec![clear_auth],
        ));
        // 4 more valid multi-sender txs -> 12 txs in Block 4
        for (s, sender) in senders.iter().enumerate().take(4) {
            let n = next_nonce(&mut nonces, s);
            txs.push(sender.sign_eip1559(
                chain_id,
                n,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 20 + s as u64, 0x4000 + s as u64),
                150_000,
            ));
        }
        block_specs.push((
            build_block_args(H256::zero(), base_ts + 48, vec![], 0x44),
            txs,
            4,
        ));
    }

    // Blocks 5..8 (12 txs each = 48 txs; grand total = 96 txs!)
    let mut rng = SplitMix64::new(0x5072_6167_7565_5030);
    for blk_idx in 5u64..=8u64 {
        let mut txs = Vec::new();
        for (s, sender) in senders.iter().enumerate().take(4) {
            let n = next_nonce(&mut nonces, s);
            let slot = (rng.next_u64() % 16) + 1;
            let val = if rng.next_u64().is_multiple_of(4) {
                U256::zero()
            } else {
                U256::from(rng.next_u64() | 1)
            };
            txs.push(sender.sign_eip1559(
                chain_id,
                n,
                MULTITX_HUB_ADDR,
                U256::zero(),
                encode_hub_call(0, &encode_words(&[U256::from(slot), val])),
                150_000,
            ));
        }
        for j in 0..8 {
            let s = (j + blk_idx as usize) % senders.len();
            let n = next_nonce(&mut nonces, s);
            let tx = match rng.next_usize(6) {
                0 => {
                    let slot = (rng.next_u64() % 16) + 1;
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(0, slot, rng.next_u64()),
                        150_000,
                    )
                }
                1 => sign_eip2930_tx(
                    &senders[s],
                    chain_id,
                    n,
                    TxKind::Call(MULTITX_HUB_ADDR),
                    U256::zero(),
                    encode_hub_call(
                        1,
                        &encode_storage_rw_call(0, (rng.next_u64() % 8) + 50, rng.next_u64()),
                    ),
                    200_000,
                    90_000_000_000,
                    vec![(STORAGE_RW_ADDR, vec![H256::from_low_u64_be(50)])],
                ),
                2 => senders[s].sign_eip1559(
                    chain_id,
                    n,
                    CREATE_DESTRUCT_ADDR,
                    U256::from(1_000u64 + j as u64),
                    vec![],
                    200_000,
                ),
                3 => senders[s].sign_eip1559(
                    chain_id,
                    n,
                    CODE_FACTORY_ADDR,
                    U256::zero(),
                    vec![],
                    200_000,
                ),
                4 => senders[s].sign_eip1559(
                    chain_id,
                    n,
                    MULTITX_HUB_ADDR,
                    U256::zero(),
                    encode_hub_call(7, &[]),
                    150_000,
                ),
                _ => sign_legacy_tx(
                    &senders[s],
                    chain_id,
                    n,
                    TxKind::Call(SWEEP_BENEFICIARY),
                    U256::from(500u64 + j as u64),
                    vec![],
                    50_000,
                    75_000_000_000,
                ),
            };
            txs.push(tx);
        }
        let withdrawals = vec![Withdrawal {
            index: blk_idx * 10,
            validator_index: blk_idx,
            address: if blk_idx % 2 == 0 {
                WITHDRAWAL_TARGET_A
            } else {
                WITHDRAWAL_TARGET_B
            },
            amount: 500_000 * blk_idx,
        }];
        block_specs.push((
            build_block_args(
                H256::zero(),
                base_ts + blk_idx * 12,
                withdrawals,
                0x50 + blk_idx as u8,
            ),
            txs,
            4,
        ));
    }

    let res = run_six_way_chain_differential(
        "prague_multitx_vs_revm",
        genesis,
        SpecId::PRAGUE,
        block_specs,
    )
    .await;
    assert_eq!(res.blocks.len(), 8);
    assert_eq!(res.total_txs, 96);
    assert_eq!(res.reverted_txs, 1);
    assert_eq!(res.halted_txs, 0);
    assert_eq!(res.non_empty_requests_blocks, 1);

    // Verify exact EIP-7002 raw withdrawal request record in Prague Block 3 (index 2) and empty
    // requests on all other 7 Prague blocks!
    let mut expected_prague_req = Vec::with_capacity(77);
    expected_prague_req.push(0x01u8); // EIP-7002 request type
    expected_prague_req.extend_from_slice(senders[7].address.as_bytes()); // 20-byte source_address
    expected_prague_req.extend_from_slice(&[0xaa; 48]); // 48-byte validator_pubkey
    expected_prague_req.extend_from_slice(&32_000_000_000u64.to_le_bytes()); // 8-byte SSZ LE amount
    for (i, blk_revm) in res.per_block_revm.iter().enumerate() {
        if i == 2 {
            assert_eq!(
                blk_revm.raw_requests,
                vec![Bytes::from(expected_prague_req.clone())],
                "Prague Block 3 MUST emit exact 77-byte type-0x01 EIP-7002 withdrawal request"
            );
        } else {
            assert!(
                blk_revm.raw_requests.is_empty(),
                "Prague Block {} should have empty EIP-7685 requests",
                i + 1
            );
        }
    }

    // Non-vacuous semantic checks on Block 1 & final Prague world state:
    let b1_out = &res.per_block_revm[0];
    let final_out = &res.final_revm;
    let slot_opt = |addr: Address, slot: u64| -> Option<U256> {
        final_out
            .storages
            .get(&keccak(addr.as_bytes()))
            .and_then(|m| m.get(&keccak(H256::from_low_u64_be(slot).as_bytes())))
            .copied()
    };
    let expected_c2_persist =
        derive_create2_address(MULTITX_HUB_ADDR, 1, &create2_child_initcode());
    let expected_c2_ephem =
        derive_create2_address(MULTITX_HUB_ADDR, 2, &sweep_selfdestruct_bytecode());
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 400),
        Some(U256::from_big_endian(expected_c2_persist.as_bytes())),
        "persistent CREATE2 child address must be recorded in slot 400"
    );
    assert_eq!(
        final_out.accounts[&keccak(expected_c2_persist.as_bytes())].code_hash,
        keccak(deployed_child_runtime_code()),
        "persistent CREATE2 child must exist with expected runtime code_hash"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 401),
        Some(U256::from_big_endian(expected_c2_ephem.as_bytes())),
        "ephemeral CREATE2 address must be recorded in slot 401"
    );
    assert!(
        !final_out
            .accounts
            .contains_key(&keccak(expected_c2_ephem.as_bytes())),
        "ephemeral EIP-6780 CREATE2+SELFDESTRUCT account must be absent in final state"
    );
    // Exact Block-1 swept balance: 77,777 (ephemeral CREATE2+SD) + 1,000 (PREEXISTING genesis) + 12,345 (tx value)
    let expected_b1_sweep = U256::from(77_777u64 + 1_000u64 + 12_345u64);
    assert_eq!(
        b1_out.accounts[&keccak(SWEEP_BENEFICIARY.as_bytes())].balance,
        expected_b1_sweep,
        "Block 1 SWEEP_BENEFICIARY balance must equal exact ephemeral + pre-existing SELFDESTRUCT sweep"
    );
    // Pre-existing EIP-6780 SELFDESTRUCT target MUST have 0 balance AND retain its bytecode!
    let preexist_acct = final_out.accounts[&keccak(PREEXISTING_DESTRUCT_ADDR.as_bytes())];
    assert_eq!(
        preexist_acct.balance,
        U256::zero(),
        "pre-existing EIP-6780 SELFDESTRUCT contract must have 0 remaining balance"
    );
    assert_eq!(
        preexist_acct.code_hash,
        keccak(sweep_selfdestruct_bytecode()),
        "pre-existing EIP-6780 SELFDESTRUCT contract MUST preserve its bytecode"
    );
    assert!(
        !final_out
            .accounts
            .contains_key(&keccak(EMPTY_WITHDRAWAL_TARGET.as_bytes())),
        "zero-amount EIP-4895 withdrawal must not create empty account"
    );
    // Exact cumulative EIP-4895 withdrawals to WITHDRAWAL_TARGET_A:
    // B1 (1_000_000 Gwei) + B6 (3_000_000 Gwei) + B8 (4_000_000 Gwei) = 8_000_000 Gwei = 8e15 wei.
    assert_eq!(
        final_out.accounts[&keccak(WITHDRAWAL_TARGET_A.as_bytes())].balance,
        U256::from(8_000_000_000_000_000u64),
        "WITHDRAWAL_TARGET_A must hold exact cumulative EIP-4895 withdrawal total"
    );
    // Exact WITHDRAWAL_REQUEST_ADDR balance: 10,000 wei tx fee + 777 Gwei same-block withdrawal.
    assert_eq!(
        final_out.accounts[&keccak(WITHDRAWAL_REQUEST_ADDR.as_bytes())].balance,
        U256::from(777_000_010_000u64),
        "WITHDRAWAL_REQUEST_ADDR must reflect both tx fee and same-block EIP-4895 withdrawal"
    );
    // Genuine read-only STATICCALL succeeded, returned READONLY_SEED_VALUE, and persisted sentinel:
    assert_eq!(slot_opt(MULTITX_HUB_ADDR, 110), Some(U256::one()));
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 111),
        Some(U256::from(READONLY_SEED_VALUE))
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 112),
        Some(U256::from(STATICCALL_SENTINEL))
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 105),
        None,
        "STATICCALL SSTORE must revert (0)"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 107),
        Some(U256::from(STATICCALL_SENTINEL)),
        "outer tx after STATICCALL SSTORE revert MUST complete (sentinel at slot 107)"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 103),
        None,
        "gas-limited OOG inner CALL must fail (0)"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 109),
        Some(U256::from(STATICCALL_SENTINEL)),
        "outer tx after gas-limited OOG inner CALL MUST complete (sentinel at slot 109)"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 104),
        None,
        "REVERTER_ADDR inner CALL must revert (0)"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 108),
        Some(U256::from(STATICCALL_SENTINEL)),
        "outer tx after REVERTER_ADDR revert MUST complete (sentinel at slot 108)"
    );
    assert_eq!(
        slot_opt(REVERTER_ADDR, 0),
        None,
        "REVERTER_ADDR poison slot 0 must be rolled back"
    );
    // Intra-tx TLOAD persisted (slot 204 == 0x5555) while inter-tx TLOAD cleared (slot 203 == None/0)!
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 204),
        Some(U256::from(0x5555u64)),
        "intra-tx TLOAD across nested call frame must observe 0x5555"
    );
    assert_eq!(
        slot_opt(MULTITX_HUB_ADDR, 203),
        None,
        "inter-tx TLOAD must observe 0 after tx boundary"
    );
    // All 9 legacy precompiles (0x01..0x09) succeeded with exact return lengths & non-empty/exact digests:
    let empty_digest_u256 = U256::from_big_endian(EMPTY_KECCAK_HASH.as_bytes());
    let mut ecrecover_expected = [0u8; 32];
    ecrecover_expected[12..32].copy_from_slice(senders[0].address.as_bytes());
    let expected_precompile_specs: [(u64, u64, Option<U256>); 9] = [
        (
            10,
            32,
            Some(U256::from_big_endian(keccak(ecrecover_expected).as_bytes())),
        ),
        (
            20,
            32,
            Some(U256::from_big_endian(
                keccak(sha256_independent(b"ethrex-p0g6-sha256")).as_bytes(),
            )),
        ),
        (25, 32, None), // RIPEMD-160 (32-byte padded digest)
        (
            30,
            27,
            Some(U256::from_big_endian(
                keccak(b"identity-precompile-payload").as_bytes(),
            )),
        ),
        (
            40,
            1,
            Some(U256::from_big_endian(keccak([0x05u8]).as_bytes())), // 3^5 mod 17 == 5
        ),
        (50, 64, None), // BN254 G1 add (64-byte point)
        (60, 64, None), // BN254 G1 mul (64-byte point)
        (
            70,
            32,
            Some(U256::from_big_endian(
                keccak(U256::one().to_big_endian()).as_bytes(),
            )), // empty pairing -> 32-byte word 1
        ),
        (80, 64, None), // BLAKE2F (64-byte state)
    ];
    for (ok_slot, expected_len, exact_digest) in expected_precompile_specs {
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, ok_slot),
            Some(U256::one()),
            "valid legacy precompile at slot {ok_slot} must succeed"
        );
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, ok_slot + 1),
            Some(U256::from(expected_len)),
            "valid legacy precompile at slot {ok_slot} must return exact {expected_len} bytes"
        );
        let got_digest = slot_opt(PRECOMPILE_RUNNER_ADDR, ok_slot + 2)
            .unwrap_or_else(|| panic!("missing output digest for precompile slot {ok_slot}"));
        assert_ne!(
            got_digest, empty_digest_u256,
            "valid legacy precompile at slot {ok_slot} must not return empty output"
        );
        if let Some(exp) = exact_digest {
            assert_eq!(
                got_digest, exp,
                "known-answer output digest mismatch for precompile slot {ok_slot}"
            );
        }
    }
    assert_ne!(
        slot_opt(PRECOMPILE_RUNNER_ADDR, 52),
        slot_opt(PRECOMPILE_RUNNER_ADDR, 62),
        "BN254 add (2G) and mul (7G) outputs must be distinct"
    );
    // Non-vacuous invalid bn254_add (90) & blake2f (95): runner completed and stored EMPTY_KECCAK_HASH!
    for fail_slot in [90u64, 95] {
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, fail_slot),
            None,
            "invalid precompile at slot {fail_slot} must return success == 0"
        );
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, fail_slot + 1),
            None,
            "invalid precompile at slot {fail_slot} must have returndatasize == 0"
        );
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, fail_slot + 2),
            Some(empty_digest_u256),
            "outer runner for invalid precompile {fail_slot} MUST complete & persist EMPTY_KECCAK_HASH"
        );
    }
    // EIP-7702 set, executed, then cleared:
    assert_eq!(
        slot_opt(senders[6].address, 42),
        Some(U256::from(0x7702u64))
    );
    assert_eq!(
        slot_opt(senders[6].address, 43),
        Some(U256::from(0x7702_0002u64))
    );
    assert_eq!(
        final_out.accounts[&keccak(senders[6].address.as_bytes())].code_hash,
        *EMPTY_KECCAK_HASH,
        "cleared EIP-7702 delegation must restore EMPTY_KECCAK_HASH"
    );
}

// ---------------------------------------------------------------------------
// TEST 2: Osaka 8-Block Seeded Multi-Tx (96 txs) + CLZ + MULMOD + P256VERIFY vs `revm`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn osaka_multitx_seeded_fuzz_and_clz_five_way_differential_vs_revm() {
    let senders: Vec<TestAccount> = (11u8..=18u8).map(TestAccount::from_seed_byte).collect();
    let genesis = build_diff_genesis(true, &senders);
    let chain_id = genesis.config.chain_id;
    let mut nonces = [0u64; 8];
    let next_nonce = |nonces: &mut [u64; 8], idx: usize| -> u64 {
        let n = nonces[idx];
        nonces[idx] += 1;
        n
    };

    let mut block_specs = Vec::new();
    let base_ts = 1_780_000_000u64;

    // Block 1 (14 txs): Osaka EIP-7939 `CLZ` (`0x1e`) + `MULMOD(2^255, 2^256-1, 2^255-1)` +
    //                   `ADDMOD`/`EXP`/`SDIV`/`SMOD`/`SAR`/`SIGNEXTEND` + top-level REVERT!
    {
        let mut txs = Vec::new();
        let two_pow_255 = U256::one() << 255usize;
        let two_pow_255_minus_1 = two_pow_255 - U256::one();
        let arith_cases: Vec<(u64, u64, U256, U256, U256)> = vec![
            (0, 1, U256::zero(), U256::zero(), U256::zero()),
            (0, 2, U256::one(), U256::zero(), U256::zero()),
            (0, 3, two_pow_255, U256::zero(), U256::zero()),
            (0, 4, U256::MAX, U256::zero(), U256::zero()),
            (0, 5, U256::one() << 128usize, U256::zero(), U256::zero()),
            (0, 6, U256::one() << 63usize, U256::zero(), U256::zero()),
            (1, 7, two_pow_255, U256::MAX, two_pow_255_minus_1),
            (2, 8, U256::MAX, U256::MAX, two_pow_255_minus_1),
            (3, 9, U256::zero(), U256::zero(), U256::zero()),
            (4, 10, two_pow_255, U256::MAX, U256::zero()),
            (
                5,
                11,
                U256::MAX - U256::from(6u64),
                U256::from(3u64),
                U256::zero(),
            ),
            (6, 12, U256::from(4u64), two_pow_255, U256::zero()),
            (7, 13, U256::zero(), U256::from(0x80u64), U256::zero()),
        ];
        for (i, (op, slot, a, b, c)) in arith_cases.into_iter().enumerate() {
            let s = i % senders.len();
            let n = next_nonce(&mut nonces, s);
            txs.push(senders[s].sign_eip1559(
                chain_id,
                n,
                OSAKA_ARITH_ADDR,
                U256::zero(),
                encode_osaka_arith(op, slot, a, b, c),
                150_000,
            ));
        }
        let n0 = next_nonce(&mut nonces, 0);
        txs.push(senders[0].sign_eip1559(
            chain_id,
            n0,
            REVERTER_ADDR,
            U256::zero(),
            vec![],
            120_000,
        ));
        block_specs.push((
            build_block_args(H256::zero(), base_ts + 12, vec![], 0x61),
            txs,
            4,
        ));
    }

    // Block 2 (10 txs): Osaka EIP-7883 `modexp` repriced large operands + EIP-7951 `P256VERIFY`
    //                   (`0x100`, valid Wycheproof `sha256("123400")` + invalid + short) +
    //                   EIP-7702 delegated `CLZ` + non-empty EIP-7002 withdrawal request!
    {
        let mut txs = Vec::new();
        let large_base = vec![0x5au8; 48];
        let large_exp = vec![0x01u8; 36];
        let large_mod = vec![0xffu8; 48];
        let p256_addr = Address::from_low_u64_be(0x100);
        let p256_invalid_input = vec![0u8; 160];
        let p256_short_input = vec![0x11u8; 32];
        // Wycheproof ECDSA secp256r1 SHA-256 #1 (`msg_hash = sha256("123400") || r || s || qx || qy`):
        let p256_valid_vec = hex_to_bytes(
            "bb5a52f42f9c9261ed4361f59422a1e30036e7c32b270c8807a419feca605023\
             2ba3a8be6b94d5ec80a6d9d1190a436effe50d85a1eee859b8cc6af9bd5c2e18\
             4cd60b855d442f5b3c7b11eb6c4e0ae7525fe710fab9aa7c77a67f79e6fadd76\
             2927b10512bae3eddcfe467828128bad2903269919f7086069c8c4df6c732838\
             c7787964eaac00e5921fb1498a60f4606766b3d9685001558d1a974e7341513e",
        );

        let calls: Vec<(Address, Vec<u8>)> = vec![
            (
                PRECOMPILE_RUNNER_ADDR,
                encode_precompile_call(
                    100,
                    Address::from_low_u64_be(0x05),
                    &modexp_input(&large_base, &large_exp, &large_mod),
                ),
            ),
            (
                PRECOMPILE_RUNNER_ADDR,
                encode_precompile_call(
                    110,
                    Address::from_low_u64_be(0x05),
                    &modexp_input(&[0xff; 32], &[0x02], &[0x01; 32]),
                ),
            ),
            (
                PRECOMPILE_RUNNER_ADDR,
                encode_precompile_call(120, p256_addr, &p256_valid_vec),
            ),
            (
                PRECOMPILE_RUNNER_ADDR,
                encode_precompile_call(130, p256_addr, &p256_invalid_input),
            ),
            (
                PRECOMPILE_RUNNER_ADDR,
                encode_precompile_call(140, p256_addr, &p256_short_input),
            ),
            (MULTITX_HUB_ADDR, encode_hub_call(7, &[])),
            (
                MULTITX_HUB_ADDR,
                encode_hub_call(8, &encode_words(&[U256::from(99u64), U256::zero()])),
            ),
            (
                MULTITX_HUB_ADDR,
                encode_hub_call(8, &encode_words(&[U256::from(100u64), U256::one()])),
            ),
        ];
        for (i, (to, data)) in calls.into_iter().enumerate() {
            let s = i % senders.len();
            let n = next_nonce(&mut nonces, s);
            let value = if i == 7 {
                U256::from(33_333u64)
            } else {
                U256::zero()
            };
            txs.push(senders[s].sign_eip1559(chain_id, n, to, value, data, 400_000));
        }
        let auth_n = next_nonce(&mut nonces, 7);
        let auth = sign_eip7702_authorization(&senders[7], chain_id, OSAKA_ARITH_ADDR, auth_n);
        let n0 = next_nonce(&mut nonces, 0);
        txs.push(sign_eip7702_tx(
            &senders[0],
            chain_id,
            n0,
            senders[7].address,
            U256::zero(),
            encode_osaka_arith(
                0,
                77,
                U256::from(0x00ff_0000u64),
                U256::zero(),
                U256::zero(),
            ),
            250_000,
            vec![auth],
        ));
        // 10th tx: Real EIP-7002 withdrawal request in Osaka -> non-empty `requests_hash`!
        let n1 = next_nonce(&mut nonces, 1);
        txs.push(senders[1].sign_eip1559(
            chain_id,
            n1,
            WITHDRAWAL_REQUEST_ADDR,
            U256::from(10_000u64),
            encode_eip7002_withdrawal_request(0xbb, 16_000_000_000),
            200_000,
        ));
        let b2_withdrawals = vec![Withdrawal {
            index: 20,
            validator_index: 2,
            address: WITHDRAWAL_REQUEST_ADDR,
            amount: 555,
        }];
        block_specs.push((
            build_block_args(H256::zero(), base_ts + 24, b2_withdrawals, 0x62),
            txs,
            4,
        ));
    }

    // Blocks 3..8 (12 txs each = 72 txs; grand total = 14 + 10 + 72 = 96 txs!)
    let mut rng = SplitMix64::new(0x4f73_616b_615f_5030);
    for blk_idx in 3u64..=8u64 {
        let mut txs = Vec::new();
        for (s, sender) in senders.iter().enumerate().take(4) {
            let n = next_nonce(&mut nonces, s);
            let a = rng.next_u256();
            let b = rng.next_u256();
            let c = rng.next_u256();
            let op = rng.next_u64() % 8;
            let slot = 200 + blk_idx * 10 + s as u64;
            txs.push(sender.sign_eip1559(
                chain_id,
                n,
                OSAKA_ARITH_ADDR,
                U256::zero(),
                encode_osaka_arith(op, slot, a, b, c),
                200_000,
            ));
        }
        for j in 0..8 {
            let s = (j + blk_idx as usize) % senders.len();
            let n = next_nonce(&mut nonces, s);
            let tx = match rng.next_usize(8) {
                0 => {
                    let slot = (rng.next_u64() % 12) + 1;
                    let val = if rng.next_u64().is_multiple_of(3) {
                        U256::zero()
                    } else {
                        rng.next_u256()
                    };
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        MULTITX_HUB_ADDR,
                        U256::zero(),
                        encode_hub_call(0, &encode_words(&[U256::from(slot), val])),
                        150_000,
                    )
                }
                1 => {
                    let read_mode = rng.next_u64().is_multiple_of(2);
                    let data = if read_mode {
                        encode_hub_staticcall(READONLY_TARGET_ADDR, 120, &encode_u256(7))
                    } else {
                        encode_hub_staticcall(
                            STORAGE_RW_ADDR,
                            124,
                            &encode_storage_rw_call(0, 1, rng.next_u64()),
                        )
                    };
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        MULTITX_HUB_ADDR,
                        U256::zero(),
                        data,
                        200_000,
                    )
                }
                2 => {
                    let mut payload = encode_u256(400 + (rng.next_u64() % 200)).to_vec();
                    payload.extend_from_slice(&encode_storage_rw_call(0, 77, rng.next_u64()));
                    senders[s].sign_eip1559(
                        chain_id,
                        n,
                        MULTITX_HUB_ADDR,
                        U256::zero(),
                        encode_hub_call(3, &payload),
                        200_000,
                    )
                }
                3 => senders[s].sign_eip1559(
                    chain_id,
                    n,
                    MULTITX_HUB_ADDR,
                    U256::zero(),
                    encode_hub_call(4, &[]),
                    200_000,
                ),
                4 => senders[s].sign_eip1559(
                    chain_id,
                    n,
                    MULTITX_HUB_ADDR,
                    U256::zero(),
                    encode_hub_call(
                        5,
                        &encode_words(&[
                            U256::from(rng.next_u64() % 8),
                            rng.next_u256(),
                            U256::from(rng.next_u64() % 2),
                            U256::from(210 + (blk_idx % 4)),
                        ]),
                    ),
                    250_000,
                ),
                5 => sign_eip2930_tx(
                    &senders[s],
                    chain_id,
                    n,
                    TxKind::Call(PRECOMPILE_RUNNER_ADDR),
                    U256::zero(),
                    encode_precompile_call(
                        300 + blk_idx * 4,
                        Address::from_low_u64_be(0x05),
                        &modexp_input(
                            &rng.next_u64().to_be_bytes(),
                            &[1 + (rng.next_u64() % 17) as u8],
                            &[(rng.next_u64() | 1) as u8; 8],
                        ),
                    ),
                    350_000,
                    90_000_000_000,
                    vec![(PRECOMPILE_RUNNER_ADDR, vec![H256::from_low_u64_be(300)])],
                ),
                6 => senders[s].sign_eip1559(
                    chain_id,
                    n,
                    OSAKA_ARITH_ADDR,
                    U256::zero(),
                    encode_osaka_arith(
                        0,
                        400 + blk_idx * 10 + j as u64,
                        rng.next_u256() >> rng.next_usize(255),
                        U256::zero(),
                        U256::zero(),
                    ),
                    150_000,
                ),
                _ => sign_eip1559_custom(
                    &senders[s],
                    chain_id,
                    n,
                    TxKind::Create,
                    U256::from(100u64),
                    create2_child_initcode().to_vec(),
                    200_000,
                    100_000_000_000,
                    2_000_000_000,
                    vec![],
                ),
            };
            txs.push(tx);
        }
        let withdrawals = vec![Withdrawal {
            index: 100 + blk_idx,
            validator_index: 50 + blk_idx,
            address: WITHDRAWAL_TARGET_B,
            amount: 250_000 * blk_idx,
        }];
        block_specs.push((
            build_block_args(
                H256::zero(),
                base_ts + blk_idx * 12,
                withdrawals,
                0x70 + blk_idx as u8,
            ),
            txs,
            4,
        ));
    }

    let res = run_six_way_chain_differential(
        "osaka_multitx_vs_revm",
        genesis,
        SpecId::OSAKA,
        block_specs,
    )
    .await;
    assert_eq!(res.blocks.len(), 8);
    assert_eq!(res.total_txs, 96);
    assert_eq!(res.reverted_txs, 1);
    assert_eq!(res.halted_txs, 0);
    assert_eq!(res.non_empty_requests_blocks, 1);

    // Verify exact EIP-7002 raw withdrawal request record in Osaka Block 2 (index 1) and empty
    // requests on all other 7 Osaka blocks!
    let mut expected_osaka_req = Vec::with_capacity(77);
    expected_osaka_req.push(0x01u8);
    expected_osaka_req.extend_from_slice(senders[1].address.as_bytes());
    expected_osaka_req.extend_from_slice(&[0xbb; 48]);
    expected_osaka_req.extend_from_slice(&16_000_000_000u64.to_le_bytes()); // 8-byte SSZ LE amount
    for (i, blk_revm) in res.per_block_revm.iter().enumerate() {
        if i == 1 {
            assert_eq!(
                blk_revm.raw_requests,
                vec![Bytes::from(expected_osaka_req.clone())],
                "Osaka Block 2 MUST emit exact 77-byte type-0x01 EIP-7002 withdrawal request"
            );
        } else {
            assert!(
                blk_revm.raw_requests.is_empty(),
                "Osaka Block {} should have empty EIP-7685 requests",
                i + 1
            );
        }
    }

    let final_out = &res.final_revm;
    assert_eq!(
        final_out.accounts[&keccak(WITHDRAWAL_REQUEST_ADDR.as_bytes())].balance,
        U256::from(555_000_010_000u64),
        "Osaka WITHDRAWAL_REQUEST_ADDR must reflect both tx fee and same-block EIP-4895 withdrawal"
    );
    let slot_opt = |addr: Address, slot: u64| -> Option<U256> {
        final_out
            .storages
            .get(&keccak(addr.as_bytes()))
            .and_then(|m| m.get(&keccak(H256::from_low_u64_be(slot).as_bytes())))
            .copied()
    };
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 1), Some(U256::from(256u64)));
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 2), Some(U256::from(255u64)));
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 3), None); // CLZ(2^255) == 0
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 4), None); // CLZ(U256::MAX) == 0
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 5), Some(U256::from(127u64)));
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 6), Some(U256::from(192u64)));
    assert_eq!(
        slot_opt(OSAKA_ARITH_ADDR, 7),
        Some(U256::one()),
        "MULMOD(2^255, 2^256-1, 2^255-1) MUST equal 1"
    );
    assert_eq!(slot_opt(OSAKA_ARITH_ADDR, 9), Some(U256::one()));
    assert_eq!(
        slot_opt(OSAKA_ARITH_ADDR, 10),
        Some(U256::one() << 255usize)
    );
    // Osaka EIP-7883 large-operand modexp vectors (slots 100 & 110) must return exact lengths & non-empty digests:
    let empty_digest = U256::from_big_endian(EMPTY_KECCAK_HASH.as_bytes());
    for (slot_base, exp_len) in [(100u64, 48u64), (110u64, 32u64)] {
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, slot_base),
            Some(U256::one())
        );
        assert_eq!(
            slot_opt(PRECOMPILE_RUNNER_ADDR, slot_base + 1),
            Some(U256::from(exp_len)),
            "Osaka modexp at slot {slot_base} must return exact {exp_len}-byte output"
        );
        let digest = slot_opt(PRECOMPILE_RUNNER_ADDR, slot_base + 2)
            .unwrap_or_else(|| panic!("missing Osaka modexp digest at slot {slot_base}"));
        assert_ne!(digest, empty_digest);
    }
    // EIP-7951 P256VERIFY: valid sig returns 32-byte word `1`, invalid & short succeed with 0 bytes!
    let word_one_digest = U256::from_big_endian(keccak(U256::one().to_big_endian()).as_bytes());
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 120), Some(U256::one()));
    assert_eq!(
        slot_opt(PRECOMPILE_RUNNER_ADDR, 121),
        Some(U256::from(32u64))
    );
    assert_eq!(
        slot_opt(PRECOMPILE_RUNNER_ADDR, 122),
        Some(word_one_digest),
        "P256VERIFY valid signature MUST return exact 32-byte word 0x00..01"
    );
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 130), Some(U256::one()));
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 131), None);
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 132), Some(empty_digest));
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 140), Some(U256::one()));
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 141), None);
    assert_eq!(slot_opt(PRECOMPILE_RUNNER_ADDR, 142), Some(empty_digest));
    // Delegated EIP-7702 CLZ(0x00ff_0000) == 232
    assert_eq!(slot_opt(senders[7].address, 77), Some(U256::from(232u64)));
}

fn hex_to_bytes(s: &str) -> Vec<u8> {
    assert!(
        s.len().is_multiple_of(2),
        "hex string must have even length"
    );
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0]);
        let lo = hex_nibble(pair[1]);
        out.push((hi << 4) | lo);
    }
    out
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => panic!("invalid hex char: {b}"),
    }
}

// ---------------------------------------------------------------------------
// TEST 3: Mutated-Invalid Multi-Tx Differential Parity (15 Tx + 6 Block/Sig)
//         with EXACT typed error, tx-index, Block-STM capture reuse, guest
//         validation, and full state-preservation checks!
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum ExpectedTxInvalid {
    NonceTooLow {
        tx_idx: usize,
        expected: u64,
        actual: u64,
    },
    NonceTooHigh {
        tx_idx: usize,
        expected: u64,
        actual: u64,
    },
    InsufficientFunds {
        tx_idx: usize,
    },
    PriorityExceedsMaxFee {
        tx_idx: usize,
    },
    MaxFeeBelowBaseFee {
        tx_idx: usize,
    },
    GasAllowanceExceeded {
        tx_idx: usize,
    },
    IntrinsicGasTooLow {
        tx_idx: usize,
    },
    CalldataFloorTooLow {
        tx_idx: usize,
    },
    InitcodeSizeExceeded {
        tx_idx: usize,
    },
    EmptyAuthorizationList {
        tx_idx: usize,
    },
    TxGasLimitCapExceeded {
        tx_idx: usize,
    },
    InvalidChainId {
        tx_idx: usize,
        have: u64,
        want: u64,
    },
}

impl ExpectedTxInvalid {
    fn tx_idx(self) -> usize {
        match self {
            Self::NonceTooLow { tx_idx, .. }
            | Self::NonceTooHigh { tx_idx, .. }
            | Self::InsufficientFunds { tx_idx }
            | Self::PriorityExceedsMaxFee { tx_idx }
            | Self::MaxFeeBelowBaseFee { tx_idx }
            | Self::GasAllowanceExceeded { tx_idx }
            | Self::IntrinsicGasTooLow { tx_idx }
            | Self::CalldataFloorTooLow { tx_idx }
            | Self::InitcodeSizeExceeded { tx_idx }
            | Self::EmptyAuthorizationList { tx_idx }
            | Self::TxGasLimitCapExceeded { tx_idx }
            | Self::InvalidChainId { tx_idx, .. } => tx_idx,
        }
    }
}

fn assert_revm_tx_error_matches(
    case_name: &str,
    expected: ExpectedTxInvalid,
    bad_block: &Block,
    prefix_out: &RevmBlockOutcome,
    err: &RevmBlockError,
) {
    let tx = &bad_block.body.transactions[expected.tx_idx()];
    let prefix_gas_used = prefix_out.total_gas_used;
    match (expected, err) {
        (
            ExpectedTxInvalid::NonceTooLow {
                tx_idx,
                expected: state,
                actual: tx_nonce,
            },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err:
                    InvalidTransaction::NonceTooLow {
                        tx: got_tx,
                        state: got_state,
                    },
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            assert_eq!(
                (*got_tx, *got_state),
                (tx_nonce, state),
                "{case_name}: revm nonce tuple mismatch"
            );
        }
        (
            ExpectedTxInvalid::NonceTooHigh {
                tx_idx,
                expected: state,
                actual: tx_nonce,
            },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err:
                    InvalidTransaction::NonceTooHigh {
                        tx: got_tx,
                        state: got_state,
                    },
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            assert_eq!(
                (*got_tx, *got_state),
                (tx_nonce, state),
                "{case_name}: revm nonce tuple mismatch"
            );
        }
        (
            ExpectedTxInvalid::InsufficientFunds { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::LackOfFundForMaxFee { fee, balance },
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            let sender = tx
                .sender(&NativeCrypto)
                .unwrap_or_else(|e| panic!("{case_name}: recover sender: {e}"));
            let max_fee = tx
                .max_fee_per_gas()
                .unwrap_or_else(|| panic!("{case_name}: missing max_fee_per_gas"));
            let expected_fee = U256::from(tx.gas_limit()) * max_fee + tx.value();
            let expected_balance = prefix_out
                .accounts
                .get(&keccak(sender.as_bytes()))
                .map(|a| a.balance)
                .unwrap_or_default();
            assert_eq!(
                from_ru256(**fee),
                expected_fee,
                "{case_name}: revm LackOfFundForMaxFee.fee mismatch"
            );
            assert_eq!(
                from_ru256(**balance),
                expected_balance,
                "{case_name}: revm LackOfFundForMaxFee.balance mismatch"
            );
            assert!(
                expected_fee > expected_balance,
                "{case_name}: expected fee ({expected_fee}) > balance ({expected_balance})"
            );
        }
        (
            ExpectedTxInvalid::PriorityExceedsMaxFee { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::PriorityFeeGreaterThanMaxFee,
            },
        ) => assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx"),
        (
            ExpectedTxInvalid::MaxFeeBelowBaseFee { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::GasPriceLessThanBasefee,
            },
        ) => assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx"),
        (
            ExpectedTxInvalid::GasAllowanceExceeded { tx_idx },
            RevmBlockError::BlockGasLimitExceeded {
                tx_idx: got_idx,
                cumulative,
                tx_gas_limit,
                block_gas_limit,
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            assert_eq!(
                (*cumulative, *tx_gas_limit, *block_gas_limit),
                (prefix_gas_used, tx.gas_limit(), bad_block.header.gas_limit),
                "{case_name}: revm BlockGasLimitExceeded tuple mismatch"
            );
        }
        (
            ExpectedTxInvalid::IntrinsicGasTooLow { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err:
                    InvalidTransaction::CallGasCostMoreThanGasLimit {
                        gas_limit,
                        initial_gas,
                    },
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            assert_eq!(
                (*gas_limit, *initial_gas),
                (tx.gas_limit(), 21_000u64),
                "{case_name}: revm CallGasCostMoreThanGasLimit tuple mismatch"
            );
        }
        (
            ExpectedTxInvalid::CalldataFloorTooLow { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err:
                    InvalidTransaction::GasFloorMoreThanGasLimit {
                        gas_limit,
                        gas_floor,
                    },
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            // EIP-7623: 21_000 + 10 * tokens_in_calldata (each non-zero byte = 4 tokens, zero = 1).
            let tokens: u64 = tx
                .data()
                .iter()
                .map(|&b| if b == 0 { 1u64 } else { 4u64 })
                .sum();
            let expected_floor = 21_000u64 + 10u64 * tokens;
            assert_eq!(
                (*gas_limit, *gas_floor),
                (tx.gas_limit(), expected_floor),
                "{case_name}: revm GasFloorMoreThanGasLimit tuple mismatch"
            );
        }
        (
            ExpectedTxInvalid::InitcodeSizeExceeded { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::CreateInitCodeSizeLimit,
            },
        ) => assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx"),
        (
            ExpectedTxInvalid::EmptyAuthorizationList { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::EmptyAuthorizationList,
            },
        ) => assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx"),
        (
            ExpectedTxInvalid::TxGasLimitCapExceeded { tx_idx },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::TxGasLimitGreaterThanCap { gas_limit, cap },
            },
        ) => {
            assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx");
            assert_eq!(
                (*gas_limit, *cap),
                (OSAKA_TX_GAS_LIMIT_CAP + 1, OSAKA_TX_GAS_LIMIT_CAP)
            );
        }
        (
            ExpectedTxInvalid::InvalidChainId { tx_idx, .. },
            RevmBlockError::InvalidTx {
                tx_idx: got_idx,
                err: InvalidTransaction::InvalidChainId,
            },
        ) => assert_eq!(*got_idx, tx_idx, "{case_name}: revm wrong tx_idx"),
        _ => panic!("{case_name}: revm error did not match expected {expected:?}: got {err:?}"),
    }
}

fn assert_tx_msg_matches(
    label: &str,
    expected: ExpectedTxInvalid,
    bad_block: &Block,
    prefix_gas_used: u64,
    msg: &str,
) {
    let tx = &bad_block.body.transactions[expected.tx_idx()];
    match expected {
        ExpectedTxInvalid::NonceTooLow {
            expected, actual, ..
        }
        | ExpectedTxInvalid::NonceTooHigh {
            expected, actual, ..
        } => {
            let exact = format!("Nonce mismatch: expected {expected}, got {actual}");
            assert_eq!(
                msg, exact,
                "{label}: expected exact nonce error '{exact}', got '{msg}'"
            );
        }
        ExpectedTxInvalid::InsufficientFunds { .. } => {
            assert_eq!(
                msg, "Insufficient account funds",
                "{label}: expected exact Insufficient account funds, got '{msg}'"
            );
        }
        ExpectedTxInvalid::PriorityExceedsMaxFee { .. } => {
            let prio = tx
                .max_priority_fee()
                .unwrap_or_else(|| panic!("{label}: missing max_priority_fee"));
            let max_fee = tx
                .max_fee_per_gas()
                .unwrap_or_else(|| panic!("{label}: missing max_fee_per_gas"));
            let exact = format!("Priority fee {prio} is greater than max fee per gas {max_fee}");
            assert_eq!(
                msg, exact,
                "{label}: expected exact PriorityGreaterThanMaxFeePerGas '{exact}', got '{msg}'"
            );
        }
        ExpectedTxInvalid::MaxFeeBelowBaseFee { .. } => {
            assert_eq!(
                msg, "Insufficient max fee per gas",
                "{label}: expected exact Insufficient max fee per gas, got '{msg}'"
            );
        }
        ExpectedTxInvalid::GasAllowanceExceeded { .. } => {
            // Exact cumulative check_gas_limit format with exact prefix_gas_used, tx_limit, and block_limit!
            let exact = format!(
                "Gas allowance exceeded: used {prefix_gas_used} + tx limit {} > block limit {}",
                tx.gas_limit(),
                bad_block.header.gas_limit
            );
            assert_eq!(
                msg, exact,
                "{label}: expected exact cumulative Gas allowance exceeded '{exact}', got '{msg}'"
            );
        }
        ExpectedTxInvalid::IntrinsicGasTooLow { .. } => {
            assert_eq!(
                msg,
                "Transaction gas limit lower than the minimum gas cost to execute the transaction",
                "{label}: expected exact IntrinsicGasTooLow, got '{msg}'"
            );
        }
        ExpectedTxInvalid::CalldataFloorTooLow { .. } => {
            assert_eq!(
                msg, "Transaction gas limit lower than the gas cost floor for calldata tokens",
                "{label}: expected exact IntrinsicGasBelowFloorGasCost, got '{msg}'"
            );
        }
        ExpectedTxInvalid::InitcodeSizeExceeded { .. } => {
            assert_eq!(
                msg, "Initcode size exceeded, max size: 49152, actual size: 49153",
                "{label}: expected exact InitcodeSizeExceeded(49152, 49153), got '{msg}'"
            );
        }
        ExpectedTxInvalid::EmptyAuthorizationList { .. } => {
            assert_eq!(
                msg, "Empty authorization list in type 4 transaction",
                "{label}: expected exact Type4TxAuthorizationListIsEmpty, got '{msg}'"
            );
        }
        ExpectedTxInvalid::TxGasLimitCapExceeded { .. } => {
            let exact = format!(
                "Transaction gas limit exceeds maximum. Transaction hash: {}, transaction gas limit: {}",
                tx.hash(&NativeCrypto),
                tx.gas_limit()
            );
            assert_eq!(
                msg, exact,
                "{label}: expected exact TxMaxGasLimitExceeded '{exact}', got '{msg}'"
            );
        }
        ExpectedTxInvalid::InvalidChainId { .. } => {
            panic!(
                "{label}: InvalidChainId must match structured InvalidTransactionChainId variant, got '{msg}'"
            );
        }
    }
}

fn assert_chain_tx_error_matches(
    label: &str,
    expected: ExpectedTxInvalid,
    bad_block: &Block,
    prefix_gas_used: u64,
    err: &ChainError,
) {
    assert!(
        err.is_invalid_block(),
        "{label}: expected protocol-invalid ChainError, got: {err:?}"
    );
    match expected {
        ExpectedTxInvalid::InvalidChainId { have, want, .. } => {
            assert!(
                matches!(
                    err,
                    ChainError::InvalidBlock(InvalidBlockError::InvalidTransactionChainId {
                        have: h,
                        want: w
                    }) if *h == have && *w == want
                ),
                "{label}: expected InvalidTransactionChainId(have={have}, want={want}), got: {err:?}"
            );
        }
        _ => match err {
            ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg)) => {
                assert_tx_msg_matches(label, expected, bad_block, prefix_gas_used, msg);
            }
            other => {
                panic!(
                    "{label}: expected InvalidBlock(InvalidTransaction(..)) for {expected:?}, got: {other:?}"
                );
            }
        },
    }
}

fn assert_evm_tx_error_matches(
    label: &str,
    expected: ExpectedTxInvalid,
    bad_block: &Block,
    prefix_gas_used: u64,
    err: &EvmError,
) {
    assert!(
        !err.is_local_failure(),
        "{label}: EvmError must not be local failure: {err:?}"
    );
    match err {
        EvmError::Transaction(msg) => {
            assert_tx_msg_matches(label, expected, bad_block, prefix_gas_used, msg);
        }
        other => {
            panic!("{label}: expected EvmError::Transaction for {expected:?}, got: {other:?}")
        }
    }
}

fn assert_guest_tx_error_matches(
    label: &str,
    expected: ExpectedTxInvalid,
    bad_block: &Block,
    prefix_gas_used: u64,
    err: &ExecutionError,
) {
    match expected {
        ExpectedTxInvalid::InvalidChainId { have, want, .. } => {
            assert!(
                matches!(
                    err,
                    ExecutionError::BlockValidation(InvalidBlockError::InvalidTransactionChainId {
                        have: h,
                        want: w
                    }) if *h == have && *w == want
                ),
                "{label}: guest expected InvalidTransactionChainId(have={have}, want={want}), got: {err:?}"
            );
        }
        ExpectedTxInvalid::TxGasLimitCapExceeded { .. } => match err {
            ExecutionError::BlockValidation(InvalidBlockError::InvalidTransaction(msg)) => {
                assert_tx_msg_matches(label, expected, bad_block, prefix_gas_used, msg);
            }
            other => panic!(
                "{label}: guest expected BlockValidation(InvalidTransaction) for {expected:?}, got: {other:?}"
            ),
        },
        _ => match err {
            ExecutionError::Evm(EvmError::Transaction(msg)) => {
                assert_tx_msg_matches(label, expected, bad_block, prefix_gas_used, msg);
            }
            other => {
                panic!("{label}: guest expected Evm(Transaction) for {expected:?}, got: {other:?}")
            }
        },
    }
}

#[derive(Debug, Clone, Copy)]
enum ExpectedHeaderCorruption {
    StateRoot,
    ReceiptsRoot,
    LogsBloom,
    GasUsed,
    RequestsHash,
    InvalidSignature,
}

fn assert_header_corruption_matches(
    label: &str,
    expected: ExpectedHeaderCorruption,
    chain_err: &ChainError,
    guest_err: &ExecutionError,
) {
    assert!(
        chain_err.is_invalid_block(),
        "{label}: expected protocol-invalid ChainError, got: {chain_err:?}"
    );
    match expected {
        ExpectedHeaderCorruption::StateRoot => {
            assert!(
                matches!(
                    chain_err,
                    ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch)
                ),
                "{label}: expected StateRootMismatch, got: {chain_err:?}"
            );
            assert!(
                matches!(guest_err, ExecutionError::InvalidFinalStateTrie),
                "{label}: guest expected InvalidFinalStateTrie, got: {guest_err:?}"
            );
        }
        ExpectedHeaderCorruption::ReceiptsRoot => {
            assert!(
                matches!(
                    chain_err,
                    ChainError::InvalidBlock(InvalidBlockError::ReceiptsRootMismatch)
                ),
                "{label}: expected ReceiptsRootMismatch, got: {chain_err:?}"
            );
            assert!(
                matches!(
                    guest_err,
                    ExecutionError::ReceiptsRootValidation(InvalidBlockError::ReceiptsRootMismatch)
                ),
                "{label}: guest expected ReceiptsRootMismatch, got: {guest_err:?}"
            );
        }
        ExpectedHeaderCorruption::LogsBloom => {
            assert!(
                matches!(
                    chain_err,
                    ChainError::InvalidBlock(InvalidBlockError::LogsBloomMismatch)
                ),
                "{label}: expected LogsBloomMismatch, got: {chain_err:?}"
            );
            assert!(
                matches!(
                    guest_err,
                    ExecutionError::ReceiptsRootValidation(InvalidBlockError::LogsBloomMismatch)
                ),
                "{label}: guest expected LogsBloomMismatch, got: {guest_err:?}"
            );
        }
        ExpectedHeaderCorruption::GasUsed => {
            assert!(
                matches!(
                    chain_err,
                    ChainError::InvalidBlock(InvalidBlockError::GasUsedMismatch(_, _))
                ),
                "{label}: expected GasUsedMismatch, got: {chain_err:?}"
            );
            assert!(
                matches!(
                    guest_err,
                    ExecutionError::GasValidation(InvalidBlockError::GasUsedMismatch(_, _))
                ),
                "{label}: guest expected GasUsedMismatch, got: {guest_err:?}"
            );
        }
        ExpectedHeaderCorruption::RequestsHash => {
            assert!(
                matches!(
                    chain_err,
                    ChainError::InvalidBlock(InvalidBlockError::RequestsHashMismatch)
                ),
                "{label}: expected RequestsHashMismatch, got: {chain_err:?}"
            );
            assert!(
                matches!(
                    guest_err,
                    ExecutionError::RequestsRootValidation(InvalidBlockError::RequestsHashMismatch)
                ),
                "{label}: guest expected RequestsHashMismatch, got: {guest_err:?}"
            );
        }
        ExpectedHeaderCorruption::InvalidSignature => {
            match chain_err {
                ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg)) => {
                    assert!(
                        msg.starts_with("Couldn't recover addresses with error:"),
                        "{label}: expected sender-recovery diagnostic, got '{msg}'"
                    );
                }
                other => panic!(
                    "{label}: expected InvalidTransaction sender-recovery error, got: {other:?}"
                ),
            }
            match guest_err {
                ExecutionError::Evm(EvmError::Transaction(msg)) => {
                    assert!(
                        msg.starts_with("Couldn't recover addresses with error:"),
                        "{label}: guest expected sender-recovery diagnostic, got '{msg}'"
                    );
                }
                other => panic!(
                    "{label}: guest expected Evm(Transaction) sender-recovery error, got: {other:?}"
                ),
            }
        }
    }
}

fn fabricate_block_with_txs(
    parent_header: &BlockHeader,
    template: &BlockHeader,
    txs: Vec<Transaction>,
) -> Block {
    let mut header = template.clone();
    header.parent_hash = parent_header.hash();
    header.number = parent_header.number + 1;
    header.transactions_root = compute_transactions_root(&txs, &NativeCrypto);
    header.hash = Default::default();
    Block {
        header,
        body: BlockBody {
            transactions: txs,
            ommers: Vec::new(),
            withdrawals: Some(Vec::new()),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mutated_invalid_multitx_blocks_differential_parity_vs_revm() {
    let senders: Vec<TestAccount> = (21u8..=26u8).map(TestAccount::from_seed_byte).collect();
    let low_bal_acct = TestAccount::from_seed_byte(27);
    let mut genesis = build_diff_genesis(true, &senders); // Osaka (EIP-7825 tx gas cap = 16,777,216)
    // Parent-compatible 17,000,000 block gas limit: > 16,777,217 (so EIP-7825 is testable without
    // overriding header.gas_limit!) AND tight enough that 1 valid gas-burner tx + 1 max-cap tx
    // genuinely triggers cumulative `GasAllowanceExceeded` without touching header.gas_limit!
    genesis.gas_limit = 17_000_000;
    let chain_id = genesis.config.chain_id;
    genesis.alloc.insert(
        low_bal_acct.address,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(50_000_000_000_000_000u64), // 0.05 ETH
            nonce: 0,
        },
    );

    let serial_mpt_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("inv serial_mpt tempdir: {e}"));
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("inv edb tempdir: {e}"));
    let mut serial_mpt_store = open_memory_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("inv serial_mpt genesis: {e}"));
    let (mut edb_store, edb_backend) = open_hybrid_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("inv edb genesis: {e}"));

    let genesis_hdr = serial_mpt_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("inv genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing inv genesis hdr"));
    let genesis_hash = genesis_hdr.hash();

    let mut revm_parent = RevmChainOracle::from_genesis(&genesis, genesis_hash, SpecId::OSAKA);
    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
    let edb_bc = Blockchain::default_with_store(edb_store.clone());

    // Parent Block 1: advances senders[0] nonce 0 -> 1 so `nonce_too_low` is testable.
    let b1_args = build_block_args(genesis_hash, 1_790_000_012, vec![], 0x91);
    let b1_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            0,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(0, &encode_words(&[U256::one(), U256::from(0x1111u64)])),
            120_000,
        ),
        senders[1].sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0x2222),
            120_000,
        ),
    ];
    let b1_tpl = create_payload(&b1_args, &serial_mpt_store, Bytes::new())
        .unwrap_or_else(|e| panic!("b1 create_payload: {e}"));
    let b1 = serial_mpt_bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("b1 build_payload: {e}"))
        .payload;
    let revm_b1 = revm_parent
        .execute_block(&b1)
        .unwrap_or_else(|e| panic!("revm B1 failed: {e:?}"));
    assert_eq!(revm_b1.state_root, b1.header.state_root);

    serial_mpt_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("serial_mpt B1: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("serial_mpt B1 FCU: {e}"));
    edb_bc
        .add_block_pipeline(b1.clone(), None)
        .unwrap_or_else(|e| panic!("edb B1: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("edb B1 FCU: {e}"));
    edb_store
        .checkpoint_inline_merkle_v2_through(b1.hash())
        .unwrap_or_else(|e| panic!("edb B1 checkpoint: {e}"));

    // Valid sibling Block 2 touching EVERY account & contract needed by Part A & Part B witnesses!
    let b2_args = build_block_args(b1.hash(), 1_790_000_024, vec![], 0x92);
    let valid_b2_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            1,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(0, &encode_words(&[U256::from(2u64), U256::from(0x3333u64)])),
            120_000,
        ),
        senders[2].sign_eip1559(
            chain_id,
            0,
            GAS_BURNER_ADDR,
            U256::zero(),
            encode_u256(16).to_vec(),
            600_000,
        ),
        senders[3].sign_eip1559(
            chain_id,
            0,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            vec![],
            50_000,
        ),
        senders[4].sign_eip1559(
            chain_id,
            0,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(
                0,
                &encode_words(&[U256::from(31u64), U256::from(0x4444u64)]),
            ),
            120_000,
        ),
        senders[5].sign_eip1559(
            chain_id,
            0,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(
                0,
                &encode_words(&[U256::from(32u64), U256::from(0x5555u64)]),
            ),
            120_000,
        ),
        low_bal_acct.sign_eip1559(
            chain_id,
            0,
            SWEEP_BENEFICIARY,
            U256::from(1u64),
            vec![],
            30_000,
        ),
    ];
    let b2_tpl = create_payload(&b2_args, &serial_mpt_store, Bytes::new())
        .unwrap_or_else(|e| panic!("b2 create_payload: {e}"));
    let valid_b2 = serial_mpt_bc
        .build_payload_with_transactions(b2_tpl, valid_b2_txs)
        .unwrap_or_else(|e| panic!("b2 build_payload: {e}"))
        .payload;
    let base_fee = valid_b2
        .header
        .base_fee_per_gas
        .unwrap_or_else(|| panic!("valid_b2 must have base_fee_per_gas"));
    assert!(
        valid_b2.header.gas_limit > OSAKA_TX_GAS_LIMIT_CAP,
        "parent-compatible B2 gas_limit ({}) must exceed OSAKA cap ({OSAKA_TX_GAS_LIMIT_CAP})",
        valid_b2.header.gas_limit
    );

    // Build reusable witness on a clean temporary store covering ALL Part A & Part B accounts!
    let witness_store_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("witness tempdir: {e}"));
    let mut witness_store = open_memory_store(witness_store_dir.path());
    witness_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("witness genesis: {e}"));
    let witness_bc = Blockchain::default_with_store(witness_store.clone());
    witness_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("witness B1: {e}"));
    apply_fork_choice_with_deep_reorg(&witness_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("witness B1 FCU: {e}"));
    witness_bc
        .add_block(valid_b2.clone())
        .unwrap_or_else(|e| panic!("witness B2: {e}"));
    let valid_b2_witness = witness_bc
        .generate_witness_for_blocks(std::slice::from_ref(&valid_b2))
        .await
        .unwrap_or_else(|e| panic!("generate witness for valid B2: {e}"));
    validate_blocks_statelessly(
        std::slice::from_ref(&valid_b2),
        valid_b2_witness.clone(),
        Arc::new(NativeCrypto),
    )
    .unwrap_or_else(|e| panic!("valid B2 stateless control failed: {e}"));

    // Capture FULL pre-rejection state snapshot (durable, live store, AND direct uncached backend
    // flat-storage views!) on BOTH in-memory MPT and EthrexDB v6!
    let b1_hdr = &b1.header;
    let b1_hash = b1.hash();
    let b1_root = b1.header.state_root;
    let valid_b2_root = valid_b2.header.state_root;
    assert_ne!(
        valid_b2_root, b1_root,
        "valid_b2 must mutate state_root so rejected-root absence probes are non-vacuous"
    );
    let pre_rocks_world =
        collect_memory_world_state("pre_rejection_rocks", &serial_mpt_store, b1_root);
    let pre_edb_accounts = collect_ethrexdb_accounts("pre_rejection_edb", &edb_store);
    let pre_edb_head_block = edb_store.inline_merkle_v2_head_block();
    let pre_edb_gen = edb_store.inline_merkle_v2_generation();

    // Complete live-view probe set covering EVERY account/slot touched by B1, valid_b2, rejected
    // prefix txs (`MULTITX_HUB_ADDR` slots 1, 2, 31, 32; `GAS_BURNER_ADDR` slots 0..=16;
    // `FEE_RECIPIENT`; system contracts EIP-4788/2935/7002/7251)!
    let live_probe_accounts: Vec<Address> = vec![
        senders[0].address,
        senders[1].address,
        senders[2].address,
        senders[3].address,
        senders[4].address,
        senders[5].address,
        low_bal_acct.address,
        MULTITX_HUB_ADDR,
        STORAGE_RW_ADDR,
        GAS_BURNER_ADDR,
        SWEEP_BENEFICIARY,
        FEE_RECIPIENT,
        BEACON_ROOTS_ADDR,
        HISTORY_STORAGE_ADDR,
        WITHDRAWAL_REQUEST_ADDR,
        CONSOLIDATION_REQUEST_ADDR,
    ];
    let b1_beacon_ts_slot = b1_hdr.timestamp % 8191;
    let b2_beacon_ts_slot = valid_b2.header.timestamp % 8191;
    let mut live_probe_slots: Vec<(Address, H256)> = vec![
        (MULTITX_HUB_ADDR, H256::from_low_u64_be(1)), // existing in B1 (0x1111)
        (MULTITX_HUB_ADDR, H256::from_low_u64_be(2)), // written by valid_b2 (must stay None!)
        (MULTITX_HUB_ADDR, H256::from_low_u64_be(31)), // written by rejected prefix tx[0] (must stay None!)
        (MULTITX_HUB_ADDR, H256::from_low_u64_be(32)), // written by rejected prefix tx[1] (must stay None!)
        (STORAGE_RW_ADDR, H256::from_low_u64_be(1)),   // existing in B1 (0x2222)
        (STORAGE_RW_ADDR, H256::from_low_u64_be(2)),   // absent slot
        (STORAGE_RW_ADDR, H256::from_low_u64_be(99)),  // absent slot
        (HISTORY_STORAGE_ADDR, H256::from_low_u64_be(0)), // existing in B1 (genesis hash)
        (HISTORY_STORAGE_ADDR, H256::from_low_u64_be(1)), // written by B2 EIP-2935
        (BEACON_ROOTS_ADDR, H256::from_low_u64_be(b1_beacon_ts_slot)),
        (
            BEACON_ROOTS_ADDR,
            H256::from_low_u64_be(b1_beacon_ts_slot + 8191),
        ),
        (BEACON_ROOTS_ADDR, H256::from_low_u64_be(b2_beacon_ts_slot)),
        (
            BEACON_ROOTS_ADDR,
            H256::from_low_u64_be(b2_beacon_ts_slot + 8191),
        ),
    ];
    for s in 0u64..=3u64 {
        live_probe_slots.push((WITHDRAWAL_REQUEST_ADDR, H256::from_low_u64_be(s)));
        live_probe_slots.push((CONSOLIDATION_REQUEST_ADDR, H256::from_low_u64_be(s)));
    }
    for s in 0u64..=16u64 {
        live_probe_slots.push((GAS_BURNER_ADDR, H256::from_low_u64_be(s)));
    }
    let snapshot_edb_live_view = |label: &str| {
        let snap = edb_backend
            .begin_snapshot_read()
            .unwrap_or_else(|e| panic!("{label}: edb begin_snapshot_read: {e}"));
        let accts: Vec<(Address, Option<AccountInfo>)> = live_probe_accounts
            .iter()
            .map(|&a| {
                (
                    a,
                    edb_store.get_account_info_sync(1, a).unwrap_or_else(|e| {
                        panic!("{label}: edb live get_account_info_sync({a:?}): {e}")
                    }),
                )
            })
            .collect();
        let slots: Vec<(Address, H256, Option<U256>, Option<U256>)> = live_probe_slots
            .iter()
            .map(|&(a, k)| {
                let by_store = edb_store
                    .get_storage_at(1, a, k)
                    .unwrap_or_else(|e| panic!("{label}: edb live get_storage_at: {e}"));
                let ah = keccak(a.as_bytes());
                let sh = keccak(k.as_bytes());
                let by_flat = snap
                    .get_flat_storage_typed(&ah.0, &sh.0)
                    .unwrap_or_else(|| panic!("{label}: edb flat storage unsupported"))
                    .unwrap_or_else(|e| panic!("{label}: edb flat storage read: {e}"));
                (a, k, by_store, by_flat)
            })
            .collect();
        (accts, slots)
    };
    let pre_edb_live_view = snapshot_edb_live_view("pre_rejection_edb_live");
    assert_eq!(
        edb_store
            .get_storage_at(1, MULTITX_HUB_ADDR, H256::from_low_u64_be(1))
            .unwrap_or_else(|e| panic!("pre live slot check: {e}")),
        Some(U256::from(0x1111u64))
    );
    assert_eq!(
        edb_store
            .get_storage_at(1, MULTITX_HUB_ADDR, H256::from_low_u64_be(31))
            .unwrap_or_else(|e| panic!("pre live prefix slot check: {e}")),
        None
    );

    let assert_full_state_preserved = |case_name: &str, bad_block: &Block| {
        let bad_hash = bad_block.hash();
        let bad_root = bad_block.header.state_root;
        assert_eq!(
            serial_mpt_store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt latest: {e}")),
            1,
            "{case_name}: chain history canonical height mutated"
        );
        assert_eq!(
            serial_mpt_store
                .get_canonical_block_hash_sync(1)
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt canon[1]: {e}")),
            Some(b1_hash)
        );
        assert_eq!(
            serial_mpt_store
                .get_canonical_block_hash_sync(2)
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt canon[2]: {e}")),
            None
        );
        assert_eq!(
            serial_mpt_store
                .get_block_number_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt bad block_number: {e}")),
            None,
            "{case_name}: rejected block hash indexed in in-memory MPT"
        );
        assert!(
            !serial_mpt_store
                .has_block_body_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt has_block_body: {e}")),
            "{case_name}: rejected block body cached/present in in-memory MPT"
        );
        assert_eq!(
            serial_mpt_store
                .get_block_body_by_hash_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt bad body: {e}")),
            None,
            "{case_name}: rejected block body persisted in in-memory MPT"
        );
        assert_eq!(
            serial_mpt_store
                .get_block_header_by_hash(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: serial_mpt bad header: {e}")),
            None,
            "{case_name}: rejected block header persisted in in-memory MPT"
        );
        assert!(
            !serial_mpt_store
                .has_state_root(valid_b2_root)
                .unwrap_or_else(|e| panic!(
                    "{case_name}: serial_mpt has_state_root(valid_b2_root): {e}"
                )),
            "{case_name}: in-memory MPT must NOT expose uncommitted/rejected valid_b2 state root"
        );
        assert!(
            matches!(
                serial_mpt_store.open_locked_state_trie(valid_b2_root),
                Err(ethrex_storage::error::StoreError::StateUnavailable(_))
            ),
            "{case_name}: in-memory MPT locked state trie must reject uncommitted valid_b2_root with StateUnavailable"
        );
        if bad_root != b1_root {
            assert!(
                !serial_mpt_store
                    .has_state_root(bad_root)
                    .unwrap_or_else(|e| panic!(
                        "{case_name}: serial_mpt has_state_root(bad_root): {e}"
                    )),
                "{case_name}: in-memory MPT must NOT expose rejected advertised state root"
            );
            assert!(
                matches!(
                    serial_mpt_store.open_locked_state_trie(bad_root),
                    Err(ethrex_storage::error::StoreError::StateUnavailable(_))
                ),
                "{case_name}: in-memory MPT locked state trie must reject advertised bad_root with StateUnavailable"
            );
        }
        assert_eq!(
            collect_memory_world_state(case_name, &serial_mpt_store, b1_root),
            pre_rocks_world,
            "{case_name}: in-memory MPT world state mutated on rejected block"
        );

        assert_eq!(
            edb_store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("{case_name}: edb latest: {e}")),
            1,
            "{case_name}: EthrexDB canonical height mutated"
        );
        assert_eq!(
            edb_store
                .get_canonical_block_hash_sync(1)
                .unwrap_or_else(|e| panic!("{case_name}: edb canon[1]: {e}")),
            Some(b1_hash)
        );
        assert_eq!(
            edb_store
                .get_canonical_block_hash_sync(2)
                .unwrap_or_else(|e| panic!("{case_name}: edb canon[2]: {e}")),
            None
        );
        assert_eq!(
            edb_store
                .get_block_number_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: edb bad block_number: {e}")),
            None,
            "{case_name}: rejected block hash indexed in EthrexDB"
        );
        assert!(
            !edb_store
                .has_block_body_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: edb has_block_body: {e}")),
            "{case_name}: rejected block body cached/present in EthrexDB"
        );
        assert_eq!(
            edb_store
                .get_block_body_by_hash_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: edb bad body: {e}")),
            None,
            "{case_name}: rejected block body persisted in EthrexDB"
        );
        assert_eq!(
            edb_store
                .get_block_header_by_hash(bad_hash)
                .unwrap_or_else(|e| panic!("{case_name}: edb bad header: {e}")),
            None,
            "{case_name}: rejected block header persisted in EthrexDB"
        );
        // Check BOTH the advertised header root AND the computed valid_b2 execution root!
        assert!(
            !edb_store.inline_merkle_v2_has_block(2, bad_hash, bad_root),
            "{case_name}: rejected block exposed via inline_merkle_v2_has_block(advertised_root)"
        );
        assert!(
            !edb_store.inline_merkle_v2_has_block(2, bad_hash, valid_b2_root),
            "{case_name}: rejected block exposed via inline_merkle_v2_has_block(valid_b2_root)"
        );
        assert!(
            !edb_store.inline_merkle_v2_can_extend_block(2, bad_hash, valid_b2_root),
            "{case_name}: rejected block extendable via inline_merkle_v2_can_extend_block"
        );
        assert_eq!(
            edb_store.inline_merkle_v2_head_block(),
            pre_edb_head_block,
            "{case_name}: EthrexDB speculative head mutated"
        );
        assert_eq!(
            edb_store.inline_merkle_v2_generation(),
            pre_edb_gen,
            "{case_name}: EthrexDB generation counter mutated"
        );
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("{case_name}: edb verify_inline_merkle_v2: {e}")),
            Some(b1_root)
        );
        assert_eq!(
            collect_ethrexdb_accounts(case_name, &edb_store),
            pre_edb_accounts,
            "{case_name}: EthrexDB durable accounts mutated on rejected block"
        );
        assert_eq!(
            snapshot_edb_live_view(case_name),
            pre_edb_live_view,
            "{case_name}: EthrexDB LIVE + flat-storage account/slot view mutated on rejected block"
        );
    };

    // Helper prepending 2 valid independent-sender prefix txs (`senders[4]`, `senders[5]`) so
    // EVERY Part A block is genuinely multi-tx and exercises REAL Block-STM speculative capture
    // & reuse BEFORE hitting the exact invalid tx at index 2 (or 3)!
    let with_valid_prefix = |tail: Vec<Transaction>| -> Vec<Transaction> {
        let mut txs = Vec::with_capacity(2 + tail.len());
        txs.push(senders[4].sign_eip1559(
            chain_id,
            0,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(
                0,
                &encode_words(&[U256::from(31u64), U256::from(0x4444u64)]),
            ),
            120_000,
        ));
        txs.push(senders[5].sign_eip1559(
            chain_id,
            0,
            MULTITX_HUB_ADDR,
            U256::zero(),
            encode_hub_call(
                0,
                &encode_words(&[U256::from(32u64), U256::from(0x5555u64)]),
            ),
            120_000,
        ));
        txs.extend(tail);
        txs
    };

    // -----------------------------------------------------------------------
    // Part A: 15 Multi-Tx Consensus Violations (`revm`-backed oracle == `in-memory MPT` == `EthrexDB` ==
    //         `Block-STM (with Pigeonhole prefix capture reuse!)` == `guest-program stateless`!)
    // -----------------------------------------------------------------------
    let tx_invalid_cases: Vec<(&str, ExpectedTxInvalid, Block)> = vec![
        // 1. Nonce too low (senders[0] is at nonce 1 after B1, sends nonce 0 at tx_idx=2)
        (
            "nonce_too_low",
            ExpectedTxInvalid::NonceTooLow {
                tx_idx: 2,
                expected: 1,
                actual: 0,
            },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![senders[0].sign_eip1559(
                    chain_id,
                    0,
                    SWEEP_BENEFICIARY,
                    U256::from(1u64),
                    vec![],
                    50_000,
                )]),
            ),
        ),
        // 2. Nonce too high (senders[0] at nonce 1, sends nonce 2 at tx_idx=2)
        (
            "nonce_too_high",
            ExpectedTxInvalid::NonceTooHigh {
                tx_idx: 2,
                expected: 1,
                actual: 2,
            },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![senders[0].sign_eip1559(
                    chain_id,
                    2,
                    SWEEP_BENEFICIARY,
                    U256::from(1u64),
                    vec![],
                    50_000,
                )]),
            ),
        ),
        // 3. Mid-block nonce gap (tx[2] valid nonce 1 -> tx[3] invalid nonce 3!)
        (
            "mid_block_nonce_gap",
            ExpectedTxInvalid::NonceTooHigh {
                tx_idx: 3,
                expected: 2,
                actual: 3,
            },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![
                    senders[0].sign_eip1559(
                        chain_id,
                        1,
                        SWEEP_BENEFICIARY,
                        U256::from(1u64),
                        vec![],
                        50_000,
                    ),
                    senders[0].sign_eip1559(
                        chain_id,
                        3,
                        SWEEP_BENEFICIARY,
                        U256::from(1u64),
                        vec![],
                        50_000,
                    ),
                ]),
            ),
        ),
        // 4. Direct insufficient balance (transfer value exceeds balance)
        (
            "insufficient_balance_direct",
            ExpectedTxInvalid::InsufficientFunds { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![sign_eip1559_custom(
                    &low_bal_acct,
                    chain_id,
                    0,
                    TxKind::Call(SWEEP_BENEFICIARY),
                    U256::from(100_000_000_000_000_000u64), // 0.10 ETH > 0.05 ETH
                    vec![],
                    30_000,
                    100_000_000_000,
                    2_000_000_000,
                    vec![],
                )]),
            ),
        ),
        // 4b. Isolated EIP-1559 `gas_limit * max_fee_per_gas` reservation failure:
        //     `value == 0` and effective gas cost (~21k * (base_fee + 1 gwei) << 0.05 ETH) ARE
        //     easily affordable, ONLY `100_000 * 600 gwei = 0.06 ETH > 0.05 ETH` fails!
        (
            "insufficient_balance_max_fee_reservation",
            ExpectedTxInvalid::InsufficientFunds { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![sign_eip1559_custom(
                    &low_bal_acct,
                    chain_id,
                    0,
                    TxKind::Call(SWEEP_BENEFICIARY),
                    U256::zero(),
                    vec![],
                    100_000,
                    600_000_000_000, // 600 gwei * 100k = 0.06 ETH > 0.05 ETH
                    1_000_000_000,   // effective fee ~ 2 gwei * 21k = 4.2e13 wei << 0.05 ETH
                    vec![],
                )]),
            ),
        ),
        // 5. Mid-block balance exhaustion (tx[2] spends 0.04 ETH, tx[3] tries 0.02 ETH!)
        (
            "mid_block_balance_exhaustion",
            ExpectedTxInvalid::InsufficientFunds { tx_idx: 3 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![
                    sign_eip1559_custom(
                        &low_bal_acct,
                        chain_id,
                        0,
                        TxKind::Call(SWEEP_BENEFICIARY),
                        U256::from(40_000_000_000_000_000u64),
                        vec![],
                        25_000,
                        100_000_000_000,
                        2_000_000_000,
                        vec![],
                    ),
                    sign_eip1559_custom(
                        &low_bal_acct,
                        chain_id,
                        1,
                        TxKind::Call(SWEEP_BENEFICIARY),
                        U256::from(20_000_000_000_000_000u64),
                        vec![],
                        25_000,
                        100_000_000_000,
                        2_000_000_000,
                        vec![],
                    ),
                ]),
            ),
        ),
        // 6. `max_priority_fee_per_gas > max_fee_per_gas`
        (
            "priority_fee_exceeds_max_fee",
            ExpectedTxInvalid::PriorityExceedsMaxFee { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![sign_eip1559_custom(
                    &senders[2],
                    chain_id,
                    0,
                    TxKind::Call(SWEEP_BENEFICIARY),
                    U256::zero(),
                    vec![],
                    30_000,
                    50_000_000_000,
                    60_000_000_000,
                    vec![],
                )]),
            ),
        ),
        // 7. `max_fee_per_gas < base_fee_per_gas`
        (
            "max_fee_below_base_fee",
            ExpectedTxInvalid::MaxFeeBelowBaseFee { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![sign_eip1559_custom(
                    &senders[2],
                    chain_id,
                    0,
                    TxKind::Call(SWEEP_BENEFICIARY),
                    U256::zero(),
                    vec![],
                    30_000,
                    base_fee.saturating_sub(1),
                    0,
                    vec![],
                )]),
            ),
        ),
        // 8. Cumulative multi-tx block `gas_limit` exceeded (parent-compatible ~17.01M header!):
        //    prefix txs (~95k) + tx[2] gas burner (16 cold SSTOREs ~360k) = ~455k cumulative;
        //    tx[3] has exact legal Osaka cap gas_limit = 16,777,216 -> ~17.23M > ~17.01M!
        (
            "cumulative_block_gas_limit_exceeded",
            ExpectedTxInvalid::GasAllowanceExceeded { tx_idx: 3 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![
                    senders[2].sign_eip1559(
                        chain_id,
                        0,
                        GAS_BURNER_ADDR,
                        U256::zero(),
                        encode_u256(16).to_vec(),
                        600_000,
                    ),
                    senders[3].sign_eip1559(
                        chain_id,
                        0,
                        SWEEP_BENEFICIARY,
                        U256::from(1u64),
                        vec![],
                        OSAKA_TX_GAS_LIMIT_CAP,
                    ),
                ]),
            ),
        ),
        // 9. Intrinsic gas below 21,000
        (
            "intrinsic_gas_below_21000",
            ExpectedTxInvalid::IntrinsicGasTooLow { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![senders[2].sign_eip1559(
                    chain_id,
                    0,
                    SWEEP_BENEFICIARY,
                    U256::zero(),
                    vec![],
                    20_999,
                )]),
            ),
        ),
        // 10. EIP-7623 calldata floor gas violated (floor=25,000 > gas_limit=23,000 > std=22,600)
        (
            "eip7623_calldata_floor_gas_too_low",
            ExpectedTxInvalid::CalldataFloorTooLow { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![senders[2].sign_eip1559(
                    chain_id,
                    0,
                    SWEEP_BENEFICIARY,
                    U256::zero(),
                    vec![0xff; 100],
                    23_000,
                )]),
            ),
        ),
        // 11. EIP-3860 initcode size exceeded (49,153 > 49,152)
        (
            "eip3860_initcode_size_exceeded",
            ExpectedTxInvalid::InitcodeSizeExceeded { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![sign_eip1559_custom(
                    &senders[2],
                    chain_id,
                    0,
                    TxKind::Create,
                    U256::zero(),
                    vec![0x00; EIP3860_MAX_INITCODE_SIZE + 1],
                    1_000_000,
                    100_000_000_000,
                    2_000_000_000,
                    vec![],
                )]),
            ),
        ),
        // 12. EIP-7702 empty authorization list
        (
            "eip7702_empty_authorization_list",
            ExpectedTxInvalid::EmptyAuthorizationList { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![sign_eip7702_empty_auth_tx(
                    &senders[2],
                    chain_id,
                    0,
                    SWEEP_BENEFICIARY,
                )]),
            ),
        ),
        // 13. Osaka EIP-7825 per-tx gas limit cap exceeded (16,777,217 > 16,777,216; valid header!)
        (
            "osaka_eip7825_tx_gas_limit_cap_exceeded",
            ExpectedTxInvalid::TxGasLimitCapExceeded { tx_idx: 2 },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![senders[2].sign_eip1559(
                    chain_id,
                    0,
                    SWEEP_BENEFICIARY,
                    U256::zero(),
                    vec![],
                    OSAKA_TX_GAS_LIMIT_CAP + 1,
                )]),
            ),
        ),
        // 14. Invalid chain ID (`chain_id + 1`)
        (
            "invalid_chain_id",
            ExpectedTxInvalid::InvalidChainId {
                tx_idx: 2,
                have: chain_id + 1,
                want: chain_id,
            },
            fabricate_block_with_txs(
                b1_hdr,
                &valid_b2.header,
                with_valid_prefix(vec![senders[2].sign_eip1559(
                    chain_id + 1,
                    0,
                    SWEEP_BENEFICIARY,
                    U256::zero(),
                    vec![],
                    50_000,
                )]),
            ),
        ),
    ];

    assert_eq!(
        tx_invalid_cases.len(),
        15,
        "Part A MUST exercise all 15 transaction-level consensus violations"
    );
    let unique_tx_names: BTreeSet<&str> = tx_invalid_cases.iter().map(|(n, _, _)| *n).collect();
    assert_eq!(
        unique_tx_names.len(),
        tx_invalid_cases.len(),
        "Part A invalid case names must be unique"
    );

    for (case_name, expected_kind, bad_block) in &tx_invalid_cases {
        let tx_idx = expected_kind.tx_idx();

        // 0) Exact prefix validity proof: independently execute `txs[..tx_idx]` on `revm` AND on
        //    `LEVM` backed by BOTH `in-memory MPT` and `EthrexDB`, confirming exact `prefix_gas_used`
        //    so adding `txs[tx_idx]` strictly causes rejection!
        let prefix_block = fabricate_block_with_txs(
            b1_hdr,
            &valid_b2.header,
            bad_block.body.transactions[..tx_idx].to_vec(),
        );
        let mut revm_prefix_probe = revm_parent.clone();
        let revm_prefix_out = revm_prefix_probe
            .execute_block(&prefix_block)
            .unwrap_or_else(|e| {
                panic!("{case_name}: revm prefix txs[..{tx_idx}] must be valid: {e:?}")
            });
        let prefix_gas_used = revm_prefix_out.total_gas_used;

        let serial_mpt_prefix_db = StoreVmDatabase::new(serial_mpt_store.clone(), b1_hdr.clone())
            .unwrap_or_else(|e| panic!("{case_name}: serial_mpt prefix StoreVmDatabase: {e}"));
        let mut serial_mpt_prefix_evm =
            Evm::new_for_l1(serial_mpt_prefix_db, Arc::new(NativeCrypto));
        let (serial_mpt_prefix_res, _) = serial_mpt_prefix_evm
            .execute_block(&prefix_block)
            .unwrap_or_else(|e| {
                panic!("{case_name}: in-memory MPT LEVM prefix txs[..{tx_idx}] must be valid: {e}")
            });
        assert_eq!(
            serial_mpt_prefix_res.block_gas_used, prefix_gas_used,
            "{case_name}: in-memory MPT prefix gas diverged from revm"
        );

        let edb_prefix_db = StoreVmDatabase::new(edb_store.clone(), b1_hdr.clone())
            .unwrap_or_else(|e| panic!("{case_name}: edb prefix StoreVmDatabase: {e}"));
        let mut edb_prefix_evm = Evm::new_for_l1(edb_prefix_db, Arc::new(NativeCrypto));
        let (edb_prefix_res, _) = edb_prefix_evm
            .execute_block(&prefix_block)
            .unwrap_or_else(|e| {
                panic!("{case_name}: EthrexDB LEVM prefix txs[..{tx_idx}] must be valid: {e}")
            });
        assert_eq!(
            edb_prefix_res.block_gas_used, prefix_gas_used,
            "{case_name}: EthrexDB prefix gas diverged from revm"
        );

        // 1) Independent `revm 43.0.3` oracle (14 `InvalidTransaction` + 1 harness cumulative gas)
        //    MUST reject with exact typed error & `tx_idx`!
        let mut revm_probe = revm_parent.clone();
        let revm_err = revm_probe.execute_block(bad_block).expect_err(&format!(
            "{case_name}: revm oracle MUST reject invalid multi-tx block"
        ));
        assert_revm_tx_error_matches(
            case_name,
            *expected_kind,
            bad_block,
            &revm_prefix_out,
            &revm_err,
        );

        // 2) in-memory MPT serial `add_block` MUST reject with exact complete diagnostic!
        let r_err = serial_mpt_bc
            .add_block(bad_block.clone())
            .expect_err(&format!("{case_name}: in-memory MPT add_block MUST reject"));
        assert_chain_tx_error_matches(
            &format!("{case_name}_rocks"),
            *expected_kind,
            bad_block,
            prefix_gas_used,
            &r_err,
        );

        // 3) EthrexDB v6 `add_block_pipeline` MUST reject with exact complete diagnostic!
        let e_err = edb_bc
            .add_block_pipeline(bad_block.clone(), None)
            .expect_err(&format!(
                "{case_name}: EthrexDB add_block_pipeline MUST reject"
            ));
        assert_chain_tx_error_matches(
            &format!("{case_name}_edb"),
            *expected_kind,
            bad_block,
            prefix_gas_used,
            &e_err,
        );

        // 4) Stateless `ethrex-guest-program` MUST reject ALL 15 tx mutations with exact diagnostic!
        let g_err = validate_blocks_statelessly(
            std::slice::from_ref(bad_block),
            valid_b2_witness.clone(),
            Arc::new(NativeCrypto),
        )
        .expect_err(&format!("{case_name}: stateless guest MUST reject"));
        assert_guest_tx_error_matches(
            &format!("{case_name}_guest"),
            *expected_kind,
            bad_block,
            prefix_gas_used,
            &g_err,
        );

        // 5) Genuine Block-STM speculative capture + reuse on ALL prefix txs `0..tx_idx` BEFORE
        //    rejecting the EVM-layer invalid tx at `tx_idx`! (`invalid_chain_id` is caught pre-EVM
        //    by `validate_block` in steps 2–4.)
        if !matches!(expected_kind, ExpectedTxInvalid::InvalidChainId { .. }) {
            let vm_db = StoreVmDatabase::new(edb_store.clone(), b1_hdr.clone())
                .unwrap_or_else(|e| panic!("{case_name}: StoreVmDatabase: {e}"));
            let mut stm_evm = Evm::new_for_l1(vm_db, Arc::new(NativeCrypto));
            let store_for_warm = Arc::clone(&stm_evm.db.store);
            let warmed = Arc::new(WarmedTxs::new(bad_block.body.transactions.len()));
            warmed.set_parent_store(&store_for_warm);

            // For cumulative gas, all 4 distinct-sender txs are individually valid against parent
            // state; for all other cases, exactly `tx_idx` prefix txs are valid against parent state!
            let expected_warmed = if matches!(
                expected_kind,
                ExpectedTxInvalid::GasAllowanceExceeded { .. }
            ) {
                bad_block.body.transactions.len()
            } else {
                tx_idx
            };
            let cancelled = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let warm_ref = &warmed;
                let cancel_ref = &cancelled;
                let warming = scope.spawn(move || {
                    LEVM::warm_block(
                        bad_block,
                        store_for_warm,
                        VMType::L1,
                        &NativeCrypto,
                        cancel_ref,
                        None,
                        Some(warm_ref),
                        false,
                        None,
                        None,
                    )
                });
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while warmed.warmed_count() < expected_warmed
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let reached = warmed.warmed_count() >= expected_warmed;
                warmed.finish();
                let warm_res = warming
                    .join()
                    .unwrap_or_else(|_| panic!("{case_name}: Block-STM warm_block panicked"));
                if let Err(err) = warm_res {
                    assert_evm_tx_error_matches(
                        &format!("{case_name}_warm_block"),
                        *expected_kind,
                        bad_block,
                        prefix_gas_used,
                        &err,
                    );
                }
                assert!(
                    reached,
                    "{case_name}: Block-STM warmer timed out before capturing {expected_warmed} parent-valid txs (got {})",
                    warmed.warmed_count()
                );
            });

            let queue_len = AtomicUsize::new(0);
            let (merkle_tx, _merkle_rx) = std::sync::mpsc::channel();
            let stm_err = stm_evm
                .execute_block_pipeline(
                    bad_block,
                    Some(merkle_tx),
                    &queue_len,
                    None,
                    false,
                    Some(&warmed),
                )
                .expect_err(&format!(
                    "{case_name}: Block-STM execute_block_pipeline MUST reject"
                ));
            // Pigeonhole proof: canonical execution executes strictly `0..tx_idx` before aborting
            // at `tx_idx`, so `reused_holds_passed() == tx_idx` mathematically proves EVERY prefix
            // tx `0..tx_idx` was captured AND canonically reused!
            assert_eq!(
                warmed.reused_holds_passed(),
                tx_idx,
                "{case_name}: Block-STM MUST capture & reuse ALL {tx_idx} prefix txs `0..{tx_idx}` before rejecting tx[{tx_idx}]"
            );
            assert_evm_tx_error_matches(
                &format!("{case_name}_stm"),
                *expected_kind,
                bad_block,
                prefix_gas_used,
                &stm_err,
            );
        }

        assert_full_state_preserved(case_name, bad_block);
    }

    // -----------------------------------------------------------------------
    // Part B: 6 Block-Commitment & Tx-Signature Corruptions (EXACT error parity
    //         across `in-memory MPT` == `EthrexDB v6` == `guest-program` stateless!)
    // -----------------------------------------------------------------------
    let header_corruptions: Vec<(&str, ExpectedHeaderCorruption, Block)> = vec![
        (
            "corrupted_state_root",
            ExpectedHeaderCorruption::StateRoot,
            {
                let mut blk = valid_b2.clone();
                blk.header.state_root.0[0] ^= 0x01;
                blk.header.hash = Default::default();
                blk
            },
        ),
        (
            "corrupted_receipts_root",
            ExpectedHeaderCorruption::ReceiptsRoot,
            {
                let mut blk = valid_b2.clone();
                blk.header.receipts_root.0[0] ^= 0x01;
                blk.header.hash = Default::default();
                blk
            },
        ),
        (
            "corrupted_logs_bloom",
            ExpectedHeaderCorruption::LogsBloom,
            {
                let mut blk = valid_b2.clone();
                blk.header.logs_bloom.0[0] ^= 0x01;
                blk.header.hash = Default::default();
                blk
            },
        ),
        ("corrupted_gas_used", ExpectedHeaderCorruption::GasUsed, {
            let mut blk = valid_b2.clone();
            blk.header.gas_used = blk.header.gas_used.saturating_add(1);
            blk.header.hash = Default::default();
            blk
        }),
        (
            "corrupted_requests_hash",
            ExpectedHeaderCorruption::RequestsHash,
            {
                let mut blk = valid_b2.clone();
                let mut rh = blk.header.requests_hash.unwrap_or_default();
                rh.0[0] ^= 0x01;
                blk.header.requests_hash = Some(rh);
                blk.header.hash = Default::default();
                blk
            },
        ),
        // Isolated tx-signature corruption on `valid_b2` (RLP-redecoded so all sender/hash caches
        // are cleared exactly like an incoming network/Engine API block, updating ONLY
        // `transactions_root` so body validation passes and rejection comes strictly from signature recovery!)
        (
            "invalid_tx_signature",
            ExpectedHeaderCorruption::InvalidSignature,
            {
                use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
                let mut blk = valid_b2.clone();
                let mutated = match blk.body.transactions.first() {
                    Some(Transaction::EIP1559Transaction(inner)) => {
                        let mut bad = inner.clone();
                        bad.signature_r = U256::zero();
                        bad.signature_s = U256::zero();
                        let encoded = Transaction::EIP1559Transaction(bad).encode_to_vec();
                        Transaction::decode(&encoded)
                            .unwrap_or_else(|e| panic!("decode bad sig tx: {e}"))
                    }
                    other => {
                        panic!("expected valid_b2 tx[0] to be EIP1559Transaction, got {other:?}")
                    }
                };
                blk.body.transactions[0] = mutated;
                blk.header.transactions_root =
                    compute_transactions_root(&blk.body.transactions, &NativeCrypto);
                blk.header.hash = Default::default();
                blk
            },
        ),
    ];

    assert_eq!(
        header_corruptions.len(),
        6,
        "Part B MUST exercise all 6 commitment & signature corruptions"
    );
    let unique_hdr_names: BTreeSet<&str> = header_corruptions.iter().map(|(n, _, _)| *n).collect();
    assert_eq!(
        unique_hdr_names.len(),
        header_corruptions.len(),
        "Part B corruption case names must be unique"
    );

    for (case_name, expected, bad_block) in &header_corruptions {
        let r_err = serial_mpt_bc
            .add_block(bad_block.clone())
            .expect_err(&format!("{case_name}: in-memory MPT add_block MUST reject"));
        let e_err = edb_bc
            .add_block_pipeline(bad_block.clone(), None)
            .expect_err(&format!(
                "{case_name}: EthrexDB add_block_pipeline MUST reject"
            ));
        let g_err = validate_blocks_statelessly(
            std::slice::from_ref(bad_block),
            valid_b2_witness.clone(),
            Arc::new(NativeCrypto),
        )
        .expect_err(&format!("{case_name}: stateless guest MUST reject"));

        assert_header_corruption_matches(&format!("{case_name}_rocks"), *expected, &r_err, &g_err);
        assert_header_corruption_matches(&format!("{case_name}_edb"), *expected, &e_err, &g_err);

        if matches!(expected, ExpectedHeaderCorruption::InvalidSignature) {
            let mut revm_sig_probe = revm_parent.clone();
            assert!(
                matches!(
                    revm_sig_probe.execute_block(bad_block),
                    Err(RevmBlockError::SenderRecoveryFailed { tx_idx: 0, .. })
                ),
                "invalid_tx_signature must fail sender recovery at tx_idx=0 before revm execution"
            );
        }

        assert_full_state_preserved(case_name, bad_block);
    }

    // -----------------------------------------------------------------------
    // Part C: Positive Control — unmutated sibling `valid_b2` is accepted cleanly & identically
    //         by `revm`, `in-memory MPT`, `EthrexDB v6`, `Block-STM`, and `guest-program` stateless!
    // -----------------------------------------------------------------------
    let revm_b2 = revm_parent
        .execute_block(&valid_b2)
        .unwrap_or_else(|e| panic!("revm valid B2 control failed: {e:?}"));
    assert_eq!(revm_b2.state_root, valid_b2.header.state_root);
    assert_eq!(revm_b2.receipts_root, valid_b2.header.receipts_root);
    assert_eq!(revm_b2.logs_bloom, valid_b2.header.logs_bloom);
    assert_eq!(Some(revm_b2.requests_hash), valid_b2.header.requests_hash);

    assert_block_stm_parity_on_block(
        "invalid_suite_positive_b2",
        &edb_store,
        b1_hdr,
        &revm_b1.accounts,
        &revm_b1.storages,
        &valid_b2,
        &revm_b2,
        4,
    );

    serial_mpt_bc
        .add_block(valid_b2.clone())
        .unwrap_or_else(|e| panic!("in-memory MPT valid B2 control failed: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, valid_b2.hash(), b1_hash, b1_hash)
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT valid B2 FCU: {e}"));

    edb_bc
        .add_block_pipeline(valid_b2.clone(), None)
        .unwrap_or_else(|e| panic!("EthrexDB valid B2 control failed: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, valid_b2.hash(), b1_hash, b1_hash)
        .await
        .unwrap_or_else(|e| panic!("EthrexDB valid B2 FCU: {e}"));
    let post_reject_edb_witness = edb_bc
        .generate_witness_for_blocks(std::slice::from_ref(&valid_b2))
        .await
        .unwrap_or_else(|e| panic!("EthrexDB post-rejection witness for valid B2: {e}"));
    validate_blocks_statelessly(
        std::slice::from_ref(&valid_b2),
        post_reject_edb_witness,
        Arc::new(NativeCrypto),
    )
    .unwrap_or_else(|e| panic!("post-rejection stateless guest valid B2 control failed: {e}"));
    edb_store
        .checkpoint_inline_merkle_v2_through(valid_b2.hash())
        .unwrap_or_else(|e| panic!("EthrexDB valid B2 checkpoint: {e}"));

    assert_eq!(
        edb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("edb verify valid B2: {e}")),
        Some(revm_b2.state_root)
    );
    assert_ethrexdb_lidx_attached("invalid_suite_positive_b2", edb_dir.path(), &edb_backend);
    assert_ethrexdb_code_slab_attached("invalid_suite_positive_b2", edb_dir.path(), &edb_store);
}
