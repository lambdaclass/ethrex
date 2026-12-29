#![forbid(unsafe_code)]

//! **Model–Implementation Drift Guard** (`soundness/drift_guard`).
//!
//! Enforces with **ZERO hot-path runtime overhead** (standalone workspace,
//! excluded from root `/Cargo.toml` and `Dockerfile`) compile-time surface locks,
//! constant fingerprints, AST-structural protocol-ordering & error-propagation
//! checks, bidirectional TLA+ registry locks, and `unsafe` inventory verification:
//!
//! 1. **Compile-Time Exhaustive Wildcard-Free Enum & Struct Surface Lock:**
//!    - `Fork`, `TxType`, `EnvelopeTxType`, `PayloadValidationStatus`,
//!      `PayloadStatus`, `SyncMode`, `Opcode`, `InvalidBlockError`, `ChainError`,
//!      `ForkChoiceElement`, `InvalidForkChoice`, and `EvmError` (including
//!      explicit field bindings — zero `{ .. }` field ignores!).
//! 2. **Protocol Constant & Parameter Fingerprints:**
//!    - Pins live constants from `ethrex-common`, `ethrex-levm` (including gas
//!      & EIP-7702 refund constants), and `ethrex-blockchain`.
//! 3. **Syntax-Aware (`syn`), Unique-Function Protocol-Ordering Anchors:**
//!    - Parses live `crates/` sources with `syn::parse_file` (unique `(impl_type, fn_name)`
//!      resolution — fails closed on 0 or >1 matches!) and checks canonical token streams.
//!    - Binds anchors to exact statements, receivers, branches, positional arguments (on
//!      pinned storage, replay, overlay, and Engine API error exits), and error exits across
//!      `Blockchain::add_block_pipeline_inner`, `Blockchain::store_block_with_depth_and_parent_root`,
//!      `Blockchain::store_block_arc_with_depth_and_parent_root`, `PostValidCleanup`,
//!      `Store::apply_updates`, `Store::store_single_block_updates_arc_with_parent_state_root`,
//!      `Store::apply_updates_inner`, `Store::from_backend_inner_with_options` (persist worker),
//!      `start_block_executor_inner`, `try_execute_payload`, `LeaderClassifierGuard`,
//!      `run_detached_classifier`, `classify_execution`, `server_shutdown`,
//!      and `reorg_apply_deep`.
//! 4. **Bidirectional TLA+ <-> Rust Executable Registry Lock:**
//!    - Scans `soundness/tla/*.{tla,cfg}`, parses `.cfg` `SPECIFICATION`, typed `CONSTANT`s,
//!      `INVARIANT`s, and `PROPERTY`s, checks `Spec` + `Fairness` + strict `Next` grammar,
//!      verifies non-ignored AST `#[test]` functions, and binds every `.cfg` invariant to an
//!      executable Rust predicate in `TLA_INVARIANT_CHECKS`.
//! 5. **Unsafe Inventory Lock:**
//!    - Rejects duplicate paths in `.github/unsafe-inventory.txt`, runs
//!      `.github/scripts/check_unsafe_inventory.py`, and fails closed on untracked
//!      `unsafe` Rust files under `crates/` (via `git ls-files -z`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;

use bytes::Bytes;
use ethrex_blockchain::DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD;
use ethrex_blockchain::error::{ChainError, ForkChoiceElement, InvalidForkChoice};
use ethrex_common::constants::{
    AMSTERDAM_MAX_CODE_SIZE, BAL_ITEM_COST, BLOB_BASE_COST, DEFAULT_OMMERS_HASH,
    DEFAULT_REQUESTS_HASH, EMPTY_BLOCK_ACCESS_LIST_HASH, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH,
    EMPTY_WITHDRAWALS_HASH, GAS_PER_BLOB, MAINNET_DEPOSIT_CONTRACT_ADDRESS, MAX_BLOCK_SIZE,
    MAX_RLP_BLOCK_SIZE, MIN_BASE_FEE_PER_BLOB_GAS, POST_OSAKA_GAS_LIMIT_CAP,
    RLP_BLOCK_SIZE_SAFETY_MARGIN, SYSTEM_ADDRESS, TX_MAX_GAS_LIMIT_AMSTERDAM,
    TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM,
};
use ethrex_common::types::{
    EnvelopeTxType, Fork, GAS_LIMIT_ADJUSTMENT_FACTOR, GAS_LIMIT_MINIMUM, InvalidBlockBodyError,
    InvalidBlockHeaderError, MAX_BLOB_COUNT, MAX_BLOB_COUNT_ELECTRA, MAX_BLOB_TX_SIZE, TxType,
};
use ethrex_common::{Address, H160, H256, InvalidBlockError};
use ethrex_levm::constants::{
    AMSTERDAM_INIT_CODE_MAX_SIZE, INIT_CODE_MAX_SIZE, LAST_AVAILABLE_BLOCK_LIMIT,
    MAX_BLOB_COUNT_TX, MAX_CODE_SIZE, MIN_BASE_FEE_PER_BLOB_GAS as LEVM_MIN_BASE_FEE_PER_BLOB_GAS,
    PER_AUTH_BASE_COST, PER_EMPTY_ACCOUNT_COST, REFUND_AUTH_PER_EXISTING_ACCOUNT, STACK_LIMIT,
    SYS_CALL_GAS_LIMIT, SYSTEM_MAX_SSTORES_PER_CALL, TX_BASE_COST, TX_BASE_COST_AMSTERDAM,
};
use ethrex_levm::gas_cost::BLOB_GAS_PER_BLOB as LEVM_BLOB_GAS_PER_BLOB;
use ethrex_levm::opcodes::Opcode;
use ethrex_p2p::sync::SyncMode;
use ethrex_rlp::error::RLPDecodeError;
use ethrex_rpc::types::payload::{PayloadStatus, PayloadValidationStatus};
use ethrex_soundness_drift_guard::{
    Fnv1a64, MatchArmInfo, NextActionForm, TopLevelStmt, assert_fn_for_loop_unconditional,
    collect_ignored_fns_in_rust_src, compact_rust_tokens, extract_const_str_slice,
    extract_tla_operator_body, extract_tla_param_operator_body,
    extract_unique_builder_spawn_loop_stmts, extract_unique_closure_stmts_in_if,
    extract_unique_fn_method_closure_stmts, extract_unique_fn_scoped_spawn_stmts,
    extract_unique_fn_stmts, extract_unique_fn_tokens, extract_unique_if_then_stmts,
    extract_unique_match_arm_async_spawn_stmts, extract_unique_match_arm_if_stmts,
    extract_unique_match_arm_stmts, extract_unique_match_by_scrutinee,
    extract_unique_spawn_loop_arm_if_else_stmts, extract_unique_spawn_loop_match_arm_with_chain,
    extract_unique_terminal_match_by_scrutinee, fn_has_rebinding_or_assignment_after,
    has_active_test_fn, has_active_tla_module_header, has_unsafe_keyword_token,
    if_branch_has_rebinding_or_assignment_after, parse_tla_cfg, parse_tla_next_actions,
    verify_tla_spec_and_fairness,
};
use ethrex_soundness_tla::{
    ALL_GROUNDED_ACTIONS, EngineApiState, TLA_CFG_MAX_EPOCH, TLA_INVARIANT_CHECKS,
    TLA_NEXT_ACTION_REGISTRY, TLA_PROPERTY_REGISTRY,
};
use ethrex_storage::error::StoreError;
use ethrex_trie::TrieError;
use ethrex_vm::EvmError;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("expected soundness/drift_guard under repository root"))
}

// ============================================================================
// PILLAR 1: COMPILE-TIME EXHAUSTIVE WILDCARD-FREE ENUM & STRUCT SURFACE LOCK
// ============================================================================

/// Non-coercing compile-time exact field-type lock: unlike `let _: &String = x;`,
/// this NEVER accepts `&Box<String>` via deref coercion!
trait ExactType<T> {}
impl<T> ExactType<T> for T {}

fn assert_exact_type<Expected>(_: &impl ExactType<Expected>) {}

fn fork_discriminant_lock(fork: Fork) -> (u8, &'static str) {
    match fork {
        Fork::Frontier => (0, "Frontier"),
        Fork::FrontierThawing => (1, "FrontierThawing"),
        Fork::Homestead => (2, "Homestead"),
        Fork::DaoFork => (3, "DaoFork"),
        Fork::Tangerine => (4, "Tangerine"),
        Fork::SpuriousDragon => (5, "SpuriousDragon"),
        Fork::Byzantium => (6, "Byzantium"),
        Fork::Constantinople => (7, "Constantinople"),
        Fork::Petersburg => (8, "Petersburg"),
        Fork::Istanbul => (9, "Istanbul"),
        Fork::MuirGlacier => (10, "MuirGlacier"),
        Fork::Berlin => (11, "Berlin"),
        Fork::London => (12, "London"),
        Fork::ArrowGlacier => (13, "ArrowGlacier"),
        Fork::GrayGlacier => (14, "GrayGlacier"),
        Fork::Paris => (15, "Paris"),
        Fork::Shanghai => (16, "Shanghai"),
        Fork::Cancun => (17, "Cancun"),
        Fork::Prague => (18, "Prague"),
        Fork::Osaka => (19, "Osaka"),
        Fork::BPO1 => (20, "BPO1"),
        Fork::BPO2 => (21, "BPO2"),
        Fork::BPO3 => (22, "BPO3"),
        Fork::BPO4 => (23, "BPO4"),
        Fork::BPO5 => (24, "BPO5"),
        Fork::Amsterdam => (25, "Amsterdam"),
        Fork::Hegota => (26, "Hegota"),
        Fork::LStar => (27, "LStar"),
    }
}

fn tx_type_byte_lock(tx_type: TxType) -> u8 {
    match tx_type {
        TxType::Legacy => 0x00,
        TxType::EIP2930 => 0x01,
        TxType::EIP1559 => 0x02,
        TxType::EIP4844 => 0x03,
        TxType::EIP7702 => 0x04,
        TxType::Frame => 0x06,
        TxType::FeeToken => 0x7d,
        TxType::Privileged => 0x7e,
    }
}

fn envelope_tx_type_lock(env: EnvelopeTxType) -> u8 {
    match env {
        EnvelopeTxType::EIP2930 => 0x01,
        EnvelopeTxType::EIP1559 => 0x02,
        EnvelopeTxType::EIP4844 => 0x03,
        EnvelopeTxType::EIP7702 => 0x04,
        EnvelopeTxType::Frame => 0x06,
        EnvelopeTxType::FeeToken => 0x7d,
        EnvelopeTxType::Privileged => 0x7e,
    }
}

fn payload_status_lock(status: PayloadValidationStatus) -> &'static str {
    match status {
        PayloadValidationStatus::Valid => "VALID",
        PayloadValidationStatus::Invalid => "INVALID",
        PayloadValidationStatus::Syncing => "SYNCING",
        PayloadValidationStatus::Accepted => "ACCEPTED",
    }
}

fn sync_mode_lock(mode: &SyncMode) -> &'static str {
    match mode {
        SyncMode::Full => "Full",
        SyncMode::Snap => "Snap",
    }
}

/// Exhaustive lock on `InvalidBlockError` — zero `{ .. }` field wildcards,
/// pinning every variant name AND field name/type!
fn invalid_block_error_lock(err: &InvalidBlockError) -> &'static str {
    match err {
        InvalidBlockError::RequestsHashMismatch => "RequestsHashMismatch",
        InvalidBlockError::BlockAccessListHashMismatch => "BlockAccessListHashMismatch",
        InvalidBlockError::BurnedFeesMismatch => "BurnedFeesMismatch",
        InvalidBlockError::BlockAccessListIndexOutOfBounds { index, max } => {
            assert_exact_type::<u32>(index);
            assert_exact_type::<u32>(max);
            "BlockAccessListIndexOutOfBounds"
        }
        InvalidBlockError::BlockAccessListSizeExceeded { items, max_items } => {
            assert_exact_type::<u64>(items);
            assert_exact_type::<u64>(max_items);
            "BlockAccessListSizeExceeded"
        }
        InvalidBlockError::BlockAccessListCodeTooLarge { address, size, max } => {
            assert_exact_type::<Address>(address);
            assert_exact_type::<usize>(size);
            assert_exact_type::<u64>(max);
            "BlockAccessListCodeTooLarge"
        }
        InvalidBlockError::StateRootMismatch => "StateRootMismatch",
        InvalidBlockError::ReceiptsRootMismatch => "ReceiptsRootMismatch",
        InvalidBlockError::LogsBloomMismatch => "LogsBloomMismatch",
        InvalidBlockError::InvalidHeader(err) => {
            assert_exact_type::<InvalidBlockHeaderError>(err);
            "InvalidHeader"
        }
        InvalidBlockError::InvalidBody(err) => {
            assert_exact_type::<InvalidBlockBodyError>(err);
            "InvalidBody"
        }
        InvalidBlockError::ExceededMaxBlobGasPerBlock => "ExceededMaxBlobGasPerBlock",
        InvalidBlockError::ExceededMaxBlobNumberPerBlock => "ExceededMaxBlobNumberPerBlock",
        InvalidBlockError::GasUsedMismatch(used, expected) => {
            assert_exact_type::<u64>(used);
            assert_exact_type::<u64>(expected);
            "GasUsedMismatch"
        }
        InvalidBlockError::BlobGasUsedMismatch => "BlobGasUsedMismatch",
        InvalidBlockError::InvalidTransaction(msg) => {
            assert_exact_type::<String>(msg);
            "InvalidTransaction"
        }
        InvalidBlockError::MaximumRlpSizeExceeded(max, actual) => {
            assert_exact_type::<u64>(max);
            assert_exact_type::<u64>(actual);
            "MaximumRlpSizeExceeded"
        }
        InvalidBlockError::InvalidBlockFork => "InvalidBlockFork",
        InvalidBlockError::UnsupportedTransactionType(ty) => {
            assert_exact_type::<u8>(ty);
            "UnsupportedTransactionType"
        }
        InvalidBlockError::InvalidTransactionChainId { have, want } => {
            assert_exact_type::<u64>(have);
            assert_exact_type::<u64>(want);
            "InvalidTransactionChainId"
        }
        InvalidBlockError::TransactionTypeBeforeFork(ty) => {
            assert_exact_type::<u8>(ty);
            "TransactionTypeBeforeFork"
        }
        InvalidBlockError::InvalidOmmer(msg) => {
            assert_exact_type::<String>(msg);
            "InvalidOmmer"
        }
    }
}

fn chain_error_lock(err: &ChainError) -> &'static str {
    match err {
        ChainError::InvalidBlock(inner) => {
            assert_exact_type::<InvalidBlockError>(inner);
            invalid_block_error_lock(inner)
        }
        ChainError::ParentNotFound => "ParentNotFound",
        ChainError::ParentStateNotFound => "ParentStateNotFound",
        ChainError::StoreError(inner) => {
            assert_exact_type::<StoreError>(inner);
            "StoreError"
        }
        ChainError::TrieError(inner) => {
            assert_exact_type::<TrieError>(inner);
            "TrieError"
        }
        ChainError::RLPDecodeError(inner) => {
            assert_exact_type::<RLPDecodeError>(inner);
            "RLPDecodeError"
        }
        ChainError::EvmError(inner) => {
            assert_exact_type::<EvmError>(inner);
            evm_error_lock(inner)
        }
        ChainError::InvalidTransaction(msg) => {
            assert_exact_type::<String>(msg);
            "InvalidTransaction"
        }
        ChainError::WitnessGeneration(msg) => {
            assert_exact_type::<String>(msg);
            "WitnessGeneration"
        }
        ChainError::Custom(msg) => {
            assert_exact_type::<String>(msg);
            "Custom"
        }
        ChainError::UnknownPayload => "UnknownPayload",
    }
}

fn evm_error_lock(err: &EvmError) -> &'static str {
    match err {
        EvmError::Transaction(msg) => {
            assert_exact_type::<String>(msg);
            "Transaction"
        }
        EvmError::Header(msg) => {
            assert_exact_type::<String>(msg);
            "Header"
        }
        EvmError::DB(msg) => {
            assert_exact_type::<String>(msg);
            "DB"
        }
        EvmError::Precompile(msg) => {
            assert_exact_type::<String>(msg);
            "Precompile"
        }
        EvmError::InvalidEVM(msg) => {
            assert_exact_type::<String>(msg);
            "InvalidEVM"
        }
        EvmError::Custom(msg) => {
            assert_exact_type::<String>(msg);
            "Custom"
        }
        EvmError::InvalidDepositRequest => "InvalidDepositRequest",
        EvmError::SystemContractCallFailed(msg) => {
            assert_exact_type::<String>(msg);
            "SystemContractCallFailed"
        }
        EvmError::Internal(msg) => {
            assert_exact_type::<String>(msg);
            "Internal"
        }
        EvmError::MissingState(msg) => {
            assert_exact_type::<String>(msg);
            "MissingState"
        }
    }
}

fn fork_choice_element_lock(elem: &ForkChoiceElement) -> &'static str {
    match elem {
        ForkChoiceElement::Head => "Head",
        ForkChoiceElement::Safe => "Safe",
        ForkChoiceElement::Finalized => "Finalized",
    }
}

/// Exhaustive lock on `InvalidForkChoice` — zero `{ .. }` or `_` field wildcards!
fn invalid_fork_choice_lock(err: &InvalidForkChoice) -> &'static str {
    match err {
        InvalidForkChoice::StoreError(inner) => {
            assert_exact_type::<StoreError>(inner);
            "StoreError"
        }
        InvalidForkChoice::Syncing => "Syncing",
        InvalidForkChoice::InvalidHeadHash => "InvalidHeadHash",
        InvalidForkChoice::NewHeadAlreadyCanonical => "NewHeadAlreadyCanonical",
        InvalidForkChoice::ElementNotFound(elem) => {
            assert_exact_type::<ForkChoiceElement>(elem);
            fork_choice_element_lock(elem)
        }
        InvalidForkChoice::PreMergeBlock => "PreMergeBlock",
        InvalidForkChoice::Unordered => "Unordered",
        InvalidForkChoice::Disconnected(a, b) => {
            assert_exact_type::<ForkChoiceElement>(a);
            assert_exact_type::<ForkChoiceElement>(b);
            let _ = fork_choice_element_lock(b);
            fork_choice_element_lock(a)
        }
        InvalidForkChoice::InvalidHead => "InvalidHead",
        InvalidForkChoice::InvalidAncestor(hash) => {
            assert_exact_type::<H256>(hash);
            "InvalidAncestor"
        }
        InvalidForkChoice::UnlinkedHead => "UnlinkedHead",
        InvalidForkChoice::TooDeepReorg { reorg_depth, limit } => {
            assert_exact_type::<u64>(reorg_depth);
            assert_exact_type::<u64>(limit);
            "TooDeepReorg"
        }
        InvalidForkChoice::StateNotReachable => "StateNotReachable",
        InvalidForkChoice::MissingBodies(hashes) => {
            assert_exact_type::<Vec<H256>>(hashes);
            "MissingBodies"
        }
        InvalidForkChoice::ReorgDeferred => "ReorgDeferred",
        InvalidForkChoice::UnexecutedHead => "UnexecutedHead",
    }
}

fn opcode_byte_lock(op: Opcode) -> u8 {
    match op {
        Opcode::STOP => 0x00,
        Opcode::ADD => 0x01,
        Opcode::MUL => 0x02,
        Opcode::SUB => 0x03,
        Opcode::DIV => 0x04,
        Opcode::SDIV => 0x05,
        Opcode::MOD => 0x06,
        Opcode::SMOD => 0x07,
        Opcode::ADDMOD => 0x08,
        Opcode::MULMOD => 0x09,
        Opcode::EXP => 0x0A,
        Opcode::SIGNEXTEND => 0x0B,
        Opcode::LT => 0x10,
        Opcode::GT => 0x11,
        Opcode::SLT => 0x12,
        Opcode::SGT => 0x13,
        Opcode::EQ => 0x14,
        Opcode::ISZERO => 0x15,
        Opcode::AND => 0x16,
        Opcode::OR => 0x17,
        Opcode::XOR => 0x18,
        Opcode::NOT => 0x19,
        Opcode::BYTE => 0x1A,
        Opcode::SHL => 0x1B,
        Opcode::SHR => 0x1C,
        Opcode::SAR => 0x1D,
        Opcode::CLZ => 0x1E,
        Opcode::KECCAK256 => 0x20,
        Opcode::ADDRESS => 0x30,
        Opcode::BALANCE => 0x31,
        Opcode::ORIGIN => 0x32,
        Opcode::CALLER => 0x33,
        Opcode::CALLVALUE => 0x34,
        Opcode::CALLDATALOAD => 0x35,
        Opcode::CALLDATASIZE => 0x36,
        Opcode::CALLDATACOPY => 0x37,
        Opcode::CODESIZE => 0x38,
        Opcode::CODECOPY => 0x39,
        Opcode::GASPRICE => 0x3A,
        Opcode::EXTCODESIZE => 0x3B,
        Opcode::EXTCODECOPY => 0x3C,
        Opcode::RETURNDATASIZE => 0x3D,
        Opcode::RETURNDATACOPY => 0x3E,
        Opcode::EXTCODEHASH => 0x3F,
        Opcode::BLOCKHASH => 0x40,
        Opcode::COINBASE => 0x41,
        Opcode::TIMESTAMP => 0x42,
        Opcode::NUMBER => 0x43,
        Opcode::PREVRANDAO => 0x44,
        Opcode::GASLIMIT => 0x45,
        Opcode::CHAINID => 0x46,
        Opcode::SELFBALANCE => 0x47,
        Opcode::BASEFEE => 0x48,
        Opcode::BLOBHASH => 0x49,
        Opcode::BLOBBASEFEE => 0x4A,
        Opcode::SLOTNUM => 0x4B,
        Opcode::POP => 0x50,
        Opcode::MLOAD => 0x51,
        Opcode::MSTORE => 0x52,
        Opcode::MSTORE8 => 0x53,
        Opcode::SLOAD => 0x54,
        Opcode::SSTORE => 0x55,
        Opcode::JUMP => 0x56,
        Opcode::JUMPI => 0x57,
        Opcode::PC => 0x58,
        Opcode::MSIZE => 0x59,
        Opcode::GAS => 0x5A,
        Opcode::JUMPDEST => 0x5B,
        Opcode::TLOAD => 0x5C,
        Opcode::TSTORE => 0x5D,
        Opcode::MCOPY => 0x5E,
        Opcode::PUSH0 => 0x5F,
        Opcode::PUSH1 => 0x60,
        Opcode::PUSH2 => 0x61,
        Opcode::PUSH3 => 0x62,
        Opcode::PUSH4 => 0x63,
        Opcode::PUSH5 => 0x64,
        Opcode::PUSH6 => 0x65,
        Opcode::PUSH7 => 0x66,
        Opcode::PUSH8 => 0x67,
        Opcode::PUSH9 => 0x68,
        Opcode::PUSH10 => 0x69,
        Opcode::PUSH11 => 0x6A,
        Opcode::PUSH12 => 0x6B,
        Opcode::PUSH13 => 0x6C,
        Opcode::PUSH14 => 0x6D,
        Opcode::PUSH15 => 0x6E,
        Opcode::PUSH16 => 0x6F,
        Opcode::PUSH17 => 0x70,
        Opcode::PUSH18 => 0x71,
        Opcode::PUSH19 => 0x72,
        Opcode::PUSH20 => 0x73,
        Opcode::PUSH21 => 0x74,
        Opcode::PUSH22 => 0x75,
        Opcode::PUSH23 => 0x76,
        Opcode::PUSH24 => 0x77,
        Opcode::PUSH25 => 0x78,
        Opcode::PUSH26 => 0x79,
        Opcode::PUSH27 => 0x7A,
        Opcode::PUSH28 => 0x7B,
        Opcode::PUSH29 => 0x7C,
        Opcode::PUSH30 => 0x7D,
        Opcode::PUSH31 => 0x7E,
        Opcode::PUSH32 => 0x7F,
        Opcode::DUP1 => 0x80,
        Opcode::DUP2 => 0x81,
        Opcode::DUP3 => 0x82,
        Opcode::DUP4 => 0x83,
        Opcode::DUP5 => 0x84,
        Opcode::DUP6 => 0x85,
        Opcode::DUP7 => 0x86,
        Opcode::DUP8 => 0x87,
        Opcode::DUP9 => 0x88,
        Opcode::DUP10 => 0x89,
        Opcode::DUP11 => 0x8A,
        Opcode::DUP12 => 0x8B,
        Opcode::DUP13 => 0x8C,
        Opcode::DUP14 => 0x8D,
        Opcode::DUP15 => 0x8E,
        Opcode::DUP16 => 0x8F,
        Opcode::SWAP1 => 0x90,
        Opcode::SWAP2 => 0x91,
        Opcode::SWAP3 => 0x92,
        Opcode::SWAP4 => 0x93,
        Opcode::SWAP5 => 0x94,
        Opcode::SWAP6 => 0x95,
        Opcode::SWAP7 => 0x96,
        Opcode::SWAP8 => 0x97,
        Opcode::SWAP9 => 0x98,
        Opcode::SWAP10 => 0x99,
        Opcode::SWAP11 => 0x9A,
        Opcode::SWAP12 => 0x9B,
        Opcode::SWAP13 => 0x9C,
        Opcode::SWAP14 => 0x9D,
        Opcode::SWAP15 => 0x9E,
        Opcode::SWAP16 => 0x9F,
        Opcode::LOG0 => 0xA0,
        Opcode::LOG1 => 0xA1,
        Opcode::LOG2 => 0xA2,
        Opcode::LOG3 => 0xA3,
        Opcode::LOG4 => 0xA4,
        Opcode::APPROVE => 0xAA,
        Opcode::TXPARAM => 0xB0,
        Opcode::FRAMEDATALOAD => 0xB1,
        Opcode::FRAMEDATACOPY => 0xB2,
        Opcode::FRAMEPARAM => 0xB3,
        Opcode::SIGPARAM => 0xB4,
        Opcode::DUPN => 0xE6,
        Opcode::SWAPN => 0xE7,
        Opcode::EXCHANGE => 0xE8,
        Opcode::CREATE => 0xF0,
        Opcode::CALL => 0xF1,
        Opcode::CALLCODE => 0xF2,
        Opcode::RETURN => 0xF3,
        Opcode::DELEGATECALL => 0xF4,
        Opcode::CREATE2 => 0xF5,
        Opcode::STATICCALL => 0xFA,
        Opcode::REVERT => 0xFD,
        Opcode::INVALID => 0xFE,
        Opcode::SELFDESTRUCT => 0xFF,
    }
}

#[test]
fn compile_time_exhaustive_enum_and_struct_surface_lock() {
    // 1. Fork: exact 28 variants, contiguous discriminants 0..=27, and &str bijection
    let all_forks = [
        Fork::Frontier,
        Fork::FrontierThawing,
        Fork::Homestead,
        Fork::DaoFork,
        Fork::Tangerine,
        Fork::SpuriousDragon,
        Fork::Byzantium,
        Fork::Constantinople,
        Fork::Petersburg,
        Fork::Istanbul,
        Fork::MuirGlacier,
        Fork::Berlin,
        Fork::London,
        Fork::ArrowGlacier,
        Fork::GrayGlacier,
        Fork::Paris,
        Fork::Shanghai,
        Fork::Cancun,
        Fork::Prague,
        Fork::Osaka,
        Fork::BPO1,
        Fork::BPO2,
        Fork::BPO3,
        Fork::BPO4,
        Fork::BPO5,
        Fork::Amsterdam,
        Fork::Hegota,
        Fork::LStar,
    ];
    assert_eq!(all_forks.len(), 28);
    for (idx, fork) in all_forks.into_iter().enumerate() {
        let (disc, name) = fork_discriminant_lock(fork);
        assert_eq!(usize::from(disc), idx);
        assert_eq!(fork as u8, disc);
        let as_str: &str = fork.into();
        assert_eq!(as_str, name);
    }

    // 2. TxType + EnvelopeTxType: verify BOTH `u8::from(tt)` AND `tt as u8` AND
    //    `EnvelopeTxType::from_type_byte(byte)` across ALL 256 byte values!
    let mut valid_tx_types = 0usize;
    let mut valid_envelopes = 0usize;
    for byte in 0..=u8::MAX {
        if let Some(tt) = TxType::from_u8(byte) {
            let expected = tx_type_byte_lock(tt);
            assert_eq!(u8::from(tt), expected);
            assert_eq!(tt as u8, expected);
            assert_eq!(byte, expected);
            valid_tx_types += 1;
            if let Some(env) = tt.as_envelope() {
                assert_eq!(envelope_tx_type_lock(env), byte);
                assert_ne!(
                    byte, 0x00,
                    "Legacy 0x00 must never decode as typed envelope"
                );
                let decoded = EnvelopeTxType::from_type_byte(byte)
                    .unwrap_or_else(|e| panic!("valid envelope byte {byte:#x} failed: {e}"));
                assert_eq!(decoded, env);
                valid_envelopes += 1;
            } else {
                assert_eq!(tt, TxType::Legacy);
                assert!(
                    EnvelopeTxType::from_type_byte(byte).is_err(),
                    "Legacy 0x00 must be rejected by EnvelopeTxType::from_type_byte"
                );
            }
        } else {
            assert!(
                EnvelopeTxType::from_type_byte(byte).is_err(),
                "unassigned byte {byte:#x} accepted by EnvelopeTxType::from_type_byte"
            );
        }
    }
    assert_eq!(
        valid_tx_types, 8,
        "DRIFT DETECTED: TxType variant count changed"
    );
    assert_eq!(
        valid_envelopes, 7,
        "DRIFT DETECTED: EnvelopeTxType variant count changed"
    );

    // 3. PayloadValidationStatus wire JSON roundtrip + populated PayloadStatus field/wire lock
    for (variant, expected_wire) in [
        (PayloadValidationStatus::Valid, "VALID"),
        (PayloadValidationStatus::Invalid, "INVALID"),
        (PayloadValidationStatus::Syncing, "SYNCING"),
        (PayloadValidationStatus::Accepted, "ACCEPTED"),
    ] {
        assert_eq!(payload_status_lock(variant.clone()), expected_wire);
        let serialized = serde_json::to_string(&variant)
            .unwrap_or_else(|e| panic!("serialize PayloadValidationStatus::{variant:?}: {e}"));
        assert_eq!(serialized, format!("\"{expected_wire}\""));
        let roundtrip: PayloadValidationStatus = serde_json::from_str(&serialized)
            .unwrap_or_else(|e| panic!("deserialize {serialized}: {e}"));
        assert_eq!(roundtrip, variant);
    }

    let populated = PayloadStatus {
        status: PayloadValidationStatus::Invalid,
        latest_valid_hash: Some(H256::repeat_byte(0xab)),
        validation_error: Some("state root mismatch".to_string()),
        witness: Some(Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef])),
    };
    let json_val = serde_json::to_value(&populated)
        .unwrap_or_else(|e| panic!("serialize populated PayloadStatus: {e}"));
    let obj = json_val
        .as_object()
        .unwrap_or_else(|| panic!("PayloadStatus must serialize as JSON object"));
    assert_eq!(obj.len(), 4);
    assert_eq!(obj.get("status").and_then(|v| v.as_str()), Some("INVALID"));
    assert_eq!(
        obj.get("latestValidHash").and_then(|v| v.as_str()),
        Some("0xabababababababababababababababababababababababababababababababab")
    );
    assert_eq!(
        obj.get("validationError").and_then(|v| v.as_str()),
        Some("state root mismatch")
    );
    assert_eq!(
        obj.get("witness").and_then(|v| v.as_str()),
        Some("0xdeadbeef")
    );
    let decoded: PayloadStatus = serde_json::from_value(json_val)
        .unwrap_or_else(|e| panic!("deserialize populated PayloadStatus: {e}"));
    let PayloadStatus {
        status: dec_status,
        latest_valid_hash: dec_lvh,
        validation_error: dec_err,
        witness: dec_witness,
    } = decoded;
    assert_eq!(dec_status, PayloadValidationStatus::Invalid);
    assert_eq!(dec_lvh, Some(H256::repeat_byte(0xab)));
    assert_eq!(dec_err.as_deref(), Some("state root mismatch"));
    assert_eq!(
        dec_witness,
        Some(Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]))
    );

    // Also verify absent-optional-fields wire shape: `witness: None` MUST be omitted
    // (`skip_serializing_if = "Option::is_none"`), while `latestValidHash` and
    // `validationError` serialize as `null` per Engine API JSON spec.
    let absent_opt = PayloadStatus::syncing();
    let absent_json = serde_json::to_value(&absent_opt)
        .unwrap_or_else(|e| panic!("serialize syncing PayloadStatus: {e}"));
    let absent_obj = absent_json
        .as_object()
        .unwrap_or_else(|| panic!("syncing PayloadStatus must serialize as JSON object"));
    assert_eq!(absent_obj.len(), 3);
    assert_eq!(
        absent_obj.get("status").and_then(|v| v.as_str()),
        Some("SYNCING")
    );
    assert!(
        absent_obj
            .get("latestValidHash")
            .is_some_and(|v| v.is_null())
    );
    assert!(
        absent_obj
            .get("validationError")
            .is_some_and(|v| v.is_null())
    );
    assert!(
        !absent_obj.contains_key("witness"),
        "PayloadStatus with witness: None must omit `witness` key on the wire"
    );

    // 4. SyncMode + error enum locks
    assert_eq!(sync_mode_lock(&SyncMode::Full), "Full");
    assert_eq!(sync_mode_lock(&SyncMode::Snap), "Snap");
    assert_eq!(
        chain_error_lock(&ChainError::InvalidBlock(
            InvalidBlockError::StateRootMismatch
        )),
        "StateRootMismatch"
    );
    assert_eq!(
        invalid_fork_choice_lock(&InvalidForkChoice::StateNotReachable),
        "StateNotReachable"
    );
    assert_eq!(
        invalid_fork_choice_lock(&InvalidForkChoice::MissingBodies(Vec::new())),
        "MissingBodies"
    );
    assert_eq!(
        invalid_fork_choice_lock(&InvalidForkChoice::ReorgDeferred),
        "ReorgDeferred"
    );
    assert_eq!(
        invalid_fork_choice_lock(&InvalidForkChoice::UnexecutedHead),
        "UnexecutedHead"
    );
    assert_eq!(
        evm_error_lock(&EvmError::InvalidDepositRequest),
        "InvalidDepositRequest"
    );

    // 5. Opcode: verify every byte in 0..=255 maps consistently through Opcode::from & opcode_byte_lock
    let mut distinct_valid_opcodes = BTreeSet::new();
    for byte in 0..=u8::MAX {
        let op = Opcode::from(byte);
        let locked_byte = opcode_byte_lock(op);
        assert_eq!(u8::from(op), locked_byte);
        if op != Opcode::INVALID {
            assert_eq!(
                locked_byte, byte,
                "DRIFT DETECTED: Opcode::from({byte:#x}) mapped to {op:?} ({locked_byte:#x})"
            );
            distinct_valid_opcodes.insert(locked_byte);
        }
    }
    assert_eq!(
        distinct_valid_opcodes.len(),
        159,
        "DRIFT DETECTED: LEVM active Opcode count changed from 159!"
    );
}

// ============================================================================
// PILLAR 2: PROTOCOL CONSTANT & PARAMETER FINGERPRINT LOCK
// ============================================================================

#[test]
fn protocol_constants_and_fingerprint_lock() {
    // Common consensus/block/blob/BAL constants
    assert_eq!(MAX_BLOCK_SIZE, 10_485_760);
    assert_eq!(RLP_BLOCK_SIZE_SAFETY_MARGIN, 2_097_152);
    assert_eq!(MAX_RLP_BLOCK_SIZE, 8_388_608);
    assert_eq!(GAS_PER_BLOB, 1 << 17);
    assert_eq!(MIN_BASE_FEE_PER_BLOB_GAS, 1);
    assert_eq!(BLOB_BASE_COST, 8_192);
    assert_eq!(POST_OSAKA_GAS_LIMIT_CAP, 16_777_216);
    assert_eq!(TX_MAX_GAS_LIMIT_AMSTERDAM, 1 << 24);
    assert_eq!(AMSTERDAM_MAX_CODE_SIZE, 0x10000);
    assert_eq!(TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM, u64::from(u32::MAX));
    assert_eq!(BAL_ITEM_COST, 2_000);
    assert_eq!(GAS_LIMIT_ADJUSTMENT_FACTOR, 1_024);
    assert_eq!(GAS_LIMIT_MINIMUM, 5_000);
    assert_eq!(MAX_BLOB_COUNT, 6);
    assert_eq!(MAX_BLOB_COUNT_ELECTRA, 9);
    assert_eq!(MAX_BLOB_TX_SIZE, 1_048_576);
    assert_eq!(DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD, 90);

    // LEVM gas, stack, code-size, and EIP-7702 authorization/refund constants
    assert_eq!(MAX_CODE_SIZE, 0x6000);
    assert_eq!(INIT_CODE_MAX_SIZE, 49_152);
    assert_eq!(AMSTERDAM_INIT_CODE_MAX_SIZE, 131_072);
    assert_eq!(STACK_LIMIT, 1_024);
    assert_eq!(TX_BASE_COST, 21_000);
    assert_eq!(TX_BASE_COST_AMSTERDAM, 12_000);
    assert_eq!(SYS_CALL_GAS_LIMIT, 30_000_000);
    assert_eq!(SYSTEM_MAX_SSTORES_PER_CALL, 16);
    assert_eq!(MAX_BLOB_COUNT_TX, 6);
    assert_eq!(LAST_AVAILABLE_BLOCK_LIMIT, 256);
    assert_eq!(PER_AUTH_BASE_COST, 7_500);
    assert_eq!(PER_EMPTY_ACCOUNT_COST, 25_000);
    assert_eq!(REFUND_AUTH_PER_EXISTING_ACCOUNT, 12_500);
    // LEVM maintains its own blob gas copies — pin them independently of ethrex-common!
    assert_eq!(LEVM_MIN_BASE_FEE_PER_BLOB_GAS, 1);
    assert_eq!(LEVM_BLOB_GAS_PER_BLOB, 131_072);

    // Critical protocol addresses & cryptographic sentinel hashes
    assert_eq!(
        SYSTEM_ADDRESS,
        H160([
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
        ])
    );
    assert_eq!(
        MAINNET_DEPOSIT_CONTRACT_ADDRESS,
        H160([
            0x00, 0x00, 0x00, 0x00, 0x21, 0x9a, 0xb5, 0x40, 0x35, 0x6c, 0xbb, 0x83, 0x9c, 0xbe,
            0x05, 0x30, 0x3d, 0x77, 0x05, 0xfa,
        ])
    );
    assert_eq!(
        format!("{:#x}", *EMPTY_TRIE_HASH),
        "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"
    );
    assert_eq!(
        format!("{:#x}", *EMPTY_KECCAK_HASH),
        "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
    );
    assert_eq!(
        format!("{:#x}", *DEFAULT_OMMERS_HASH),
        "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347"
    );
    assert_eq!(
        format!("{:#x}", *DEFAULT_REQUESTS_HASH),
        "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(*EMPTY_WITHDRAWALS_HASH, *EMPTY_TRIE_HASH);
    assert_eq!(*EMPTY_BLOCK_ACCESS_LIST_HASH, *DEFAULT_OMMERS_HASH);

    // Standard bytewise FNV-1a known-answer vector ("foobar" -> 0x85944171f73967e8)
    let mut kat = Fnv1a64::new();
    kat.update_bytes(b"foobar");
    assert_eq!(kat.finish(), 0x8594_4171_f739_67e8);

    // Deterministic bytewise FNV-1a protocol fingerprint over the full pinned scalar inventory
    let hash_pairs = |pairs: &[(&str, u64)]| -> u64 {
        let mut h = Fnv1a64::new();
        for &(name, val) in pairs {
            h.update_named_u64(name, val);
        }
        h.finish()
    };
    let live_fingerprint = hash_pairs(&[
        ("MAX_BLOCK_SIZE", MAX_BLOCK_SIZE),
        ("RLP_BLOCK_SIZE_SAFETY_MARGIN", RLP_BLOCK_SIZE_SAFETY_MARGIN),
        ("MAX_RLP_BLOCK_SIZE", MAX_RLP_BLOCK_SIZE),
        ("GAS_PER_BLOB", u64::from(GAS_PER_BLOB)),
        ("MIN_BASE_FEE_PER_BLOB_GAS", MIN_BASE_FEE_PER_BLOB_GAS),
        ("BLOB_BASE_COST", BLOB_BASE_COST),
        ("POST_OSAKA_GAS_LIMIT_CAP", POST_OSAKA_GAS_LIMIT_CAP),
        ("TX_MAX_GAS_LIMIT_AMSTERDAM", TX_MAX_GAS_LIMIT_AMSTERDAM),
        ("AMSTERDAM_MAX_CODE_SIZE", AMSTERDAM_MAX_CODE_SIZE),
        (
            "TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM",
            TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM,
        ),
        ("BAL_ITEM_COST", BAL_ITEM_COST),
        ("GAS_LIMIT_ADJUSTMENT_FACTOR", GAS_LIMIT_ADJUSTMENT_FACTOR),
        ("GAS_LIMIT_MINIMUM", GAS_LIMIT_MINIMUM),
        ("MAX_BLOB_COUNT", MAX_BLOB_COUNT as u64),
        ("MAX_BLOB_COUNT_ELECTRA", MAX_BLOB_COUNT_ELECTRA as u64),
        ("MAX_BLOB_TX_SIZE", MAX_BLOB_TX_SIZE as u64),
        (
            "DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD",
            u64::from(DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD),
        ),
        ("MAX_CODE_SIZE", MAX_CODE_SIZE),
        ("INIT_CODE_MAX_SIZE", INIT_CODE_MAX_SIZE as u64),
        (
            "AMSTERDAM_INIT_CODE_MAX_SIZE",
            AMSTERDAM_INIT_CODE_MAX_SIZE as u64,
        ),
        ("STACK_LIMIT", STACK_LIMIT as u64),
        ("TX_BASE_COST", TX_BASE_COST),
        ("TX_BASE_COST_AMSTERDAM", TX_BASE_COST_AMSTERDAM),
        ("SYS_CALL_GAS_LIMIT", SYS_CALL_GAS_LIMIT),
        ("SYSTEM_MAX_SSTORES_PER_CALL", SYSTEM_MAX_SSTORES_PER_CALL),
        ("MAX_BLOB_COUNT_TX", MAX_BLOB_COUNT_TX as u64),
        ("LAST_AVAILABLE_BLOCK_LIMIT", LAST_AVAILABLE_BLOCK_LIMIT),
        ("PER_AUTH_BASE_COST", PER_AUTH_BASE_COST),
        ("PER_EMPTY_ACCOUNT_COST", PER_EMPTY_ACCOUNT_COST),
        (
            "REFUND_AUTH_PER_EXISTING_ACCOUNT",
            REFUND_AUTH_PER_EXISTING_ACCOUNT,
        ),
        (
            "LEVM_MIN_BASE_FEE_PER_BLOB_GAS",
            LEVM_MIN_BASE_FEE_PER_BLOB_GAS,
        ),
        ("LEVM_BLOB_GAS_PER_BLOB", LEVM_BLOB_GAS_PER_BLOB),
    ]);
    let expected_fingerprint = hash_pairs(&[
        ("MAX_BLOCK_SIZE", 10_485_760),
        ("RLP_BLOCK_SIZE_SAFETY_MARGIN", 2_097_152),
        ("MAX_RLP_BLOCK_SIZE", 8_388_608),
        ("GAS_PER_BLOB", 131_072),
        ("MIN_BASE_FEE_PER_BLOB_GAS", 1),
        ("BLOB_BASE_COST", 8_192),
        ("POST_OSAKA_GAS_LIMIT_CAP", 16_777_216),
        ("TX_MAX_GAS_LIMIT_AMSTERDAM", 16_777_216),
        ("AMSTERDAM_MAX_CODE_SIZE", 65_536),
        ("TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM", 4_294_967_295),
        ("BAL_ITEM_COST", 2_000),
        ("GAS_LIMIT_ADJUSTMENT_FACTOR", 1_024),
        ("GAS_LIMIT_MINIMUM", 5_000),
        ("MAX_BLOB_COUNT", 6),
        ("MAX_BLOB_COUNT_ELECTRA", 9),
        ("MAX_BLOB_TX_SIZE", 1_048_576),
        ("DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD", 90),
        ("MAX_CODE_SIZE", 24_576),
        ("INIT_CODE_MAX_SIZE", 49_152),
        ("AMSTERDAM_INIT_CODE_MAX_SIZE", 131_072),
        ("STACK_LIMIT", 1_024),
        ("TX_BASE_COST", 21_000),
        ("TX_BASE_COST_AMSTERDAM", 12_000),
        ("SYS_CALL_GAS_LIMIT", 30_000_000),
        ("SYSTEM_MAX_SSTORES_PER_CALL", 16),
        ("MAX_BLOB_COUNT_TX", 6),
        ("LAST_AVAILABLE_BLOCK_LIMIT", 256),
        ("PER_AUTH_BASE_COST", 7_500),
        ("PER_EMPTY_ACCOUNT_COST", 25_000),
        ("REFUND_AUTH_PER_EXISTING_ACCOUNT", 12_500),
        ("LEVM_MIN_BASE_FEE_PER_BLOB_GAS", 1),
        ("LEVM_BLOB_GAS_PER_BLOB", 131_072),
    ]);
    assert_eq!(
        live_fingerprint, expected_fingerprint,
        "DRIFT DETECTED: protocol constant fingerprint changed!"
    );
}

// ============================================================================
// PILLAR 3: SYNTAX-AWARE (`syn`), UNIQUE-FUNCTION PROTOCOL-ORDERING ANCHORS
// ============================================================================

/// Assert that every anchor appears in order as a **direct unconditional top-level
/// statement** inside `stmts` (NEVER satisfied by code hidden inside an `if`/`else`,
/// `match`, nested block, `fn` item, or deferred closure!).
fn assert_unconditional_stmts(scope_label: &str, stmts: &[TopLevelStmt], anchors: &[&str]) {
    let mut cursor = 0usize;
    let mut prev_anchor: Option<&str> = None;
    for &anchor in anchors {
        let found = stmts[cursor..]
            .iter()
            .position(|s| s.matches_unconditional_anchor(anchor));
        let Some(rel_idx) = found else {
            let earlier_uncond = stmts[..cursor]
                .iter()
                .any(|s| s.matches_unconditional_anchor(anchor));
            if earlier_uncond {
                panic!(
                    "DRIFT DETECTED (ORDERING VIOLATION) in `{scope_label}`:\n\
                     unconditional statement `{anchor}` appeared BEFORE `{}` instead of strictly after it!",
                    prev_anchor.unwrap_or("<start>")
                );
            } else {
                panic!(
                    "DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR) in `{scope_label}`:\n\
                     expected direct unconditional top-level statement `{anchor}`!"
                );
            }
        };
        cursor += rel_idx + 1;
        prev_anchor = Some(anchor);
    }
}

fn assert_unconditional_if_stmts(
    rel_path: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
    anchors: &[&str],
) {
    let full_path = repo_root().join(rel_path);
    let raw = std::fs::read_to_string(&full_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
    let stmts =
        extract_unique_if_then_stmts(&raw, impl_type, fn_name, cond_path).unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting if-branch stmts in `{rel_path}::{fn_name}`: {e}")
        });
    assert_unconditional_stmts(
        &format!("{rel_path}::{fn_name} [if {}]", cond_path.join(" -> if ")),
        &stmts,
        anchors,
    );
}

enum TopLevelExpectation<'a> {
    DirectIfCond(&'a str),
    DirectStmtPrefix(&'a str),
    DirectStmtExact(&'a str),
    DirectTryCall(&'a str),
    DirectTryMethodCall {
        receiver: &'a str,
        method: &'a str,
        args_exact: Option<&'a [&'a str]>,
        allowed_wrappers: &'a [&'a str],
    },
    DirectTryAwaitCall(&'a str),
    DirectTryAwaitExact(&'a str),
    Unconditional(&'a str),
}

impl<'a> TopLevelExpectation<'a> {
    fn label(&self) -> &'a str {
        match *self {
            Self::DirectIfCond(cond) => cond,
            Self::DirectStmtPrefix(prefix) => prefix,
            Self::DirectStmtExact(exact) => exact,
            Self::DirectTryCall(anchor) => anchor,
            Self::DirectTryMethodCall { method, .. } => method,
            Self::DirectTryAwaitCall(callee) => callee,
            Self::DirectTryAwaitExact(exact) => exact,
            Self::Unconditional(anchor) => anchor,
        }
    }

    fn matches(&self, stmt: &TopLevelStmt) -> bool {
        match *self {
            Self::DirectIfCond(cond) => stmt.matches_direct_if_cond(cond),
            Self::DirectStmtPrefix(prefix) => {
                compact_rust_tokens(&stmt.tokens).starts_with(&compact_rust_tokens(prefix))
            }
            Self::DirectStmtExact(exact) => {
                compact_rust_tokens(&stmt.tokens) == compact_rust_tokens(exact)
            }
            Self::DirectTryCall(anchor) => stmt.matches_direct_try_anchor(anchor),
            Self::DirectTryMethodCall {
                receiver,
                method,
                args_exact,
                allowed_wrappers,
            } => {
                stmt.matches_direct_try_method_call(receiver, method, args_exact, allowed_wrappers)
            }
            Self::DirectTryAwaitCall(callee) => stmt.matches_direct_try_await_call(callee),
            Self::DirectTryAwaitExact(exact) => stmt.matches_direct_try_await_anchor(exact),
            Self::Unconditional(anchor) => stmt.matches_unconditional_anchor(anchor),
        }
    }
}

/// Shared production-facing AST checker for `classify_execution`'s terminal `match result` arms,
/// invoked by BOTH the live drift-guard test AND the negative self-tests!
///
/// Pins the COMPLETE ordered `(pat, guard)` arm list of `match result` so no intervening
/// overlapping guarded arm can ever intercept canonical or invalid-block classification.
fn verify_classify_execution_arms(arms: &[MatchArmInfo]) -> Result<(), String> {
    let expected_signatures: &[(&str, Option<&str>)] = &[
        ("Err(ChainError::ParentNotFound)", None),
        (
            "Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_)))",
            None,
        ),
        (
            "Err(ChainError::EvmError(ethrex_vm::EvmError::DB(error)))",
            None,
        ),
        (
            "Err(error @ (ChainError::InvalidBlock(_) | ChainError::EvmError(_)))",
            Some("reexecuting_canonical_block && error.is_invalid_block()"),
        ),
        ("Err(error)", Some("error.is_invalid_block()")),
        ("Err(ChainError::StoreError(error))", None),
        ("Err(e)", None),
        ("Ok(witness)", None),
    ];
    if arms.len() != expected_signatures.len() {
        return Err(format!(
            "DRIFT DETECTED: `classify_execution` `match result` must have exact {} arms in canonical order, found {}",
            expected_signatures.len(),
            arms.len()
        ));
    }
    for (idx, (&(exp_pat, exp_guard), arm)) in
        expected_signatures.iter().zip(arms.iter()).enumerate()
    {
        let exp_pat_c = compact_rust_tokens(exp_pat);
        let exp_guard_c = exp_guard.map(compact_rust_tokens);
        if arm.pat_compact != exp_pat_c || arm.guard_compact != exp_guard_c {
            return Err(format!(
                "DRIFT DETECTED (ARM ORDER/SIGNATURE MISMATCH at index {idx}): expected `{exp_pat}` (guard={exp_guard:?}), found `{}` (guard={:?})",
                arm.pat_compact, arm.guard_compact
            ));
        }
    }

    let parent_not_found_arm = &arms[0];
    check_ordered_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs::classify_execution [arm ParentNotFound]",
        &parent_not_found_arm.stmts,
        &[
            TopLevelExpectation::Unconditional("syncer.sync_to_head(block_hash);"),
            TopLevelExpectation::Unconditional("Ok(PayloadStatus::syncing())"),
        ],
    )?;
    if !parent_not_found_arm
        .stmts
        .last()
        .is_some_and(|s| s.matches_terminal_expr_anchor("Ok(PayloadStatus::syncing())"))
    {
        return Err(
            "DRIFT DETECTED: ParentNotFound arm terminal expression must be `Ok(PayloadStatus::syncing())`"
                .to_string(),
        );
    }

    let parent_missing_arm = &arms[1];
    check_ordered_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs::classify_execution [arm ParentStateNotFound precedence]",
        &parent_missing_arm.stmts,
        &[
            TopLevelExpectation::DirectIfCond("reexecuting_canonical_block"),
            TopLevelExpectation::DirectIfCond(
                "storage.get_block_header_by_hash(latest_valid_hash)?.is_some()",
            ),
            TopLevelExpectation::Unconditional("syncer.sync_to_head(block_hash);"),
            TopLevelExpectation::Unconditional("Ok(PayloadStatus::syncing())"),
        ],
    )?;
    if !parent_missing_arm
        .stmts
        .last()
        .is_some_and(|s| s.matches_terminal_expr_anchor("Ok(PayloadStatus::syncing())"))
    {
        return Err(
            "DRIFT DETECTED: ParentStateNotFound arm terminal expression must be `Ok(PayloadStatus::syncing())`"
                .to_string(),
        );
    }

    let evm_db_arm = &arms[2];
    if !evm_db_arm
        .stmts
        .last()
        .is_some_and(|s| s.matches_terminal_expr_anchor("Err(RpcErr::Internal(error))"))
    {
        return Err(
            "DRIFT DETECTED: EvmError::DB arm terminal expression must be `Err(RpcErr::Internal(error))`!"
                .to_string(),
        );
    }

    let canon_err_arm = &arms[3];
    if !canon_err_arm.stmts.last().is_some_and(|s| {
        s.matches_terminal_expr_anchor("Ok(PayloadStatus::valid_with_hash(block_hash))")
    }) {
        return Err(
            "DRIFT DETECTED: guarded canonical-reexecution error arm must return `Ok(PayloadStatus::valid_with_hash(block_hash))` as its terminal expression!"
                .to_string(),
        );
    }

    let invalid_arm = &arms[4];
    check_ordered_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs::classify_execution [arm InvalidBlock]",
        &invalid_arm.stmts,
        &[
            TopLevelExpectation::DirectTryAwaitExact(
                "storage.set_latest_valid_ancestor(block_hash, latest_valid_hash).await?;",
            ),
            TopLevelExpectation::DirectTryAwaitExact(
                "storage.add_bad_block(rebuild_bad_block()?).await?;",
            ),
            TopLevelExpectation::DirectStmtExact(
                "let validation_error = match error { ChainError::InvalidBlock(error) => error.to_string(), ChainError::EvmError(error) => error.to_string(), other => other.to_string(), };",
            ),
        ],
    )?;
    if !invalid_arm.stmts.last().is_some_and(|s| {
        s.matches_terminal_expr_anchor(
            "super::fork_choice::invalid_payload_status_with_normalized_ancestor(&storage, latest_valid_hash, validation_error,)",
        )
    }) {
        return Err(
            "DRIFT DETECTED: is_invalid_block arm terminal expression must be `super::fork_choice::invalid_payload_status_with_normalized_ancestor(&storage, latest_valid_hash, validation_error)`!"
                .to_string(),
        );
    }

    let store_err_arm = &arms[5];
    if !store_err_arm
        .stmts
        .last()
        .is_some_and(|s| s.matches_terminal_expr_anchor("Err(RpcErr::Internal(error.to_string()))"))
    {
        return Err(
            "DRIFT DETECTED: StoreError arm terminal expression must be `Err(RpcErr::Internal(error.to_string()))`!"
                .to_string(),
        );
    }

    let other_err_arm = &arms[6];
    if !other_err_arm
        .stmts
        .last()
        .is_some_and(|s| s.matches_terminal_expr_anchor("Err(RpcErr::Internal(e.to_string()))"))
    {
        return Err(
            "DRIFT DETECTED: Err(e) arm terminal expression must be `Err(RpcErr::Internal(e.to_string()))`!"
                .to_string(),
        );
    }

    let ok_arm = &arms[7];
    check_ordered_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs::classify_execution [arm Ok(witness)]",
        &ok_arm.stmts,
        &[TopLevelExpectation::Unconditional(
            "let mut status = PayloadStatus::valid_with_hash(block_hash);",
        )],
    )?;
    if !ok_arm
        .stmts
        .last()
        .is_some_and(|s| s.matches_terminal_expr_anchor("Ok(status)"))
    {
        return Err(
            "DRIFT DETECTED: Ok(witness) arm terminal expression must be `Ok(status)`!".to_string(),
        );
    }
    Ok(())
}

/// Check that a sequence of direct top-level statements (including exact `if <cond>`
/// statement precedence checks!) appears strictly in order without substring matching.
fn check_ordered_top_level_stmts(
    scope_label: &str,
    stmts: &[TopLevelStmt],
    ordered: &[TopLevelExpectation<'_>],
) -> Result<(), String> {
    let mut cursor = 0usize;
    let mut prev_label: Option<&str> = None;
    for exp in ordered {
        let label = exp.label();
        let Some(rel_idx) = stmts[cursor..].iter().position(|s| exp.matches(s)) else {
            let earlier = stmts[..cursor].iter().any(|s| exp.matches(s));
            if earlier {
                return Err(format!(
                    "DRIFT DETECTED (ORDERING VIOLATION) in `{scope_label}`:\n\
                     statement `{label}` appeared BEFORE `{}` instead of strictly after it!",
                    prev_label.unwrap_or("<start>")
                ));
            } else {
                return Err(format!(
                    "DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR) in `{scope_label}`:\n\
                     expected direct top-level statement `{label}`!"
                ));
            }
        };
        cursor += rel_idx + 1;
        prev_label = Some(label);
    }
    Ok(())
}

fn assert_ordered_top_level_stmts(
    scope_label: &str,
    stmts: &[TopLevelStmt],
    ordered: &[TopLevelExpectation<'_>],
) {
    check_ordered_top_level_stmts(scope_label, stmts, ordered).unwrap_or_else(|e| panic!("{e}"));
}

fn assert_unconditional_closure_stmts_in_if(
    rel_path: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
    callee_name: &str,
    anchors: &[&str],
) {
    let full_path = repo_root().join(rel_path);
    let raw = std::fs::read_to_string(&full_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
    let stmts = extract_unique_closure_stmts_in_if(
        &raw,
        impl_type,
        fn_name,
        cond_path,
        callee_name,
    )
    .unwrap_or_else(|e| {
        panic!("DRIFT DETECTED extracting closure in `{rel_path}::{fn_name}` ({callee_name}): {e}")
    });
    assert_unconditional_stmts(
        &format!(
            "{rel_path}::{fn_name} [if {} -> {callee_name}(|...|)]",
            cond_path.join(" -> if ")
        ),
        &stmts,
        anchors,
    );
}

fn assert_unconditional_match_arm_if_stmts(
    rel_path: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    arm: (&str, &str, Option<&str>),
    cond_path: &[&str],
    anchors: &[&str],
) {
    let (scrutinee_exact, pat_exact, guard_exact) = arm;
    let full_path = repo_root().join(rel_path);
    let raw = std::fs::read_to_string(&full_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
    let stmts = extract_unique_match_arm_if_stmts(
        &raw,
        impl_type,
        fn_name,
        scrutinee_exact,
        pat_exact,
        guard_exact,
        cond_path,
    )
    .unwrap_or_else(|e| {
        panic!("DRIFT DETECTED extracting match-arm if-branch in `{rel_path}::{fn_name}`: {e}")
    });
    assert_unconditional_stmts(
        &format!(
            "{rel_path}::{fn_name} [match {scrutinee_exact} -> arm {pat_exact} -> if {}]",
            cond_path.join(" -> if ")
        ),
        &stmts,
        anchors,
    );
}

fn assert_ordered_fn_top_level_stmts(
    rel_path: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    ordered: &[TopLevelExpectation<'_>],
) {
    let full_path = repo_root().join(rel_path);
    let raw = std::fs::read_to_string(&full_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
    let stmts = extract_unique_fn_stmts(&raw, impl_type, fn_name).unwrap_or_else(|e| {
        panic!("DRIFT DETECTED extracting direct stmts in `{rel_path}::{fn_name}`: {e}")
    });
    assert_ordered_top_level_stmts(&format!("{rel_path}::{fn_name}"), &stmts, ordered);
}

fn assert_ordered_if_top_level_stmts(
    rel_path: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
    ordered: &[TopLevelExpectation<'_>],
) {
    let full_path = repo_root().join(rel_path);
    let raw = std::fs::read_to_string(&full_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
    let stmts =
        extract_unique_if_then_stmts(&raw, impl_type, fn_name, cond_path).unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting if-branch stmts in `{rel_path}::{fn_name}`: {e}")
        });
    assert_ordered_top_level_stmts(
        &format!("{rel_path}::{fn_name} [if {}]", cond_path.join(" -> if ")),
        &stmts,
        ordered,
    );
}

#[test]
fn protocol_ordering_anchors_new_payload_persistence_and_reorg() {
    // 1. Live pipeline execution: direct top-level statements enforce unconditional
    //    `validate_state_root` -> direct top-level `!can_extend_state_root` guard ->
    //    `let mut witness = None;` -> exact combinator-free
    //    `let result = self.store_block_arc_with_depth_and_parent_root(...)` ->
    //    `let post_valid_cleanup = PostValidCleanup { ... flat_state_changes: if result.is_ok() { flat_state_changes } else { None } ... };` ->
    //    exact terminal return `Ok((produced_bal, witness, result, deferred_logs, post_valid_cleanup))`!
    {
        let bc_src = std::fs::read_to_string(repo_root().join("crates/blockchain/blockchain.rs"))
            .unwrap_or_else(|e| panic!("read blockchain.rs: {e}"));
        let pipeline_stmts =
            extract_unique_fn_stmts(&bc_src, Some("Blockchain"), "add_block_pipeline_inner")
                .unwrap_or_else(|e| {
                    panic!("DRIFT DETECTED extracting add_block_pipeline_inner: {e}")
                });
        let store_stmt = "let result = self.store_block_arc_with_depth_and_parent_root(sized_block.into_block(), account_updates_list, res, commit_depth, parent_state_root,);";
        let post_valid_stmt = "let post_valid_cleanup = PostValidCleanup { inner: Some(PostValidCleanupInner { teardown: deferred_teardown, flat_state: Arc::clone(&self.flat_state), flat_state_changes: if result.is_ok() { flat_state_changes } else { None }, _fg_guard: None, }), };";
        assert_ordered_top_level_stmts(
            "crates/blockchain/blockchain.rs::add_block_pipeline_inner",
            &pipeline_stmts,
            &[
                TopLevelExpectation::DirectStmtPrefix(
                    "let (res, account_updates_list, accumulated_updates,",
                ),
                TopLevelExpectation::Unconditional(
                    "validate_state_root(&block.header, account_updates_list.state_trie_hash)?;",
                ),
                TopLevelExpectation::DirectIfCond(
                    "!self.storage.can_extend_state_root(parent_state_root)?",
                ),
                TopLevelExpectation::Unconditional("let mut witness = None;"),
                TopLevelExpectation::Unconditional(store_stmt),
                TopLevelExpectation::Unconditional(post_valid_stmt),
            ],
        );
        assert!(
            !fn_has_rebinding_or_assignment_after(
                &bc_src,
                Some("Blockchain"),
                "add_block_pipeline_inner",
                store_stmt,
                "result",
                true,
            )
            .unwrap_or_else(|e| panic!("DRIFT DETECTED checking `result` identity: {e}")),
            "DRIFT DETECTED: `result` was rebound, mutated, or bypassed by early return between `store_block_arc_with_depth_and_parent_root` and terminal return!"
        );
        assert!(
            !fn_has_rebinding_or_assignment_after(
                &bc_src,
                Some("Blockchain"),
                "add_block_pipeline_inner",
                post_valid_stmt,
                "post_valid_cleanup",
                true,
            )
            .unwrap_or_else(|e| {
                panic!("DRIFT DETECTED checking `post_valid_cleanup` identity: {e}")
            }),
            "DRIFT DETECTED: `post_valid_cleanup` was rebound, mutated, or bypassed by early return between construction and terminal return!"
        );
        assert!(
            pipeline_stmts.last().is_some_and(|s| {
                s.matches_terminal_expr_anchor(
                    "Ok((produced_bal, witness, result, deferred_logs, post_valid_cleanup,))",
                )
            }),
            "DRIFT DETECTED: `add_block_pipeline_inner` must return exact terminal `Ok((produced_bal, witness, result, deferred_logs, post_valid_cleanup,))`!"
        );
    }
    assert_unconditional_if_stmts(
        "crates/blockchain/blockchain.rs",
        Some("Blockchain"),
        "add_block_pipeline_inner",
        &["!self.storage.can_extend_state_root(parent_state_root)?"],
        &["return Err(ChainError::ParentStateNotFound);"],
    );
    assert_ordered_fn_top_level_stmts(
        "crates/blockchain/blockchain.rs",
        Some("PostValidCleanup"),
        "finish_inner",
        &[
            TopLevelExpectation::DirectStmtExact(
                "let Some(mut inner) = self.inner.take() else { return; };",
            ),
            TopLevelExpectation::Unconditional("inner.teardown.finish();"),
            TopLevelExpectation::DirectIfCond(
                "let Some(changes) = inner.flat_state_changes.take()",
            ),
        ],
    );
    assert_unconditional_if_stmts(
        "crates/blockchain/blockchain.rs",
        Some("PostValidCleanup"),
        "finish_inner",
        &["let Some(changes) = inner.flat_state_changes.take()"],
        &["inner.flat_state.enqueue_internal(changes);"],
    );
    assert_ordered_fn_top_level_stmts(
        "crates/blockchain/blockchain.rs",
        Some("PostValidCleanup"),
        "finish",
        &[TopLevelExpectation::Unconditional("self.finish_inner();")],
    );
    assert_ordered_fn_top_level_stmts(
        "crates/blockchain/blockchain.rs",
        Some("PostValidCleanup"),
        "drop",
        &[TopLevelExpectation::Unconditional("self.finish_inner();")],
    );

    // 2. store_block_with_depth_and_parent_root & store_block_arc_with_depth_and_parent_root:
    //    BOTH MUST unconditionally validate state root as a direct top-level statement STRICTLY
    //    BEFORE persisting updates, and terminate directly in their storage persistence calls!
    assert_ordered_fn_top_level_stmts(
        "crates/blockchain/blockchain.rs",
        Some("Blockchain"),
        "store_block_with_depth_and_parent_root",
        &[
            TopLevelExpectation::Unconditional(
                "validate_state_root(&block.header, account_updates_list.state_trie_hash)?;",
            ),
            TopLevelExpectation::DirectStmtPrefix("match parent_state_root {"),
        ],
    );
    {
        let bc_src = std::fs::read_to_string(repo_root().join("crates/blockchain/blockchain.rs"))
            .unwrap_or_else(|e| panic!("read blockchain.rs: {e}"));
        let arms = extract_unique_terminal_match_by_scrutinee(
            &bc_src,
            Some("Blockchain"),
            "store_block_with_depth_and_parent_root",
            "parent_state_root",
            &["map_err"],
        )
        .unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting terminal match parent_state_root: {e}")
        });
        assert_eq!(
            arms.len(),
            2,
            "DRIFT DETECTED: `match parent_state_root` must have exactly 2 arms (`Some(root)` and `None`), found {}",
            arms.len()
        );
        assert_eq!(arms[0].pat_compact, "Some(root)");
        assert!(arms[0].guard_compact.is_none());
        assert!(
            arms[0].stmts.len() == 1
                && arms[0].stmts[0].matches_terminal_expr_anchor(
                    "self.storage.store_block_updates_with_parent_state_root(update_batch, root)"
                ),
            "DRIFT DETECTED: `Some(root)` arm in `store_block_with_depth_and_parent_root` must return `self.storage.store_block_updates_with_parent_state_root(update_batch, root)` directly as its sole terminal expression!"
        );
        assert_eq!(arms[1].pat_compact, "None");
        assert!(arms[1].guard_compact.is_none());
        assert!(
            arms[1].stmts.len() == 1
                && arms[1].stmts[0]
                    .matches_terminal_expr_anchor("self.storage.store_block_updates(update_batch)"),
            "DRIFT DETECTED: `None` arm in `store_block_with_depth_and_parent_root` must return `self.storage.store_block_updates(update_batch)` directly as its sole terminal expression!"
        );
        let arc_stmts = extract_unique_fn_stmts(
            &bc_src,
            Some("Blockchain"),
            "store_block_arc_with_depth_and_parent_root",
        )
        .unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting store_block_arc_with_depth_and_parent_root: {e}")
        });
        assert_ordered_top_level_stmts(
            "crates/blockchain/blockchain.rs::store_block_arc_with_depth_and_parent_root",
            &arc_stmts,
            &[TopLevelExpectation::Unconditional(
                "validate_state_root(&block.header, account_updates_list.state_trie_hash)?;",
            )],
        );
        assert!(
            arc_stmts.last().is_some_and(|s| {
                s.matches_terminal_expr_anchor(
                    "self.storage.store_single_block_updates_arc_with_parent_state_root(block, execution_result.receipts, account_updates_list.state_updates, account_updates_list.storage_updates, account_updates_list.wiped_storages, account_updates_list.code_updates, commit_depth, parent_state_root,).map_err(|e| e.into())",
                )
            }),
            "DRIFT DETECTED: `store_block_arc_with_depth_and_parent_root` must terminate directly in `self.storage.store_single_block_updates_arc_with_parent_state_root(...).map_err(|e| e.into())`!"
        );
    }

    // 3. Store::apply_updates_inner (!wait_for_flush live newPayload path) + delegation locks
    //    from Store::apply_updates & Store::store_single_block_updates_arc_with_parent_state_root:
    //    ALL critical stages verified as DIRECT TOP-LEVEL STATEMENTS (catching conditional
    //    wrapping of `take_last_flush_error` or `pending_trie_roots.register`!), with
    //    `pending_trie_roots.register` strictly BEFORE `mutate_block_buffer` insert and
    //    unconditional rollbacks inside both error branches!
    {
        let store_src = std::fs::read_to_string(repo_root().join("crates/storage/store.rs"))
            .unwrap_or_else(|e| panic!("read store.rs: {e}"));
        let single_arc_stmts = extract_unique_fn_stmts(
            &store_src,
            Some("Store"),
            "store_single_block_updates_arc_with_parent_state_root",
        )
        .unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting store_single_block_updates_arc_with_parent_state_root: {e}")
        });
        assert!(
            single_arc_stmts.last().is_some_and(|s| {
                s.matches_terminal_expr_anchor(
                    "self.apply_updates_inner(parent_state_root, last_state_root, last_block_number, last_block_hash, account_updates, storage_updates, wiped_storages, vec![(block, receipts)], code_updates, commit_depth, false,)",
                )
            }),
            "DRIFT DETECTED: `Store::store_single_block_updates_arc_with_parent_state_root` must delegate directly to `self.apply_updates_inner(..., false)`!"
        );
        let apply_stmts = extract_unique_fn_stmts(&store_src, Some("Store"), "apply_updates")
            .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting Store::apply_updates: {e}"));
        assert!(
            apply_stmts.last().is_some_and(|s| {
                s.matches_terminal_expr_anchor(
                    "self.apply_updates_inner(parent_state_root, last_state_root, last_block_number, last_block_hash, account_updates, storage_updates, wiped_storages, blocks_with_receipts, code_updates, commit_depth, wait_for_flush,)",
                )
            }),
            "DRIFT DETECTED: `Store::apply_updates` must delegate directly to `self.apply_updates_inner(..., wait_for_flush)`!"
        );
    }
    assert_ordered_if_top_level_stmts(
        "crates/storage/store.rs",
        Some("Store"),
        "apply_updates_inner",
        &["!wait_for_flush"],
        &[
            TopLevelExpectation::Unconditional("take_last_flush_error(&self.last_flush_error)?;"),
            TopLevelExpectation::Unconditional("let persist_guard = self.persist_tx.lock("),
            TopLevelExpectation::Unconditional(
                "self.pending_trie_roots.register(last_state_root)?;",
            ),
            TopLevelExpectation::DirectIfCond(
                "let Err(e) = mutate_block_buffer(&self.block_data_buffer, |b| { let mut codes = Some(code_updates); for (block, receipts) in blocks_with_receipts { if let Some(entry) = b.insert(block, receipts, codes.take().unwrap_or_default()) { staged_entries.push(entry); } } })",
            ),
            TopLevelExpectation::DirectIfCond("let Err(e) = tx.send(PersistMessage::Block(job))"),
            TopLevelExpectation::Unconditional("return Ok(());"),
        ],
    );
    assert_unconditional_if_stmts(
        "crates/storage/store.rs",
        Some("Store"),
        "apply_updates_inner",
        &[
            "!wait_for_flush",
            "let Err(e) = mutate_block_buffer(&self.block_data_buffer, |b| { let mut codes = Some(code_updates); for (block, receipts) in blocks_with_receipts { if let Some(entry) = b.insert(block, receipts, codes.take().unwrap_or_default()) { staged_entries.push(entry); } } })",
        ],
        &[
            "self.pending_trie_roots.clear(last_state_root);",
            "return Err(e);",
        ],
    );
    assert_unconditional_if_stmts(
        "crates/storage/store.rs",
        Some("Store"),
        "apply_updates_inner",
        &[
            "!wait_for_flush",
            "let Err(e) = tx.send(PersistMessage::Block(job))",
        ],
        &[
            "self.pending_trie_roots.clear(last_state_root);",
            "return Err(",
        ],
    );
    // Also inspect the ACTUAL closure body passed to `mutate_block_buffer` inside the
    // returned-job rollback arm so hiding `b.rollback_staged(&returned_job.staged_entries)`
    // inside a conditional is caught!
    assert_unconditional_closure_stmts_in_if(
        "crates/storage/store.rs",
        Some("Store"),
        "apply_updates_inner",
        &[
            "!wait_for_flush",
            "let Err(e) = tx.send(PersistMessage::Block(job))",
            "let PersistMessage::Block(returned_job) = e.0",
        ],
        "mutate_block_buffer",
        &["b.rollback_staged(&returned_job.staged_entries);"],
    );

    // 4. Persist worker side (`Store::from_backend_inner_with_options`): AST-structural lock
    //    on the unique spawned persist-worker loop's `Ok(PersistMessage::Block(bp))` arm —
    //    `apply_trie_phase1` strictly BEFORE `let flushed = flush_block_data(...)` whose chained
    //    `.and_then(|_| { ... })` closure unconditionally invokes `commit_trie_if_due(...)`!
    {
        let store_src = std::fs::read_to_string(repo_root().join("crates/storage/store.rs"))
            .unwrap_or_else(|e| panic!("read store.rs: {e}"));
        let (arm_stmts, and_then_chains) = extract_unique_spawn_loop_match_arm_with_chain(
            &store_src,
            Some("Store"),
            "from_backend_inner_with_options",
            "rx.recv()",
            "Ok(PersistMessage::Block(bp))",
            Some("flushed"),
        )
        .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting persist worker loop: {e}"));
        assert_ordered_top_level_stmts(
            "crates/storage/store.rs::from_backend_inner_with_options [PersistMessage::Block]",
            &arm_stmts,
            &[
                TopLevelExpectation::DirectStmtPrefix(
                    "let needs_durable_stash_clear = match apply_trie_phase1(",
                ),
                TopLevelExpectation::DirectStmtPrefix(
                    "let defer_for_packed_group = persist_backend.is_inline_merkle_v2()",
                ),
                TopLevelExpectation::Unconditional(
                    "let flushed = flush_block_data_or_defer(defer_for_packed_group,",
                ),
            ],
        );
        let defer_stmt = arm_stmts
            .iter()
            .find(|s| s.tokens.starts_with("let defer_for_packed_group ="))
            .expect("defer_for_packed_group stmt verified above");
        let defer_compact: String = defer_stmt
            .tokens
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            defer_compact.contains("persist_backend.is_inline_merkle_v2()")
                && defer_compact.contains("bp.ack.is_none()")
                && defer_compact.contains("!needs_durable_stash_clear"),
            "DRIFT DETECTED: `defer_for_packed_group` must remain gated on `is_inline_merkle_v2()`, `bp.ack.is_none()`, and `!needs_durable_stash_clear`!"
        );
        let helper_stmts = extract_unique_fn_stmts(&store_src, None, "flush_block_data_or_defer")
            .unwrap_or_else(|e| {
                panic!("DRIFT DETECTED extracting `flush_block_data_or_defer`: {e}")
            });
        let helper_s0: String = helper_stmts
            .first()
            .map(|s| s.tokens.chars().filter(|c| !c.is_whitespace()).collect())
            .unwrap_or_default();
        assert!(
            helper_stmts.len() == 2
                && helper_s0 == "ifdefer_for_packed_group{returnOk(());}"
                && helper_stmts[1].matches_terminal_direct_call("flush_block_data"),
            "DRIFT DETECTED: `flush_block_data_or_defer` must consist solely of `if defer_for_packed_group {{ return Ok(()); }}` followed by a direct `flush_block_data(...)` call!"
        );
        let commit_closure = and_then_chains.last().unwrap_or_else(|| {
            panic!(
                "DRIFT DETECTED: `let flushed = flush_block_data(...)` missing `.and_then` chain!"
            )
        });
        assert!(
            commit_closure.len() == 2
                && commit_closure[0]
                    .tokens
                    .starts_with("let effective_commit_depth =")
                && commit_closure[1].matches_terminal_direct_call("commit_trie_if_due"),
            "DRIFT DETECTED: final `.and_then` closure of `let flushed = flush_block_data(...)` must compute `effective_commit_depth` and terminate in a direct `commit_trie_if_due(...)` call with no preceding returns or trailing combinators!"
        );
        let (ack_branch, err_branch) = extract_unique_spawn_loop_arm_if_else_stmts(
            &store_src,
            Some("Store"),
            "from_backend_inner_with_options",
            "rx.recv()",
            "Ok(PersistMessage::Block(bp))",
            "let Some(ack) = bp.ack",
            "let Err(err) = flushed",
        )
        .unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting `flushed` disposition in PersistMessage::Block: {e}")
        });
        assert_unconditional_stmts(
            "crates/storage/store.rs::from_backend_inner_with_options [if let Some(ack) = bp.ack]",
            &ack_branch,
            &[
                "let prior = take_last_flush_error(&persist_last_flush_error);",
                "let _ = ack.send(prior.and(flushed));",
            ],
        );
        assert_unconditional_stmts(
            "crates/storage/store.rs::from_backend_inner_with_options [else if let Err(err) = flushed]",
            &err_branch,
            &["record_flush_error(&persist_last_flush_error, err);"],
        );
    }

    // 5. block_executor OS thread: AST-structural lock on the unique `"block_executor"`
    //    Builder::spawn loop — MUST finish `add_block_pipeline_from_payload_with_deferred_cleanup`
    //    strictly BEFORE sending result on `notify`, and MUST run `cleanup.finish()` strictly
    //    AFTER `notify.send(result)` and BEFORE prewarmer trigger / next block dequeue!
    {
        let rpc_src = std::fs::read_to_string(repo_root().join("crates/networking/rpc/rpc.rs"))
            .unwrap_or_else(|e| panic!("read rpc.rs: {e}"));
        let loop_stmts = extract_unique_builder_spawn_loop_stmts(
            &rpc_src,
            None,
            "start_block_executor_inner",
            "block_executor",
        )
        .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting block_executor loop: {e}"));
        assert_ordered_top_level_stmts(
            "crates/networking/rpc/rpc.rs::start_block_executor_inner [block_executor loop]",
            &loop_stmts,
            &[
                TopLevelExpectation::Unconditional(
                    "let (result, deferred_logs, post_valid_cleanup) = blockchain.add_block_pipeline_from_payload_with_deferred_cleanup(",
                ),
                TopLevelExpectation::Unconditional(
                    "let _ = notify.send(result).inspect_err(|_| tracing::error!(\"failed to notify caller\"));",
                ),
                TopLevelExpectation::DirectStmtExact(
                    "if let Some(cleanup) = post_valid_cleanup { cleanup.finish(); }",
                ),
            ],
        );
    }

    // 5b. Node shutdown: the mempool prewarmer reads the database on a thread nothing else joins,
    //     so it MUST be stopped before anything is awaited and the store flushed only once it has
    //     exited. The execution witness builds, on a thread of their own too, also write to it, so
    //     the flush MUST wait for them as well.
    assert_ordered_fn_top_level_stmts(
        "cmd/ethrex/ethrex.rs",
        None,
        "server_shutdown",
        &[
            TopLevelExpectation::Unconditional("authrpc_shutdown.begin_prewarm_shutdown();"),
            TopLevelExpectation::Unconditional("blockchain.begin_payload_build_shutdown().await;"),
            TopLevelExpectation::DirectStmtPrefix(
                "let (payload_drained, snap_drained, warm_start_drained, prewarm_drained, witness_drained) = tokio::join!(",
            ),
            TopLevelExpectation::DirectStmtPrefix(
                "let store_shutdown_ok = if authrpc_drained && payload_drained && snap_drained && prewarm_drained && witness_drained {",
            ),
        ],
    );

    // 6. Engine API try_execute_payload: AST-structural lock on direct top-level statements,
    //    branches, `join_or_start_with_receiving` closure, and `Role::Leader` async spawn!
    assert_ordered_fn_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &[
            TopLevelExpectation::DirectIfCond("context.blockchain.is_reorg_in_progress()"),
            TopLevelExpectation::DirectIfCond(
                "let Some(known_header) = claimed_header.into_header(block_hash, storage)?",
            ),
            TopLevelExpectation::DirectIfCond("parent_missing_state"),
            TopLevelExpectation::Unconditional(
                "let joined = in_flight_payloads.join_or_start_with_receiving(",
            ),
            TopLevelExpectation::DirectStmtPrefix("let outcome = match joined {"),
        ],
    );
    assert_unconditional_if_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &["context.blockchain.is_reorg_in_progress()"],
        &["return Ok(PayloadStatus::syncing());"],
    );
    {
        let payload_src =
            std::fs::read_to_string(repo_root().join("crates/networking/rpc/engine/payload.rs"))
                .unwrap_or_else(|e| panic!("read payload.rs: {e}"));
        let known_cond =
            "let Some(known_header) = claimed_header.into_header(block_hash, storage)?";
        let stmt_is_canon = "let is_canonical = storage.get_canonical_block_hash_sync(block_number)? == Some(block_hash);";
        let stmt_state_mat = "let state_materialized = measure_trie_wait(&mut || { storage.has_state_root(known_header.state_root).map_err(Into::into) })?;";
        let stmt_block_val = "let block_validated = storage.is_block_validated_async(block_number, block_hash, known_header.state_root).await?;";
        let stmt_parent_reach = "let parent_reachable = match storage.get_block_header_by_hash(block.header.parent_hash)? { Some(parent) => { measure_trie_wait(&mut || { storage.can_extend_state_root(parent.state_root).map_err(Into::into) })? && storage.is_block_validated_async(parent.number, block.header.parent_hash, parent.state_root,).await? } None => false, };";
        assert_ordered_if_top_level_stmts(
            "crates/networking/rpc/engine/payload.rs",
            None,
            "try_execute_payload",
            &[known_cond],
            &[
                TopLevelExpectation::Unconditional(stmt_is_canon),
                TopLevelExpectation::Unconditional(stmt_state_mat),
                TopLevelExpectation::Unconditional(stmt_block_val),
                TopLevelExpectation::DirectIfCond("state_materialized && block_validated"),
                TopLevelExpectation::DirectStmtExact(stmt_parent_reach),
                TopLevelExpectation::DirectIfCond("!parent_reachable"),
            ],
        );
        for (start_stmt, ident) in [
            (stmt_is_canon, "is_canonical"),
            (stmt_state_mat, "state_materialized"),
            (stmt_block_val, "block_validated"),
            (stmt_parent_reach, "parent_reachable"),
        ] {
            assert!(
                !if_branch_has_rebinding_or_assignment_after(
                    &payload_src,
                    None,
                    "try_execute_payload",
                    &[known_cond],
                    start_stmt,
                    ident,
                    false,
                )
                .unwrap_or_else(|e| panic!("DRIFT DETECTED checking `{ident}` identity: {e}")),
                "DRIFT DETECTED: `{ident}` was shadowed or mutated inside `if let Some(known_header)`!"
            );
        }
    }
    assert_unconditional_if_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &[
            "let Some(known_header) = claimed_header.into_header(block_hash, storage)?",
            "state_materialized && block_validated",
        ],
        &[
            "drop(receiving);",
            "return payload_status_for_existing_block(&block, &context.storage, &context.blockchain, make_witness,).await;",
        ],
    );
    assert_ordered_if_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &[
            "let Some(known_header) = claimed_header.into_header(block_hash, storage)?",
            "!parent_reachable",
        ],
        &[
            TopLevelExpectation::DirectIfCond("is_canonical"),
            TopLevelExpectation::DirectIfCond(
                "storage.get_block_body_by_hash(block_hash).await?.is_none() || !storage.is_block_stashed_accepted_async(block_hash).await?",
            ),
            TopLevelExpectation::Unconditional(
                "return not_executed_payload_status(storage, parent_hash).await;",
            ),
        ],
    );
    assert_unconditional_if_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &[
            "let Some(known_header) = claimed_header.into_header(block_hash, storage)?",
            "!parent_reachable",
            "is_canonical",
        ],
        &[
            "drop(receiving);",
            "return payload_status_for_existing_block(&block, &context.storage, &context.blockchain, make_witness,).await;",
        ],
    );
    assert_ordered_if_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &[
            "let Some(known_header) = claimed_header.into_header(block_hash, storage)?",
            "!parent_reachable",
            "storage.get_block_body_by_hash(block_hash).await?.is_none() || !storage.is_block_stashed_accepted_async(block_hash).await?",
        ],
        &[TopLevelExpectation::DirectTryAwaitCall(
            "stash_accepted_block",
        )],
    );
    assert_ordered_if_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "try_execute_payload",
        &["parent_missing_state"],
        &[
            TopLevelExpectation::DirectTryAwaitCall("stash_accepted_block"),
            TopLevelExpectation::Unconditional(
                "return not_executed_payload_status(storage, block_parent_hash).await;",
            ),
        ],
    );
    {
        let payload_src =
            std::fs::read_to_string(repo_root().join("crates/networking/rpc/engine/payload.rs"))
                .unwrap_or_else(|e| panic!("read payload.rs: {e}"));
        let join_closure = extract_unique_fn_method_closure_stmts(
            &payload_src,
            None,
            "try_execute_payload",
            "join_or_start_with_receiving",
        )
        .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting join_or_start_with_receiving: {e}"));
        assert_unconditional_stmts(
            "crates/networking/rpc/engine/payload.rs::try_execute_payload [join_or_start_with_receiving]",
            &join_closure,
            &["let (execution_result, enqueued_at) = enqueue_block("],
        );
        let leader_pat = "Ok(Role::Leader { outcome, completion, enqueued: (classifier_token, force_cancel, execution_result, enqueued_at), })";
        let leader_arm = extract_unique_match_arm_stmts(
            &payload_src,
            None,
            "try_execute_payload",
            "joined",
            leader_pat,
            None,
        )
        .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting Role::Leader arm: {e}"));
        assert_ordered_top_level_stmts(
            "crates/networking/rpc/engine/payload.rs::try_execute_payload [Role::Leader]",
            &leader_arm,
            &[
                TopLevelExpectation::DirectStmtPrefix("let mut guard = LeaderClassifierGuard {"),
                TopLevelExpectation::DirectStmtPrefix("let awaited_result = {"),
                TopLevelExpectation::Unconditional(
                    "let state = guard.state.take().expect(\"guard still armed\");",
                ),
                TopLevelExpectation::DirectStmtPrefix("let Some(result) = awaited_result else {"),
                TopLevelExpectation::DirectIfCond("state.force_cancel.is_cancelled()"),
                TopLevelExpectation::DirectIfCond("!make_witness && matches!(&result, Ok(None))"),
                TopLevelExpectation::DirectStmtPrefix("tokio::spawn(async move {"),
            ],
        );
        assert_unconditional_match_arm_if_stmts(
            "crates/networking/rpc/engine/payload.rs",
            None,
            "try_execute_payload",
            ("joined", leader_pat, None),
            &["!make_witness && matches!(&result, Ok(None))"],
            &[
                "let status = PayloadStatus::valid_with_hash(block_hash);",
                "state.completion.publish(Ok(status.clone()));",
                "return Ok(status);",
            ],
        );
        let leader_async = extract_unique_match_arm_async_spawn_stmts(
            &payload_src,
            None,
            "try_execute_payload",
            "joined",
            leader_pat,
            "tokio::spawn",
        )
        .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting Role::Leader tokio::spawn: {e}"));
        assert_ordered_top_level_stmts(
            "crates/networking/rpc/engine/payload.rs::try_execute_payload [Role::Leader tokio::spawn]",
            &leader_async,
            &[
                TopLevelExpectation::Unconditional("let _classifier_token = classifier_token;"),
                TopLevelExpectation::Unconditional(
                    "completion.publish(classify_execution(execution, result).await);",
                ),
            ],
        );
    }
    assert_unconditional_if_stmts(
        "crates/networking/rpc/engine/payload.rs",
        Some("LeaderClassifierGuard"),
        "drop",
        &["let Some(state) = self.state.take()"],
        &["self.runtime.spawn(run_detached_classifier(state));"],
    );
    assert_ordered_fn_top_level_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "run_detached_classifier",
        &[
            TopLevelExpectation::DirectStmtPrefix("let result = tokio::select!"),
            TopLevelExpectation::DirectIfCond("force_cancel.is_cancelled()"),
            TopLevelExpectation::Unconditional(
                "completion.publish(classify_execution(execution, result).await);",
            ),
        ],
    );

    // 7. Engine API classify_execution: inspect the TERMINAL returned `match result` node so
    //    enclosing return propagation, arm ordering precedence (guarded canonical-reexecution arm
    //    MUST precede both `InvalidBlock` and `EvmError` arms!), exact argument order, and
    //    combinator-free terminal return expressions are ALL enforced via the shared checker!
    {
        let payload_src =
            std::fs::read_to_string(repo_root().join("crates/networking/rpc/engine/payload.rs"))
                .unwrap_or_else(|e| panic!("read payload.rs: {e}"));
        let arms = extract_unique_terminal_match_by_scrutinee(
            &payload_src,
            None,
            "classify_execution",
            "result",
            &[],
        )
        .unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting terminal `match result` in classify_execution: {e}")
        });
        verify_classify_execution_arms(&arms).unwrap_or_else(|e| panic!("{e}"));

        // Lock delegated classification semantics in `ChainError::is_invalid_block()` &
        // `EvmError::is_local_failure()` so local node/DB failures can NEVER silently become
        // `INVALID` even while the 7-arm match syntax stays unchanged!
        use ethrex_blockchain::error::{ChainError, InvalidBlockError};
        use ethrex_storage::error::StoreError;
        use ethrex_vm::EvmError;
        assert!(
            ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch).is_invalid_block(),
            "StateRootMismatch MUST classify as invalid block"
        );
        assert!(
            ChainError::InvalidTransaction("bad nonce".to_string()).is_invalid_block(),
            "InvalidTransaction MUST classify as invalid block"
        );
        assert!(
            !ChainError::StoreError(StoreError::Custom("io".to_string())).is_invalid_block(),
            "StoreError MUST NOT classify as invalid block"
        );
        assert!(
            !ChainError::EvmError(EvmError::DB("io".to_string())).is_invalid_block(),
            "EvmError::DB MUST be a local failure, NEVER invalid block"
        );
        assert!(
            !ChainError::EvmError(EvmError::Internal("panic".to_string())).is_invalid_block(),
            "EvmError::Internal MUST be a local failure, NEVER invalid block"
        );
        assert!(
            !ChainError::EvmError(EvmError::MissingState("missing".to_string())).is_invalid_block(),
            "EvmError::MissingState MUST be a local failure, NEVER invalid block"
        );
        assert!(
            !ChainError::EvmError(EvmError::InvalidEVM("cfg".to_string())).is_invalid_block(),
            "EvmError::InvalidEVM MUST be a local failure, NEVER invalid block"
        );
        assert!(
            EvmError::DB("io".to_string()).is_local_failure()
                && EvmError::Internal("x".to_string()).is_local_failure()
                && EvmError::MissingState("x".to_string()).is_local_failure()
                && EvmError::InvalidEVM("x".to_string()).is_local_failure(),
            "EvmError local node failure predicates drifted!"
        );
        // Positive protocol-invalid EVM variants (100% of remaining EvmError variants!) MUST NOT
        // classify as local failures and MUST classify as invalid blocks!
        for protocol_err in [
            EvmError::Transaction("bad tx".to_string()),
            EvmError::Header("bad header".to_string()),
            EvmError::Precompile("bad precompile".to_string()),
            EvmError::Custom("bad custom".to_string()),
            EvmError::InvalidDepositRequest,
            EvmError::SystemContractCallFailed("bad sys".to_string()),
        ] {
            assert!(
                !protocol_err.is_local_failure(),
                "protocol EVM error {protocol_err:?} MUST NOT be a local failure"
            );
            assert!(
                ChainError::EvmError(protocol_err).is_invalid_block(),
                "protocol EVM error MUST classify as invalid block"
            );
        }
    }
    // Lock `not_executed_payload_status` as an EXACT single-statement body (zero earlier
    // conditional returns or bypass statements permitted!) verifying durable-head comparison
    // and SYNCING vs ACCEPTED decision!
    {
        let payload_src =
            std::fs::read_to_string(repo_root().join("crates/networking/rpc/engine/payload.rs"))
                .unwrap_or_else(|e| panic!("read payload.rs: {e}"));
        let stmts = extract_unique_fn_stmts(&payload_src, None, "not_executed_payload_status")
            .unwrap_or_else(|e| {
                panic!("DRIFT DETECTED extracting not_executed_payload_status: {e}")
            });
        assert_eq!(
            stmts.len(),
            1,
            "DRIFT DETECTED: `not_executed_payload_status` must remain a single-statement body with zero earlier bypass statements (found {} statements)",
            stmts.len()
        );
        assert_ordered_top_level_stmts(
            "crates/networking/rpc/engine/payload.rs::not_executed_payload_status",
            &stmts,
            &[TopLevelExpectation::DirectStmtExact(
                "Ok(if storage.durable_canonical_head_hash().await? == Some(parent_hash) { PayloadStatus::syncing() } else { PayloadStatus::accepted() },)",
            )],
        );
    }
    assert_unconditional_match_arm_if_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "classify_execution",
        (
            "result",
            "Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_)))",
            None,
        ),
        &["reexecuting_canonical_block"],
        &["return Ok(PayloadStatus::valid_with_hash(block_hash));"],
    );
    assert_unconditional_match_arm_if_stmts(
        "crates/networking/rpc/engine/payload.rs",
        None,
        "classify_execution",
        (
            "result",
            "Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_)))",
            None,
        ),
        &["storage.get_block_header_by_hash(latest_valid_hash)?.is_some()"],
        &[
            "storage.stash_accepted_block(rebuild_bad_block()?).await?;",
            "return not_executed_payload_status(&storage, latest_valid_hash).await;",
        ],
    );

    // 8. Deep-reorg apply path: DIRECT TOP-LEVEL STATEMENTS enforce full lifecycle ordering —
    //    ReorgGuard -> FCU lock -> error-propagating overlay install (`?`) -> clear FlatStateCache ->
    //    arm AbortReorgGuard -> unique direct top-level ERROR-PROPAGATING `std::thread::scope(...)?;`
    //    (whose terminal expression spawns a closure whose terminal expression is
    //    `run_reorg_replay(..., false)` with transparent-only propagation!) ->
    //    direct top-level `if let Err(err) = store.forkchoice_update_locked_with_marker(..., Some(reorg_marker),).await`
    //    (with unconditional `return Err(err.into());`) -> `abort_guard.disarm()`!
    let marker_fcu_cond = "let Err(err) = store.forkchoice_update_locked_with_marker_and_callback(fcu_guard, new_canonical_blocks, head.number, head_hash, safe_res.map(|h| h.number), finalized_res.map(|h| h.number), Some(reorg_marker), Some(on_commit_finished), Some(quiesce_guard),).await";
    assert_ordered_fn_top_level_stmts(
        "crates/blockchain/fork_choice.rs",
        None,
        "reorg_apply_deep",
        &[
            TopLevelExpectation::DirectStmtPrefix(
                "let Some(_reorg_guard) = blockchain.enter_reorg() else {",
            ),
            TopLevelExpectation::DirectStmtPrefix("let fcu_guard = match preacquired_fcu_guard"),
            TopLevelExpectation::Unconditional(
                "let quiesce_guard = store.quiesce_safe_commits_for_reorg(&fcu_guard).await?;",
            ),
            TopLevelExpectation::DirectTryMethodCall {
                receiver: "store",
                method: "install_overlay_for_reorg_at_current_edge",
                args_exact: Some(&["edge", "to_block", "&canonical_hashes"]),
                allowed_wrappers: &["map_err", "inspect_err"],
            },
            TopLevelExpectation::Unconditional("blockchain.clear_flat_state_cache();"),
            TopLevelExpectation::Unconditional(
                "let mut abort_guard = AbortReorgGuard::new(store, blockchain, replayed.clone(), undo_error);",
            ),
            TopLevelExpectation::DirectTryCall("std::thread::scope("),
            TopLevelExpectation::Unconditional("abort_guard.disarm();"),
            TopLevelExpectation::DirectIfCond(marker_fcu_cond),
        ],
    );
    assert_unconditional_if_stmts(
        "crates/blockchain/fork_choice.rs",
        None,
        "reorg_apply_deep",
        &[marker_fcu_cond],
        &["return Err(err.into());"],
    );
    {
        let fc_src = std::fs::read_to_string(repo_root().join("crates/blockchain/fork_choice.rs"))
            .unwrap_or_else(|e| panic!("read fork_choice.rs: {e}"));
        let replay_stmts = extract_unique_fn_scoped_spawn_stmts(
            &fc_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .unwrap_or_else(|e| {
            panic!(
                "DRIFT DETECTED extracting post-abort_guard scoped replay in reorg_apply_deep: {e}"
            )
        });
        assert!(
            replay_stmts.len() == 1
                && replay_stmts[0].matches_terminal_expr_anchor(
                    "run_reorg_replay(&handle, blockchain, store, replay_iter)",
                ),
            "DRIFT DETECTED: spawned replay closure in `reorg_apply_deep` must be a single `run_reorg_replay(&handle, blockchain, store, replay_iter)` expression with no preceding early returns!"
        );
    }
}

#[test]
fn sanitizer_and_tla_parser_self_tests() {
    // 1. syn-based extractor handles lifetimes, labels, `[u8; 2]`, raw strings,
    //    unique impl_type scoping, AND rejects ambiguous duplicate definitions!
    let tricky_src = r##"
        struct Foo;
        impl Foo {
            fn demo<'a, 'b>(_x: &'a str, _y: &'b str) -> [u8; 2] {
                // validate_state_root();
                /* nested /* { } */ store_block(); */
                let _s = "real_step_two()";
                let _r = r#"/* not a comment */ { } real_step_two();"#;
                let _c = '}';
                'outer: loop {
                    real_step_one();
                    break 'outer;
                }
                real_step_two();
                [1, 2]
            }
        }
    "##;
    let body = extract_unique_fn_tokens(tricky_src, Some("Foo"), "demo")
        .unwrap_or_else(|e| panic!("extract_unique_fn_tokens failed: {e}"));
    let compact = compact_rust_tokens(&body);
    assert!(!compact.contains("validate_state_root"));
    assert!(!compact.contains("store_block"));
    assert!(extract_unique_fn_tokens(tricky_src, Some("Bar"), "demo").is_err());

    let dup_src = "fn dup() {} mod m { fn dup() {} }";
    assert!(
        extract_unique_fn_tokens(dup_src, None, "dup").is_err(),
        "extract_unique_fn_tokens must fail closed on duplicate function names!"
    );

    // 2. AST has_active_test_fn rejects #[ignore], #[should_panic], #[cfg(any())], and cfg_attr!
    assert!(
        has_active_test_fn("#[test]\nfn ok_test() {}", "ok_test")
            .unwrap_or_else(|e| panic!("parse failed: {e}"))
    );
    assert!(
        !has_active_test_fn(
            "#[ignore]\n#[test]\nfn ignored_before() {}",
            "ignored_before"
        )
        .unwrap_or_else(|e| panic!("parse failed: {e}"))
    );
    assert!(
        !has_active_test_fn(
            "#[test]\n#[ignore = \"reason\"]\nfn ignored_after() {}",
            "ignored_after"
        )
        .unwrap_or_else(|e| panic!("parse failed: {e}"))
    );
    assert!(
        !has_active_test_fn(
            "#[test]\n#[cfg(any())]\nfn cfg_disabled_fn() {}",
            "cfg_disabled_fn"
        )
        .unwrap_or_else(|e| panic!("parse failed: {e}"))
    );
    assert!(
        !has_active_test_fn(
            "#[test]\n#[cfg_attr(all(), ignore)]\nfn cond_ignored() {}",
            "cond_ignored"
        )
        .unwrap_or_else(|e| panic!("parse failed: {e}"))
    );
    assert!(
        !has_active_test_fn(
            "#[test]\n#[cfg_attr(all(), cfg(any()))]\nfn cond_cfg_disabled() {}",
            "cond_cfg_disabled"
        )
        .unwrap_or_else(|e| panic!("parse failed: {e}"))
    );

    // 2b. Direct unconditional statement extractor rejects `if`-wrapped calls,
    //     deferred closures, nested blocks, `fn` items, AND nested conditional wrappers!
    let evasive_src = r#"
        fn wrap(ok: bool, tracked: bool) {
            if ok {
                fn helper() { b.rollback_staged(&staged_entries); }
                let _ = || { b.rollback_staged(&staged_entries); };
                let _ = { b.rollback_staged(&staged_entries); };
                if tracked { b.rollback_staged(&staged_entries); }
                if tracked {
                    let _ = mutate_block_buffer(&buf, |b| {
                        b.rollback_staged(&staged_entries);
                    });
                }
            }
        }
    "#;
    let stmts = extract_unique_if_then_stmts(evasive_src, None, "wrap", &["ok"])
        .unwrap_or_else(|e| panic!("extract_unique_if_then_stmts failed: {e}"));
    assert!(
        !stmts
            .iter()
            .any(|s| s.matches_unconditional_anchor("b.rollback_staged(&staged_entries);")),
        "deferred closure, nested block, fn item, and if-wrapped rollback MUST all be rejected!"
    );
    assert!(
        extract_unique_closure_stmts_in_if(
            evasive_src,
            None,
            "wrap",
            &["ok"],
            "mutate_block_buffer",
        )
        .is_err(),
        "if-wrapped mutate_block_buffer call must NOT satisfy direct closure extractor!"
    );
    let nested_if_src = "fn f(a: bool, b: bool) { if a { if b { clear_root(); } } }";
    assert!(
        extract_unique_if_then_stmts(nested_if_src, None, "f", &["b"]).is_err(),
        "nested `if b` inside `if a` must NOT satisfy direct top-level `cond_path = &[b]`!"
    );
    let deferred_closure_in_direct_call = r#"
        fn f(ok: bool) {
            if ok {
                let _ = mutate_block_buffer(&buf, |b| {
                    let _ = || { b.rollback_staged(&staged_entries); };
                });
            }
        }
    "#;
    let cl_stmts = extract_unique_closure_stmts_in_if(
        deferred_closure_in_direct_call,
        None,
        "f",
        &["ok"],
        "mutate_block_buffer",
    )
    .unwrap_or_else(|e| panic!("direct mutate_block_buffer should extract closure: {e}"));
    assert!(
        !cl_stmts
            .iter()
            .any(|s| s.matches_unconditional_anchor("b.rollback_staged(&staged_entries);")),
        "deferred inner closure inside mutate_block_buffer MUST be rejected!"
    );
    // Conditional registration of pending_trie_roots MUST NOT satisfy unconditional anchor!
    let cond_reg_src = r#"
        fn apply(flag: bool) {
            if !wait_for_flush {
                if flag {
                    self.pending_trie_roots.register(last_state_root)?;
                }
            }
        }
    "#;
    let reg_stmts = extract_unique_if_then_stmts(cond_reg_src, None, "apply", &["!wait_for_flush"])
        .unwrap_or_else(|e| panic!("extract !wait_for_flush failed: {e}"));
    assert!(
        !reg_stmts.iter().any(|s| {
            s.matches_unconditional_anchor("self.pending_trie_roots.register(last_state_root)?;")
        }),
        "if-wrapped pending_trie_roots.register MUST NOT satisfy direct unconditional anchor!"
    );
    // Deferred closure containing a fake match arm MUST NOT satisfy direct match-arm ownership!
    let deferred_match_src = r#"
        fn classify(result: Result<(), ()>) {
            let _ = || match result {
                Err(ChainError::InvalidBlock(error)) => {
                    storage.set_latest_valid_ancestor(block_hash, latest_valid_hash).await?;
                }
                _ => {}
            };
        }
    "#;
    assert!(
        extract_unique_match_arm_stmts(
            deferred_match_src,
            None,
            "classify",
            "result",
            "Err(ChainError::InvalidBlock(error))",
            None,
        )
        .is_err(),
        "deferred closure containing a match arm must NOT satisfy direct top-level match ownership!"
    );
    // Earlier `if`-nested IDENTICAL `run_reorg_replay(..., false)` MUST NOT satisfy direct top-level
    // scoped replay, discarding `let _ = std::thread::scope(...)` or `.ok()` MUST be rejected,
    // `None` marker MUST NOT satisfy `DirectIfCond(..., Some(reorg_marker))`, and unrelated matches
    // or earlier guarded arms MUST NOT satisfy `extract_unique_match_by_scrutinee("parent_state_root")`!
    let evasive_reorg_src = r#"
        async fn reorg_apply_deep(flag: bool) -> Result<(), ()> {
            if flag {
                std::thread::scope(|scope| {
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                        })?
                        .join()
                        .unwrap()
                })?;
            }
            let mut abort_guard = AbortReorgGuard::new(store, blockchain);
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        noop()
                    })?
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p))
            })?;
            if let Err(err) = store.forkchoice_update_locked_with_marker(
                &fcu_guard,
                new_canonical_blocks,
                head.number,
                head_hash,
                safe_res.map(|h| h.number),
                finalized_res.map(|h| h.number),
                None,
            ).await {
                return Err(err.into());
            }
            abort_guard.disarm();
            Ok(())
        }
    "#;
    let evasive_spawn = extract_unique_fn_scoped_spawn_stmts(
        evasive_reorg_src,
        None,
        "reorg_apply_deep",
        "std::thread::scope",
        "spawn_scoped",
    )
    .unwrap_or_else(|e| panic!("direct scope extraction should succeed on evasive fixture: {e}"));
    assert!(
        !evasive_spawn.iter().any(|s| {
            s.matches_unconditional_anchor(
                "run_reorg_replay(&handle, blockchain, store, replay_iter, false)",
            )
        }),
        "earlier `if`-nested identical run_reorg_replay(..., false) must NOT satisfy post-abort_guard direct scoped replay!"
    );
    let discarded_scope_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            let _ = std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap()
            });
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            discarded_scope_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_err(),
        "discarded `let _ = std::thread::scope(...)` without `?` MUST be rejected!"
    );
    // Bare terminal `.ok()` (NO `let _ =`!) MUST be rejected by the exact scoped-join-resume chain!
    let swallowed_ok_terminal_scope_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })
                    .ok()
            })?;
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            swallowed_ok_terminal_scope_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_err(),
        "bare terminal `.ok()` on spawn_scoped MUST be rejected!"
    );
    // Semicolon-discarded spawn_scoped followed by `Ok(())` inside `scope` closure MUST be rejected!
    let non_terminal_spawn_scope_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p));
                Ok::<(), ()>(())
            })?;
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            non_terminal_spawn_scope_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_err(),
        "non-terminal `;`-terminated spawn_scoped followed by `Ok(())` MUST be rejected!"
    );
    // Discarded `let _ = run_reorg_replay(...); Ok(())` inside spawned closure MUST fail terminal anchor!
    let discarded_replay_inner_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        let _ = run_reorg_replay(&handle, blockchain, store, replay_iter, false);
                        Ok::<(), ()>(())
                    })?
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p))
            })?;
            Ok(())
        }
    "#;
    let discarded_replay_stmts = extract_unique_fn_scoped_spawn_stmts(
        discarded_replay_inner_src,
        None,
        "reorg_apply_deep",
        "std::thread::scope",
        "spawn_scoped",
    )
    .unwrap_or_else(|e| panic!("scope extraction should inspect inner stmts: {e}"));
    assert!(
        !discarded_replay_stmts.last().is_some_and(|s| {
            s.matches_terminal_expr_anchor(
                "run_reorg_replay(&handle, blockchain, store, replay_iter, false)",
            )
        }),
        "discarded `let _ = run_reorg_replay(...); Ok(())` inside spawned closure MUST fail terminal anchor!"
    );
    // Panic-swallowing `.join().unwrap_or_else(|_| Ok(()))` MUST be rejected (P1-4)!
    let swallowed_panic_scope_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap_or_else(|_| Ok(()))
            })?;
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            swallowed_panic_scope_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_err(),
        "panic-swallowing `.join().unwrap_or_else(|_| Ok(()))` MUST be rejected!"
    );
    // P2-3: `|mut p| std::panic::resume_unwind(mutp)` MUST be rejected (no token compaction of `mut p` into `mutp`!),
    // while `|mut p| std::panic::resume_unwind(p)` MUST be accepted!
    let mut_p_mismatch_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap_or_else(|mut p| std::panic::resume_unwind(mutp))
            })?;
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            mut_p_mismatch_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_err(),
        "`|mut p| std::panic::resume_unwind(mutp)` MUST be rejected via syn::Pat::Ident!"
    );
    let mut_p_valid_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap_or_else(|mut p| std::panic::resume_unwind(p))
            })?;
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            mut_p_valid_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_ok(),
        "`|mut p| std::panic::resume_unwind(p)` MUST be accepted via syn::Pat::Ident!"
    );
    // P1-5: Preceding early `return Ok(())` inside EITHER the enclosing `std::thread::scope`
    // closure OR the inner replay closure MUST be rejected!
    let early_return_outer_scope_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                if skip { return Ok(()); }
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p))
            })?;
            Ok(())
        }
    "#;
    assert!(
        extract_unique_fn_scoped_spawn_stmts(
            early_return_outer_scope_src,
            None,
            "reorg_apply_deep",
            "std::thread::scope",
            "spawn_scoped",
        )
        .is_err(),
        "preceding `if skip {{ return Ok(()); }}` inside enclosing `std::thread::scope` closure MUST be rejected!"
    );
    let early_return_replay_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        if skip { return Ok(()); }
                        run_reorg_replay(&handle, blockchain, store, replay_iter, false)
                    })?
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p))
            })?;
            Ok(())
        }
    "#;
    let early_return_replay_stmts = extract_unique_fn_scoped_spawn_stmts(
        early_return_replay_src,
        None,
        "reorg_apply_deep",
        "std::thread::scope",
        "spawn_scoped",
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    assert!(
        early_return_replay_stmts.len() != 1,
        "preceding `if skip {{ return Ok(()); }}` inside replay closure MUST fail single-expression len() == 1 guard!"
    );
    // P1-6 & P2-5: Discarded, `.or_else`-recovered, reversed-argument `(to_block, edge)`, or
    // wrong hash-lookup closure in `store.install_overlay_for_reorg(...)` MUST ALL fail!
    let discarded_overlay_src = r#"
        async fn reorg_apply_deep() -> Result<(), ()> {
            let _ = store.install_overlay_for_reorg(edge, to_block, |n| canonical_hashes.get(&n).copied());
            store.install_overlay_for_reorg(edge, to_block, |n| canonical_hashes.get(&n).copied()).or_else(|_| Ok(()))?;
            store.install_overlay_for_reorg(to_block, edge, |n| canonical_hashes.get(&n).copied())?;
            store.install_overlay_for_reorg(edge, to_block, |_| None)?;
            Ok(())
        }
    "#;
    let discarded_overlay_stmts =
        extract_unique_fn_stmts(discarded_overlay_src, None, "reorg_apply_deep")
            .unwrap_or_else(|e| panic!("extract_unique_fn_stmts failed: {e}"));
    assert!(
        !discarded_overlay_stmts
            .iter()
            .any(|s| s.matches_direct_try_method_call(
                "store",
                "install_overlay_for_reorg",
                Some(&["edge", "to_block", "|n| canonical_hashes.get(&n).copied()",]),
                &["map_err", "inspect_err"]
            )),
        "discarded, `.or_else`-recovered, swapped-arg, or dummy-closure `store.install_overlay_for_reorg(...)` MUST fail DirectTryMethodCall!"
    );
    // P1-4: Swallowed `.or(Ok(()))` on `store_block_with_depth_and_parent_root` OR returning
    // `Ok(())` in place of `result` in `add_block_pipeline_inner` MUST fail exact anchors!
    let swallowed_pipeline_src = r#"
        impl Blockchain {
            fn add_block_pipeline_inner() -> Result<((), (), Result<(), ()>, ()), ()> {
                let result = self.store_block_with_depth_and_parent_root(
                    block, account_updates_list, res, commit_depth, Some(parent_state_root),
                ).or(Ok(()));
                Ok((produced_bal, witness, Ok(()), deferred_logs))
            }
        }
    "#;
    let swallowed_pipeline_stmts = extract_unique_fn_stmts(
        swallowed_pipeline_src,
        Some("Blockchain"),
        "add_block_pipeline_inner",
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    assert!(
        !swallowed_pipeline_stmts.iter().any(|s| {
            s.matches_unconditional_anchor(
                "let result = self.store_block_with_depth_and_parent_root(block, account_updates_list, res, commit_depth, Some(parent_state_root),);",
            )
        }),
        "`.or(Ok(()))` appended to `store_block_with_depth_and_parent_root` MUST fail exact statement anchor!"
    );
    assert!(
        !swallowed_pipeline_stmts.last().is_some_and(|s| {
            s.matches_terminal_expr_anchor("Ok((produced_bal, witness, result, deferred_logs))")
        }),
        "returning `Ok(())` instead of `result` in `add_block_pipeline_inner` MUST fail terminal return anchor!"
    );
    // Intervening shadowing (`let result = Ok(());`, raw `let r#result = Ok(());`),
    // OR conditional early `return` between storage call and terminal return MUST ALL be caught!
    let store_stmt_neg = "let result = self.store_block_with_depth_and_parent_root(block, account_updates_list, res, commit_depth, Some(parent_state_root),);";
    for (label, body) in [
        ("ordinary shadowing", "let result = Ok(());"),
        ("raw-identifier shadowing", "let r#result = Ok(());"),
        (
            "intervening conditional return",
            "if result.is_err() { return Ok((produced_bal, witness, Ok(()), deferred_logs)); }",
        ),
    ] {
        let mutated_src = format!(
            r#"
            impl Blockchain {{
                fn add_block_pipeline_inner() -> Result<((), (), Result<(), ()>, ()), ()> {{
                    let result = self.store_block_with_depth_and_parent_root(
                        block, account_updates_list, res, commit_depth, Some(parent_state_root),
                    );
                    {body}
                    Ok((produced_bal, witness, result, deferred_logs))
                }}
            }}
            "#
        );
        assert!(
            fn_has_rebinding_or_assignment_after(
                &mutated_src,
                Some("Blockchain"),
                "add_block_pipeline_inner",
                store_stmt_neg,
                "result",
                true,
            )
            .unwrap_or_else(|e| panic!("rebinding check failed on {label}: {e}")),
            "{label} after `store_block_with_depth_and_parent_root` MUST be caught!"
        );
    }
    // Un-awaited, discarded, or `.or_else`-wrapped `stash_accepted_block(...)` MUST fail DirectTryAwaitCall!
    let unawaited_stash_src = r#"
        async fn try_execute_payload() -> Result<(), ()> {
            stash_accepted_block(gate, storage, block, receiving);
            let _ = stash_accepted_block(gate, storage, block, receiving).await;
            stash_accepted_block(gate, storage, block, receiving).or_else(|_| async { Ok(()) }).await?;
            Ok(())
        }
    "#;
    let unawaited_stash_stmts =
        extract_unique_fn_stmts(unawaited_stash_src, None, "try_execute_payload")
            .unwrap_or_else(|e| panic!("extract_unique_fn_stmts failed: {e}"));
    assert!(
        !unawaited_stash_stmts
            .iter()
            .any(|s| s.matches_direct_try_await_call("stash_accepted_block")),
        "un-awaited, discarded, or `.or_else`-wrapped `stash_accepted_block(...)` MUST fail DirectTryAwaitCall!"
    );
    // Error-recovering `.or_else(...)`, non-closure `.and_then(helper)`, AND `commit_trie_if_due(...).or(Ok(()))`
    // MUST ALL be rejected (P1-5)!
    let recovering_flush_chain_src = r#"
        impl Store {
            fn from_backend_inner_with_options() {
                std::thread::spawn(move || {
                    loop {
                        match rx.recv() {
                            Ok(PersistMessage::Block(bp)) => {
                                let flushed = flush_block_data(a, b, c)
                                    .or_else(|_| Ok(()))
                                    .and_then(|_| commit_trie_if_due(a, b));
                            }
                            _ => break,
                        }
                    }
                });
            }
        }
    "#;
    assert!(
        extract_unique_spawn_loop_match_arm_with_chain(
            recovering_flush_chain_src,
            Some("Store"),
            "from_backend_inner_with_options",
            "rx.recv()",
            "Ok(PersistMessage::Block(bp))",
            Some("flushed"),
        )
        .is_err(),
        "error-recovering `.or_else(...)` in `let flushed = flush_block_data(...)` chain MUST be rejected!"
    );
    let non_closure_and_then_src = r#"
        impl Store {
            fn from_backend_inner_with_options() {
                std::thread::spawn(move || {
                    loop {
                        match rx.recv() {
                            Ok(PersistMessage::Block(bp)) => {
                                let flushed = flush_block_data(a, b, c)
                                    .and_then(|_| commit_trie_if_due(a, b))
                                    .and_then(swallow_err);
                            }
                            _ => break,
                        }
                    }
                });
            }
        }
    "#;
    assert!(
        extract_unique_spawn_loop_match_arm_with_chain(
            non_closure_and_then_src,
            Some("Store"),
            "from_backend_inner_with_options",
            "rx.recv()",
            "Ok(PersistMessage::Block(bp))",
            Some("flushed"),
        )
        .is_err(),
        "non-closure `.and_then(swallow_err)` MUST be rejected!"
    );
    let swallowed_commit_src = r#"
        impl Store {
            fn from_backend_inner_with_options() {
                std::thread::spawn(move || {
                    loop {
                        match rx.recv() {
                            Ok(PersistMessage::Block(bp)) => {
                                let flushed = flush_block_data(a, b, c)
                                    .and_then(|_| commit_trie_if_due(a, b).or(Ok(())));
                            }
                            _ => break,
                        }
                    }
                });
            }
        }
    "#;
    let (_, swallowed_commit_chains) = extract_unique_spawn_loop_match_arm_with_chain(
        swallowed_commit_src,
        Some("Store"),
        "from_backend_inner_with_options",
        "rx.recv()",
        "Ok(PersistMessage::Block(bp))",
        Some("flushed"),
    )
    .unwrap_or_else(|e| panic!("extract chain failed: {e}"));
    assert!(
        !swallowed_commit_chains
            .last()
            .and_then(|c| c.last())
            .is_some_and(|s| s.matches_terminal_direct_call("commit_trie_if_due")),
        "`commit_trie_if_due(...).or(Ok(()))` MUST fail matches_terminal_direct_call!"
    );
    // P1-5: Preceding early `return Ok(())` inside commit closure AND missing `record_flush_error`
    // in `else if let Err(err) = flushed` MUST be rejected!
    let early_return_commit_src = r#"
        impl Store {
            fn from_backend_inner_with_options() {
                std::thread::spawn(move || {
                    loop {
                        match rx.recv() {
                            Ok(PersistMessage::Block(bp)) => {
                                let flushed = flush_block_data(a, b, c)
                                    .and_then(|_| {
                                        if skip { return Ok(()); }
                                        commit_trie_if_due(a, b)
                                    });
                                if let Some(ack) = bp.ack {
                                    let _ = ack.send(flushed);
                                }
                            }
                            _ => break,
                        }
                    }
                });
            }
        }
    "#;
    let (_, early_commit_chains) = extract_unique_spawn_loop_match_arm_with_chain(
        early_return_commit_src,
        Some("Store"),
        "from_backend_inner_with_options",
        "rx.recv()",
        "Ok(PersistMessage::Block(bp))",
        Some("flushed"),
    )
    .unwrap_or_else(|e| panic!("extract chain failed: {e}"));
    assert!(
        early_commit_chains.last().is_some_and(|c| c.len() != 1),
        "preceding `if skip {{ return Ok(()); }}` inside commit closure MUST fail single-expression len() == 1 guard!"
    );
    assert!(
        extract_unique_spawn_loop_arm_if_else_stmts(
            early_return_commit_src,
            Some("Store"),
            "from_backend_inner_with_options",
            "rx.recv()",
            "Ok(PersistMessage::Block(bp))",
            "let Some(ack) = bp.ack",
            "let Err(err) = flushed",
        )
        .is_err(),
        "removing `else if let Err(err) = flushed {{ record_flush_error(...); }}` MUST fail extraction!"
    );
    // P2-6: Retaining `else if let Err(err) = flushed { ... }` while removing `record_flush_error`
    // MUST independently fail the unconditional body check!
    let empty_else_if_flush_src = r#"
        impl Store {
            fn from_backend_inner_with_options() {
                std::thread::spawn(move || {
                    loop {
                        match rx.recv() {
                            Ok(PersistMessage::Block(bp)) => {
                                let flushed = flush_block_data(a, b, c)
                                    .and_then(|_| commit_trie_if_due(a, b));
                                if let Some(ack) = bp.ack {
                                    let prior = take_last_flush_error(&persist_last_flush_error);
                                    let _ = ack.send(prior.and(flushed));
                                } else if let Err(err) = flushed {
                                    error!("dropped flush error: {err}");
                                }
                            }
                            _ => break,
                        }
                    }
                });
            }
        }
    "#;
    let (_, swallowed_err_branch) = extract_unique_spawn_loop_arm_if_else_stmts(
        empty_else_if_flush_src,
        Some("Store"),
        "from_backend_inner_with_options",
        "rx.recv()",
        "Ok(PersistMessage::Block(bp))",
        "let Some(ack) = bp.ack",
        "let Err(err) = flushed",
    )
    .unwrap_or_else(|e| panic!("extracting retained else-if branch failed: {e}"));
    assert!(
        !swallowed_err_branch.iter().any(|s| {
            s.matches_unconditional_anchor("record_flush_error(&persist_last_flush_error, err);")
        }),
        "retaining `else if let Err(err) = flushed` while removing `record_flush_error` MUST fail body check!"
    );
    // Typed shadowing `let flushed: Result<(), ()> = Ok(());` MUST be rejected!
    let typed_shadow_flushed_src = r#"
        impl Store {
            fn from_backend_inner_with_options() {
                std::thread::spawn(move || {
                    loop {
                        match rx.recv() {
                            Ok(PersistMessage::Block(bp)) => {
                                let flushed = flush_block_data(a, b, c)
                                    .and_then(|_| commit_trie_if_due(a, b));
                                let flushed: Result<(), ()> = Ok(());
                                if let Some(ack) = bp.ack {
                                    let prior = take_last_flush_error(&persist_last_flush_error);
                                    let _ = ack.send(prior.and(flushed));
                                } else if let Err(err) = flushed {
                                    record_flush_error(&persist_last_flush_error, err);
                                }
                            }
                            _ => break,
                        }
                    }
                });
            }
        }
    "#;
    assert!(
        extract_unique_spawn_loop_match_arm_with_chain(
            typed_shadow_flushed_src,
            Some("Store"),
            "from_backend_inner_with_options",
            "rx.recv()",
            "Ok(PersistMessage::Block(bp))",
            Some("flushed"),
        )
        .is_err(),
        "typed shadowing `let flushed: Result<(), ()> = Ok(());` MUST be rejected!"
    );

    // P1-7 & P2-3: Test the ACTUAL shared `verify_classify_execution_arms` helper AND terminal
    // `extract_unique_terminal_match_by_scrutinee` against every semantic regression!
    let discarded_classify_match_src = r#"
        async fn classify_execution() -> Result<(), ()> {
            let _ = match result {
                Ok(witness) => Ok(status),
                _ => Ok(()),
            };
            Ok(())
        }
    "#;
    assert!(
        extract_unique_terminal_match_by_scrutinee(
            discarded_classify_match_src,
            None,
            "classify_execution",
            "result",
            &[],
        )
        .is_err(),
        "discarded `let _ = match result {{ ... }}; Ok(())` MUST be rejected by terminal match extractor!"
    );
    let discarded_store_match_src = r#"
        fn store_block_with_depth_and_parent_root(parent_state_root: Option<u64>) -> Result<(), ()> {
            let _ = match parent_state_root {
                Some(root) => self.storage.store_block_updates_with_parent_state_root(update_batch, root),
                None => self.storage.store_block_updates(update_batch),
            };
            Ok(())
        }
    "#;
    assert!(
        extract_unique_terminal_match_by_scrutinee(
            discarded_store_match_src,
            None,
            "store_block_with_depth_and_parent_root",
            "parent_state_root",
            &["map_err"],
        )
        .is_err(),
        "discarded `let _ = match parent_state_root {{ ... }}; Ok(())` MUST be rejected by terminal match extractor!"
    );
    // Helper to build a valid minimal `classify_execution` and mutate one aspect per negative test:
    let make_classify_fixture = |arms_body: &str| {
        format!(
            "async fn classify_execution() -> Result<(), ()> {{\n    match result {{\n{arms_body}\n    }}\n}}"
        )
    };
    let arm_parent_not_found = r#"
        Err(ChainError::ParentNotFound) => {
            syncer.sync_to_head(block_hash);
            Ok(PayloadStatus::syncing())
        }"#;
    let arm_parent_missing = r#"
        Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_))) => {
            if reexecuting_canonical_block { return Ok(PayloadStatus::valid_with_hash(block_hash)); }
            if storage.get_block_header_by_hash(latest_valid_hash)?.is_some() { return not_executed_payload_status(&storage, latest_valid_hash).await; }
            syncer.sync_to_head(block_hash);
            Ok(PayloadStatus::syncing())
        }"#;
    let arm_canon_err = r#"
        Err(error @ (ChainError::InvalidBlock(_) | ChainError::EvmError(_))) if reexecuting_canonical_block && error.is_invalid_block() => {
            Ok(PayloadStatus::valid_with_hash(block_hash))
        }"#;
    let arm_invalid = r#"
        Err(error) if error.is_invalid_block() => {
            storage.set_latest_valid_ancestor(block_hash, latest_valid_hash).await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            let validation_error = match error {
                ChainError::InvalidBlock(error) => error.to_string(),
                ChainError::EvmError(error) => error.to_string(),
                other => other.to_string(),
            };
            super::fork_choice::invalid_payload_status_with_normalized_ancestor(&storage, latest_valid_hash, validation_error,)
        }"#;
    let arm_evm_db = r#"
        Err(ChainError::EvmError(ethrex_vm::EvmError::DB(error))) => {
            Err(RpcErr::Internal(error))
        }"#;
    let arm_store_err = r#"
        Err(ChainError::StoreError(error)) => {
            Err(RpcErr::Internal(error.to_string()))
        }"#;
    let arm_other_err = r#"
        Err(e) => {
            Err(RpcErr::Internal(e.to_string()))
        }"#;
    let arm_ok = r#"
        Ok(witness) => {
            let mut status = PayloadStatus::valid_with_hash(block_hash);
            Ok(status)
        }"#;
    // Control: valid complete 8-arm fixture passes shared `verify_classify_execution_arms`!
    let valid_classify_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{arm_canon_err}\n{arm_invalid}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let valid_arms = extract_unique_terminal_match_by_scrutinee(
        &valid_classify_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("valid classify fixture failed extraction: {e}"));
    verify_classify_execution_arms(&valid_arms)
        .unwrap_or_else(|e| panic!("valid classify fixture failed shared checker: {e}"));
    // Negative 1: guarded arm moved below is_invalid_block arm -> rejected!
    let swapped_invalid_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{arm_invalid}\n{arm_canon_err}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let swapped_invalid_arms = extract_unique_terminal_match_by_scrutinee(
        &swapped_invalid_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    assert!(
        verify_classify_execution_arms(&swapped_invalid_arms).is_err(),
        "guarded canonical-reexecution arm below is_invalid_block MUST fail shared verify_classify_execution_arms!"
    );
    // Negative 2: missing guarded canonical arm -> rejected!
    let missing_canon_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{arm_invalid}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let missing_canon_arms = extract_unique_terminal_match_by_scrutinee(
        &missing_canon_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    assert!(
        verify_classify_execution_arms(&missing_canon_arms).is_err(),
        "missing guarded canonical-reexecution arm MUST fail shared verify_classify_execution_arms!"
    );
    // Negative 4: `.map(...)` transforming terminal `Ok(PayloadStatus::invalid_with(...))` -> rejected!
    let mapped_invalid_arm = r#"
        Err(error) if error.is_invalid_block() => {
            storage.set_latest_valid_ancestor(block_hash, latest_valid_hash).await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            let validation_error = match error {
                ChainError::InvalidBlock(error) => error.to_string(),
                ChainError::EvmError(error) => error.to_string(),
                other => other.to_string(),
            };
            Ok(PayloadStatus::invalid_with(latest_valid_hash, validation_error)).map(|_| PayloadStatus::syncing())
        }"#;
    let mapped_invalid_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{arm_canon_err}\n{mapped_invalid_arm}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let mapped_invalid_arms = extract_unique_terminal_match_by_scrutinee(
        &mapped_invalid_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    let mapped_err = verify_classify_execution_arms(&mapped_invalid_arms)
        .expect_err("trailing `.map(...)` on `Ok(PayloadStatus::invalid_with(...))` MUST fail!");
    assert!(
        mapped_err.contains("is_invalid_block arm terminal expression"),
        "expected terminal-expression diagnostic, got: {mapped_err}"
    );
    // Negative 5 (P2-6): swapped `(latest_valid_hash, block_hash)` arguments in `set_latest_valid_ancestor`
    // MUST fail directly through the shared `verify_classify_execution_arms` helper!
    let swapped_args_invalid_arm = r#"
        Err(error) if error.is_invalid_block() => {
            storage.set_latest_valid_ancestor(latest_valid_hash, block_hash).await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            let validation_error = match error {
                ChainError::InvalidBlock(error) => error.to_string(),
                ChainError::EvmError(error) => error.to_string(),
                other => other.to_string(),
            };
            Ok(PayloadStatus::invalid_with(latest_valid_hash, validation_error))
        }"#;
    let swapped_args_classify_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{arm_canon_err}\n{swapped_args_invalid_arm}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let swapped_args_classify_arms = extract_unique_terminal_match_by_scrutinee(
        &swapped_args_classify_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    let swapped_err = verify_classify_execution_arms(&swapped_args_classify_arms)
        .expect_err("swapped `(latest_valid_hash, block_hash)` MUST fail!");
    assert!(
        swapped_err.contains("set_latest_valid_ancestor"),
        "expected set_latest_valid_ancestor diagnostic, got: {swapped_err}"
    );
    // Negative 6 (P1-6): intervening earlier overlapping guarded arm MUST fail shared verify_classify_execution_arms!
    let hijacking_arm = r#"
        Err(ChainError::InvalidBlock(_)) if reexecuting_canonical_block => {
            Ok(PayloadStatus::syncing())
        }"#;
    let hijacked_classify_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{hijacking_arm}\n{arm_canon_err}\n{arm_invalid}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let hijacked_classify_arms = extract_unique_terminal_match_by_scrutinee(
        &hijacked_classify_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    assert!(
        verify_classify_execution_arms(&hijacked_classify_arms).is_err(),
        "earlier overlapping guarded arm intercepting canonical failures MUST fail shared verify_classify_execution_arms!"
    );
    // Negative 7 (P2-5): wrong first argument `block_hash` in `PayloadStatus::invalid_with` MUST fail shared verify_classify_execution_arms!
    let wrong_lvh_arm = r#"
        Err(error) if error.is_invalid_block() => {
            storage.set_latest_valid_ancestor(block_hash, latest_valid_hash).await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            let validation_error = match error {
                ChainError::InvalidBlock(error) => error.to_string(),
                ChainError::EvmError(error) => error.to_string(),
                other => other.to_string(),
            };
            Ok(PayloadStatus::invalid_with(block_hash, validation_error))
        }"#;
    let wrong_lvh_src = make_classify_fixture(&format!(
        "{arm_parent_not_found}\n{arm_parent_missing}\n{arm_evm_db}\n{arm_canon_err}\n{wrong_lvh_arm}\n{arm_store_err}\n{arm_other_err}\n{arm_ok}"
    ));
    let wrong_lvh_arms = extract_unique_terminal_match_by_scrutinee(
        &wrong_lvh_src,
        None,
        "classify_execution",
        "result",
        &[],
    )
    .unwrap_or_else(|e| panic!("extract failed: {e}"));
    let wrong_lvh_err = verify_classify_execution_arms(&wrong_lvh_arms)
        .expect_err("passing `block_hash` instead of `latest_valid_hash` MUST fail!");
    assert!(
        wrong_lvh_err.contains("is_invalid_block arm terminal expression"),
        "expected terminal-expression diagnostic, got: {wrong_lvh_err}"
    );
    // Discarded storage result in `store_block_with_depth_and_parent_root` arm MUST fail terminal expr check!
    let discarded_store_arm_src = r#"
        fn store_block_with_depth_and_parent_root(parent_state_root: Option<u64>) -> Result<(), ()> {
            match parent_state_root {
                Some(root) => {
                    let _ = self.storage.store_block_updates_with_parent_state_root(update_batch, root);
                    Ok(())
                }
                None => self.storage.store_block_updates(update_batch),
            }
        }
    "#;
    let discarded_store_arms = extract_unique_terminal_match_by_scrutinee(
        discarded_store_arm_src,
        None,
        "store_block_with_depth_and_parent_root",
        "parent_state_root",
        &["map_err"],
    )
    .unwrap_or_else(|e| panic!("extract_unique_terminal_match_by_scrutinee failed: {e}"));
    assert!(
        !(discarded_store_arms[0].stmts.len() == 1
            && discarded_store_arms[0].stmts[0].matches_terminal_expr_anchor(
                "self.storage.store_block_updates_with_parent_state_root(update_batch, root)"
            )),
        "discarded `let _ = store_block_updates_with_parent_state_root(...); Ok(())` MUST fail terminal expr check!"
    );
    let evasive_reorg_stmts = extract_unique_fn_stmts(evasive_reorg_src, None, "reorg_apply_deep")
        .unwrap_or_else(|e| panic!("extract_unique_fn_stmts failed: {e}"));
    assert!(
        !evasive_reorg_stmts.iter().any(|s| {
            s.matches_direct_if_cond(
                "let Err(err) = store.forkchoice_update_locked_with_marker(&fcu_guard, new_canonical_blocks, head.number, head_hash, safe_res.map(|h| h.number), finalized_res.map(|h| h.number), Some(reorg_marker),).await",
            )
        }),
        "None marker must NOT satisfy direct top-level Some(reorg_marker) condition!"
    );
    // Unrelated match with expected arms + empty `match parent_state_root` MUST NOT pass scrutinee-bound check!
    let unrelated_match_src = r#"
        fn store_block_with_depth_and_parent_root(other: Option<u64>, parent_state_root: Option<u64>) -> Result<(), ()> {
            let _ = match other {
                Some(root) => self.storage.store_block_updates_with_parent_state_root(update_batch, root),
                None => self.storage.store_block_updates(update_batch),
            };
            match parent_state_root {
                _ => Ok(()),
            }
            .map_err(|e| e.into())
        }
    "#;
    let bound_arms = extract_unique_match_by_scrutinee(
        unrelated_match_src,
        None,
        "store_block_with_depth_and_parent_root",
        "parent_state_root",
    )
    .unwrap_or_else(|e| panic!("scrutinee extraction should locate match parent_state_root: {e}"));
    assert_eq!(
        bound_arms.len(),
        1,
        "scrutinee-bound match must inspect ONLY `match parent_state_root`, never sibling `match other`!"
    );
    // Earlier guarded arm intercepting `Some(root)` MUST fail exact 2-arm check!
    let guarded_arm_src = r#"
        fn store_block_with_depth_and_parent_root(parent_state_root: Option<u64>, skip: bool) -> Result<(), ()> {
            match parent_state_root {
                Some(_) if skip => Ok(()),
                Some(root) => self.storage.store_block_updates_with_parent_state_root(update_batch, root),
                None => self.storage.store_block_updates(update_batch),
            }
            .map_err(|e| e.into())
        }
    "#;
    let guarded_arms = extract_unique_match_by_scrutinee(
        guarded_arm_src,
        None,
        "store_block_with_depth_and_parent_root",
        "parent_state_root",
    )
    .unwrap_or_else(|e| panic!("scrutinee extraction should succeed: {e}"));
    assert_eq!(
        guarded_arms.len(),
        3,
        "earlier guarded arm must be exposed in full ordered arm list so `arms.len() == 2` rejects it!"
    );
    let evasive_store_match = r#"
        fn store_block_with_depth_and_parent_root(parent_state_root: Option<u64>, flag: bool) -> Result<(), ()> {
            match parent_state_root {
                Some(root) => self.storage.store_block_updates_with_parent_state_root(update_batch, root),
                None => {
                    if flag {
                        self.storage.store_block_updates(update_batch)
                    } else {
                        Ok(())
                    }
                }
            }
            .map_err(|e| e.into())
        }
    "#;
    let none_arm_stmts = extract_unique_match_arm_stmts(
        evasive_store_match,
        None,
        "store_block_with_depth_and_parent_root",
        "parent_state_root",
        "None",
        None,
    )
    .unwrap_or_else(|e| panic!("peeling `.map_err(...)` on direct match should work: {e}"));
    assert!(
        !none_arm_stmts
            .iter()
            .any(|s| s
                .matches_unconditional_anchor("self.storage.store_block_updates(update_batch)")),
        "if-wrapped store_block_updates inside `None` match arm MUST be rejected!"
    );

    // 2c. Token-level unsafe scanner ignores string literals and detects real unsafe blocks!
    assert!(
        !has_unsafe_keyword_token("const LABEL: &str = \"unsafe\";\n")
            .unwrap_or_else(|e| panic!("unsafe token scan failed: {e}")),
        "string literal \"unsafe\" must NOT trigger false positive!"
    );
    assert!(
        has_unsafe_keyword_token("fn f() { unsafe { let _ = 1; } }\n")
            .unwrap_or_else(|e| panic!("unsafe token scan failed: {e}")),
        "real unsafe block must be detected!"
    );

    // 3. Strict TLA+ .cfg, Spec/Fairness, and Next parser self-tests!
    let cfg = r#"
SPECIFICATION Spec
CONSTANT MAX_EPOCH = 1
(*
INVARIANT CommentedOutInv
*)
INVARIANTS InvA InvB
    InvC \* inline comment
PROPERTIES PropOne
CHECK_DEADLOCK TRUE
"#;
    let parsed_cfg = parse_tla_cfg(cfg).unwrap_or_else(|e| panic!("parse_tla_cfg failed: {e}"));
    assert_eq!(parsed_cfg.specification.as_deref(), Some("Spec"));
    assert_eq!(parsed_cfg.check_deadlock, Some(true));
    assert_eq!(
        parsed_cfg.constants.get("MAX_EPOCH").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        parsed_cfg.invariants,
        ["InvA", "InvB", "InvC"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    assert_eq!(
        parsed_cfg.properties,
        ["PropOne"].into_iter().map(String::from).collect()
    );
    assert!(parse_tla_cfg("CONSTRAINT Bad\n").is_err());
    assert!(parse_tla_cfg("INVARIANTS InvA InvA\n").is_err());
    assert!(parse_tla_cfg("CHECK_DEADLOCK maybe\n").is_err());
    assert!(parse_tla_cfg("CHECK_DEADLOCK TRUE\nCHECK_DEADLOCK TRUE\n").is_err());
    assert!(parse_tla_cfg("SPECIFICATION Spec\nCHECK_DEADLOCK\n").is_err());
    assert!(parse_tla_cfg("SPECIFICATION Spec\nSPECIFICATION\n").is_err());
    assert!(parse_tla_cfg("SPECIFICATION Spec\nCONSTANTS\n").is_err());
    assert!(parse_tla_cfg("SPECIFICATION Spec\nINVARIANTS\n").is_err());
    assert!(parse_tla_cfg("SPECIFICATION Spec\nPROPERTIES\n").is_err());
    assert!(parse_tla_cfg("SPECIFICATION Spec\nINVARIANTS\nPROPERTIES PropOne\n").is_err());
    assert!(extract_tla_param_operator_body("Act(x) == x = 1\n", "Act", 1).is_ok());
    assert!(extract_tla_param_operator_body("Act(x,) == x = 1\n", "Act", 1).is_err());
    assert!(extract_tla_param_operator_body("Act(,x) == x = 1\n", "Act", 1).is_err());
    assert!(extract_tla_param_operator_body("Act(x, y) == x = y\n", "Act", 1).is_err());
    assert!(extract_tla_param_operator_body("Act(x) == 1\nAct(y) == 2\n", "Act", 1).is_err());
    assert!(extract_tla_param_operator_body("Act(x) == 1\nAct(x, y) == 2\n", "Act", 1).is_err());
    assert!(extract_tla_param_operator_body("Act(x) == 1\nAct == 2\n", "Act", 1).is_err());
    assert!(extract_tla_operator_body("Act == 1\nAct(x) == 2\n", "Act").is_err());
    assert!(
        extract_tla_operator_body("Act == 1\n    Act == 2\n", "Act").is_err(),
        "indented duplicate zero-arg TLA+ operator must be rejected!"
    );
    assert!(
        extract_tla_param_operator_body("Act(x) == 1\n    Act(y) == 2\n", "Act", 1).is_err(),
        "indented duplicate parameterized TLA+ operator must be rejected!"
    );
    assert!(
        extract_tla_param_operator_body("Act(x)\n    == x = 1\n", "Act", 1).is_err(),
        "split-line parameterized TLA+ operator definition must be rejected!"
    );
    assert!(
        extract_tla_operator_body("Act\n    == 1\n", "Act").is_err(),
        "split-line zero-arg TLA+ operator definition must be rejected!"
    );
    assert!(
        extract_tla_operator_body("Act == \"LET\"\n    Act == 2\n", "Act").is_err(),
        "string literal \"LET\" must NOT hide an indented duplicate TLA+ operator!"
    );
    assert!(
        extract_tla_param_operator_body("Act(x) == \"LET\"\n    Act(y) == 2\n", "Act", 1).is_err(),
        "string literal \"LET\" must NOT hide an indented duplicate parameterized TLA+ operator!"
    );
    assert!(
        extract_tla_param_operator_body("Act(x) == 1\nAct\n(y) == 2\n", "Act", 1).is_err(),
        "split-line `Act\\n(y) == 2` duplicate parameterized TLA+ operator must be rejected!"
    );
    assert!(
        extract_tla_param_operator_body("Act(x) == 1\nAct\n    (y) == 2\n", "Act", 1).is_err(),
        "indented split-line `Act\\n    (y) == 2` duplicate parameterized TLA+ operator must be rejected!"
    );
    assert!(
        extract_tla_operator_body("Act == \"(*\"\nAct == \"*)\"\n", "Act").is_err(),
        "quoted comment delimiters `\"(*\"` / `\"*)\"` must NOT hide a duplicate TLA+ operator!"
    );
    assert!(
        extract_tla_param_operator_body("Act(x) == 1\nAct(\ny) == 2\n", "Act", 1).is_err(),
        "split-line `Act(\\ny) == 2` duplicate parameterized TLA+ operator must be rejected!"
    );
    assert!(
        !has_active_tla_module_header("Act == \"---- MODULE Fake ----\"\n", "Fake"),
        "quoted string literal must NOT satisfy active TLA+ MODULE header check!"
    );
    assert!(
        !has_active_tla_module_header(
            "---- MODULE Outer ----\n---- MODULE Target ----\nAct == 1\n====\n====\n",
            "Target",
        ),
        "nested submodule header inside a differently named outer module MUST be rejected!"
    );
    assert!(
        !has_active_tla_module_header(
            "---- MODULE\tOuter ----\n---- MODULE Target ----\nAct == 1\n====\n====\n",
            "Target",
        ),
        "tab-separated outer MODULE header must NOT be skipped in favor of a nested module!"
    );
    assert!(
        has_active_tla_module_header("---- MODULE RealMod ----\nAct == 1\n", "RealMod"),
        "active top-level TLA+ MODULE header must be recognized!"
    );

    let tla = r#"
Next ==
    \/ ActionOne
    (* block comment *)
    \/ \E b \in NonGenesis : ActionTwo(b)
    \/ ActionThree(2)

Fairness ==
    /\ WF_vars(ActionOne)

Spec == Init /\ [][Next]_vars /\ Fairness
"#;
    let acts = parse_tla_next_actions(tla, &["NonGenesis"])
        .unwrap_or_else(|e| panic!("valid Next failed to parse: {e}"));
    assert_eq!(acts.get("ActionOne"), Some(&NextActionForm::ZeroArg));
    assert_eq!(
        acts.get("ActionTwo"),
        Some(&NextActionForm::Quantified("NonGenesis".to_string()))
    );
    assert_eq!(
        acts.get("ActionThree"),
        Some(&NextActionForm::ConstArg("2".to_string()))
    );
    verify_tla_spec_and_fairness(tla, "Spec", &["ActionOne"])
        .unwrap_or_else(|e| panic!("valid Spec/Fairness failed: {e}"));
    assert!(
        extract_tla_operator_body("Foo == 1\nFoo == 2\n", "Foo").is_err(),
        "duplicate TLA+ operator definitions must be rejected!"
    );

    // Trailing tokens, unknown domains, missing `/\` in Fairness, and duplicates MUST fail!
    assert!(
        parse_tla_next_actions("Next ==\n    \\/ ActionOne /\\ extra\n", &["NonGenesis"]).is_err()
    );
    assert!(
        parse_tla_next_actions(
            "Next ==\n    \\/ \\E b \\in UnknownDomain : ActionTwo(b)\n",
            &["NonGenesis"]
        )
        .is_err()
    );
    assert!(
        verify_tla_spec_and_fairness(
            "Fairness ==\n    WF_vars(ActionOne)\nSpec == Init /\\ [][Next]_vars /\\ Fairness\n",
            "Spec",
            &["ActionOne"]
        )
        .is_err()
    );
    assert!(verify_tla_spec_and_fairness(tla, "Spec", &["ActionOne", "Missing"]).is_err());
}

// ============================================================================
// PILLAR 4: BIDIRECTIONAL TLA+ <-> RUST EXECUTABLE REGISTRY LOCK
// ============================================================================

struct SpecRegistryEntry {
    module: &'static str,
    bfs_test_name: &'static str,
    trace_test_name: &'static str,
    invariants: &'static [&'static str],
    properties: &'static [&'static str],
    wf_actions: &'static [&'static str],
    allowed_domains: &'static [&'static str],
    domain_defs: &'static [(&'static str, &'static str)],
    next_actions: &'static [(&'static str, &'static str)],
}

const TLA_SPEC_REGISTRY: &[SpecRegistryEntry] = &[SpecRegistryEntry {
    module: "EngineApiAndReorgCoherence",
    bfs_test_name: "tla_exhaustive_bfs_engine_api_and_reorg_coherence",
    trace_test_name: "trace_validation_engine_api_and_reorg_coherence_exercises_all_actions",
    invariants: &[
        "TypeOK",
        "NeverValidBeforeVerifiedRoot",
        "HeadNeverAdvancesPastUnverifiedBlock",
        "HeadAlwaysReadable",
        "ReorgNeverLeaksStaleState",
        "CrashRecoversExactLastDurableHead",
    ],
    properties: &["ReorgAlwaysCompletesOrRecovers", "CrashAlwaysRecovers"],
    wf_actions: &[
        "PersistInstallLayer",
        "PersistFlushHeaders",
        "DeepReorgStep",
        "DeepReorgComplete",
        "DeepReorgAbortOnFlushError",
        "Recover",
    ],
    allowed_domains: &["NonGenesis", "ValidBlks", "Stashable"],
    domain_defs: &[
        ("Blocks", "0..4"),
        ("NonGenesis", "1..4"),
        ("ValidBlks", "1..3"),
        ("Stashable", "2..3"),
        ("InvalidBlk", "4"),
    ],
    next_actions: &[
        ("NewPayloadArrive", "quant:NonGenesis"),
        ("StashUnvalidatedHeader", "const:2"),
        ("ExecuteAndVerify", "quant:ValidBlks"),
        ("RejectInvalidPayload", "const:InvalidBlk"),
        ("ReturnAcceptedOrSyncing", "zero"),
        ("StageBegin", "quant:ValidBlks"),
        ("StageCommitQueue", "quant:ValidBlks"),
        ("StageRollback", "quant:ValidBlks"),
        ("ReturnValid", "quant:ValidBlks"),
        ("ConsumeDeferredFlushError", "zero"),
        ("PersistInstallLayer", "zero"),
        ("PersistFlushHeaders", "zero"),
        ("PersistFlushFail", "zero"),
        ("CommitTrieToDisk", "quant:ValidBlks"),
        ("EvictLayerCache", "quant:ValidBlks"),
        ("ForkchoiceUpdate", "quant:ValidBlks"),
        ("StashReplayStart", "quant:Stashable"),
        ("DeepReorgStart", "quant:ValidBlks"),
        ("DeepReorgStep", "zero"),
        ("DeepReorgComplete", "zero"),
        ("DeepReorgAbort", "zero"),
        ("DeepReorgAbortOnFlushError", "zero"),
        ("ReconcileReorgMarker", "zero"),
        ("RegenerateCanonicalLayer", "quant:ValidBlks"),
        ("FlatStateCacheAttach", "zero"),
        ("StartCacheFill", "zero"),
        ("FinishCacheFill", "zero"),
        ("ReadFlatState", "zero"),
        ("SigkillCrash", "zero"),
        ("Recover", "zero"),
    ],
}];

#[test]
fn bidirectional_tla_spec_and_rust_registry_lock() {
    let tla_dir = repo_root().join("soundness/tla");
    let rust_tla_raw = std::fs::read_to_string(tla_dir.join("src/lib.rs"))
        .unwrap_or_else(|e| panic!("failed to read soundness/tla/src/lib.rs: {e}"));
    let readme_src = std::fs::read_to_string(tla_dir.join("README.md"))
        .unwrap_or_else(|e| panic!("failed to read soundness/tla/README.md: {e}"));

    let mut discovered_tla = BTreeSet::new();
    let mut discovered_cfg = BTreeSet::new();
    for entry in
        std::fs::read_dir(&tla_dir).unwrap_or_else(|e| panic!("failed to read soundness/tla/: {e}"))
    {
        let path = entry
            .unwrap_or_else(|e| panic!("failed to read dir entry: {e}"))
            .path();
        if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            if ext == "tla" {
                discovered_tla.insert(stem.to_string());
            } else if ext == "cfg" {
                discovered_cfg.insert(stem.to_string());
            }
        }
    }

    assert_eq!(
        discovered_tla, discovered_cfg,
        "DRIFT DETECTED: every soundness/tla/*.tla must have a 1-to-1 matching .cfg!"
    );

    let mut registry_map: BTreeMap<&str, &SpecRegistryEntry> = BTreeMap::new();
    for entry in TLA_SPEC_REGISTRY {
        assert!(
            registry_map.insert(entry.module, entry).is_none(),
            "DRIFT DETECTED: duplicate module `{}` in TLA_SPEC_REGISTRY!",
            entry.module
        );
    }
    let registered_modules: BTreeSet<String> =
        registry_map.keys().map(|m| (*m).to_string()).collect();

    assert_eq!(
        discovered_tla, registered_modules,
        "DRIFT DETECTED: soundness/tla/*.tla set diverged from TLA_SPEC_REGISTRY!"
    );

    for (module, reg) in &registry_map {
        let tla_path = tla_dir.join(format!("{module}.tla"));
        let cfg_path = tla_dir.join(format!("{module}.cfg"));
        let tla_src = std::fs::read_to_string(&tla_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", tla_path.display()));
        let cfg_src = std::fs::read_to_string(&cfg_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", cfg_path.display()));
        let parsed_cfg = parse_tla_cfg(&cfg_src)
            .unwrap_or_else(|e| panic!("DRIFT DETECTED parsing {module}.cfg: {e}"));

        // Verify active top-level MODULE header (cannot be spoofed by a string literal!),
        // SPECIFICATION, CHECK_DEADLOCK, and exact MAX_EPOCH constant!
        assert!(
            has_active_tla_module_header(&tla_src, module),
            "{} missing active top-level `---- MODULE {module} ----` header",
            tla_path.display()
        );
        assert_eq!(
            parsed_cfg.specification.as_deref(),
            Some("Spec"),
            "DRIFT DETECTED: {module}.cfg must set `SPECIFICATION Spec`!"
        );
        assert!(
            parsed_cfg.check_deadlock != Some(false),
            "DRIFT DETECTED: {module}.cfg must NOT disable deadlock checking!"
        );
        let expected_constants: BTreeMap<String, String> =
            [("MAX_EPOCH".to_string(), TLA_CFG_MAX_EPOCH.to_string())]
                .into_iter()
                .collect();
        assert_eq!(
            parsed_cfg.constants, expected_constants,
            "DRIFT DETECTED: exact CONSTANT set in {module}.cfg diverged from expected {{MAX_EPOCH = {TLA_CFG_MAX_EPOCH}}}!"
        );
        for &(dom_name, dom_val) in reg.domain_defs {
            let body = compact_rust_tokens(
                &extract_tla_operator_body(&tla_src, dom_name).unwrap_or_else(|e| {
                    panic!("DRIFT DETECTED extracting domain `{dom_name}` in {module}.tla: {e}")
                }),
            );
            assert_eq!(
                body, dom_val,
                "DRIFT DETECTED: domain `{dom_name}` in {module}.tla changed from `{dom_val}` to `{body}`!"
            );
        }
        verify_tla_spec_and_fairness(&tla_src, "Spec", reg.wf_actions)
            .unwrap_or_else(|e| panic!("DRIFT DETECTED in {module}.tla Spec/Fairness: {e}"));

        // Verify non-ignored active AST #[test] functions in soundness/tla/src/lib.rs
        assert!(
            has_active_test_fn(&rust_tla_raw, reg.bfs_test_name)
                .unwrap_or_else(|e| panic!("parse soundness/tla/src/lib.rs: {e}")),
            "DRIFT DETECTED: missing active non-ignored `#[test] fn {}` in soundness/tla/src/lib.rs!",
            reg.bfs_test_name
        );
        assert!(
            has_active_test_fn(&rust_tla_raw, reg.trace_test_name)
                .unwrap_or_else(|e| panic!("parse soundness/tla/src/lib.rs: {e}")),
            "DRIFT DETECTED: missing active non-ignored `#[test] fn {}` in soundness/tla/src/lib.rs!",
            reg.trace_test_name
        );
        assert!(
            readme_src.contains(&format!("{module}.tla")),
            "DRIFT DETECTED: {module}.tla is not documented in soundness/tla/README.md!"
        );

        // Exact bidirectional INVARIANT & PROPERTY parity (rejecting duplicates!) + executable dispatch
        let unique_set = |label: &str, items: &[&str]| -> BTreeSet<String> {
            let mut set = BTreeSet::new();
            for &item in items {
                assert!(
                    set.insert(item.to_string()),
                    "DRIFT DETECTED: duplicate entry `{item}` in {label}!"
                );
            }
            set
        };
        let reg_invs = unique_set("TLA_SPEC_REGISTRY.invariants", reg.invariants);
        let reg_props = unique_set("TLA_SPEC_REGISTRY.properties", reg.properties);
        assert_eq!(
            parsed_cfg.invariants, reg_invs,
            "DRIFT DETECTED: INVARIANT set in soundness/tla/{module}.cfg diverged from TLA_SPEC_REGISTRY!"
        );
        assert_eq!(
            parsed_cfg.properties, reg_props,
            "DRIFT DETECTED: PROPERTY set in soundness/tla/{module}.cfg diverged from TLA_SPEC_REGISTRY!"
        );

        let init_state = EngineApiState::init();
        let mut exec_invs = BTreeSet::new();
        for &(name, pred) in TLA_INVARIANT_CHECKS {
            assert!(
                exec_invs.insert(name.to_string()),
                "duplicate invariant `{name}` in TLA_INVARIANT_CHECKS"
            );
            assert!(
                pred(&init_state, TLA_CFG_MAX_EPOCH),
                "executable invariant predicate `{name}` failed on Init!"
            );
        }
        assert_eq!(
            parsed_cfg.invariants, exec_invs,
            "DRIFT DETECTED: executable TLA_INVARIANT_CHECKS diverged from {module}.cfg!"
        );

        let rust_props = unique_set("TLA_PROPERTY_REGISTRY", TLA_PROPERTY_REGISTRY);
        assert_eq!(
            parsed_cfg.properties, rust_props,
            "DRIFT DETECTED: TLA_PROPERTY_REGISTRY diverged from {module}.cfg!"
        );

        for inv in &parsed_cfg.invariants {
            let inv_body = compact_rust_tokens(
                &extract_tla_operator_body(&tla_src, inv).unwrap_or_else(|e| {
                    panic!(
                        "DRIFT DETECTED: INVARIANT `{inv}` in {module}.cfg failed unique extraction in {module}.tla: {e}"
                    )
                }),
            );
            assert!(
                !inv_body.is_empty() && inv_body != "TRUE",
                "DRIFT DETECTED: INVARIANT `{inv}` in {module}.tla cannot be empty or trivial `TRUE`!"
            );
            assert!(
                readme_src.contains(inv),
                "DRIFT DETECTED: INVARIANT `{inv}` is not documented in soundness/tla/README.md!"
            );
        }
        for prop in &parsed_cfg.properties {
            let prop_body = compact_rust_tokens(
                &extract_tla_operator_body(&tla_src, prop).unwrap_or_else(|e| {
                    panic!(
                        "DRIFT DETECTED: PROPERTY `{prop}` in {module}.cfg failed unique extraction in {module}.tla: {e}"
                    )
                }),
            );
            assert!(
                !prop_body.is_empty() && prop_body != "TRUE",
                "DRIFT DETECTED: PROPERTY `{prop}` in {module}.tla cannot be empty or trivial `TRUE`!"
            );
            assert!(
                readme_src.contains(prop),
                "DRIFT DETECTED: PROPERTY `{prop}` is not documented in soundness/tla/README.md!"
            );
        }

        // Exact bidirectional Next action + arity/domain + grounded-instance parity
        // across strict .tla parser, drift_guard, and Rust ALL_GROUNDED_ACTIONS!
        let parsed_action_forms = parse_tla_next_actions(&tla_src, reg.allowed_domains)
            .unwrap_or_else(|e| panic!("DRIFT DETECTED parsing `Next` in {module}.tla: {e}"));
        let mut expected_action_forms: BTreeMap<String, NextActionForm> = BTreeMap::new();
        for &(act, spec) in reg.next_actions {
            let form = if spec == "zero" {
                NextActionForm::ZeroArg
            } else if let Some(dom) = spec.strip_prefix("quant:") {
                NextActionForm::Quantified(dom.to_string())
            } else if let Some(arg) = spec.strip_prefix("const:") {
                NextActionForm::ConstArg(arg.to_string())
            } else {
                panic!("invalid registry NextActionForm spec `{spec}` for `{act}`");
            };
            assert!(
                expected_action_forms
                    .insert(act.to_string(), form)
                    .is_none(),
                "DRIFT DETECTED: duplicate action `{act}` in TLA_SPEC_REGISTRY!"
            );
        }
        assert_eq!(
            parsed_action_forms, expected_action_forms,
            "DRIFT DETECTED: Next actions/domains/arities in {module}.tla diverged from TLA_SPEC_REGISTRY!"
        );
        let parsed_actions: BTreeSet<String> = parsed_action_forms.keys().cloned().collect();
        let rust_actions = unique_set("TLA_NEXT_ACTION_REGISTRY", TLA_NEXT_ACTION_REGISTRY);
        assert_eq!(
            parsed_actions, rust_actions,
            "DRIFT DETECTED: Next actions in {module}.tla diverged from TLA_NEXT_ACTION_REGISTRY!"
        );
        let mut grounded_args: BTreeMap<String, BTreeSet<Option<u8>>> = BTreeMap::new();
        let mut grounded_seen = BTreeSet::new();
        for &grounded in &ALL_GROUNDED_ACTIONS {
            assert!(
                grounded_seen.insert(format!("{grounded:?}")),
                "DRIFT DETECTED: duplicate grounded action `{grounded:?}` in ALL_GROUNDED_ACTIONS!"
            );
            assert!(
                grounded_args
                    .entry(grounded.name().to_string())
                    .or_default()
                    .insert(grounded.arg()),
                "DRIFT DETECTED: duplicate grounded argument `{grounded:?}` in ALL_GROUNDED_ACTIONS!"
            );
        }
        for (action, form) in &parsed_action_forms {
            let expected_args: BTreeSet<Option<u8>> = match form {
                NextActionForm::ZeroArg => [None].into_iter().collect(),
                NextActionForm::ConstArg(c) if c == "2" => [Some(2)].into_iter().collect(),
                NextActionForm::ConstArg(c) if c == "InvalidBlk" => [Some(4)].into_iter().collect(),
                NextActionForm::ConstArg(other) => {
                    panic!("unrecognized ConstArg `{other}` for grounded argument check")
                }
                NextActionForm::Quantified(dom) if dom == "NonGenesis" => {
                    [Some(1), Some(2), Some(3), Some(4)].into_iter().collect()
                }
                NextActionForm::Quantified(dom) if dom == "ValidBlks" => {
                    [Some(1), Some(2), Some(3)].into_iter().collect()
                }
                NextActionForm::Quantified(dom) if dom == "Stashable" => {
                    [Some(2), Some(3)].into_iter().collect()
                }
                NextActionForm::Quantified(other) => {
                    panic!("unrecognized domain `{other}` for grounded argument check")
                }
            };
            assert_eq!(
                grounded_args.get(action),
                Some(&expected_args),
                "DRIFT DETECTED: exact grounded argument set for `{action}` ({form:?}) in ALL_GROUNDED_ACTIONS mismatch!"
            );
            let op_body = match form {
                NextActionForm::ZeroArg => extract_tla_operator_body(&tla_src, action),
                NextActionForm::Quantified(_) | NextActionForm::ConstArg(_) => {
                    extract_tla_param_operator_body(&tla_src, action, 1)
                }
            }
            .unwrap_or_else(|e| {
                panic!(
                    "DRIFT DETECTED: Next action `{action}` ({form:?}) in {module}.tla missing unique signature-matched operator definition: {e}"
                )
            });
            let compact_body = compact_rust_tokens(&op_body);
            assert!(
                !compact_body.is_empty() && compact_body != "TRUE",
                "DRIFT DETECTED: Next action `{action}` in {module}.tla cannot have an empty or trivial `TRUE` body!"
            );
        }
    }
}

// ============================================================================
// PILLAR 5: UNSAFE INVENTORY LOCK
// ============================================================================

#[test]
fn unsafe_inventory_exists_and_passes_verification() {
    let root = repo_root();
    let inventory_path = root.join(".github/unsafe-inventory.txt");
    let checker_path = root.join(".github/scripts/check_unsafe_inventory.py");

    assert!(
        inventory_path.is_file(),
        "DRIFT DETECTED: missing .github/unsafe-inventory.txt"
    );
    assert!(
        checker_path.is_file(),
        "DRIFT DETECTED: missing .github/scripts/check_unsafe_inventory.py"
    );

    let inventory_src = std::fs::read_to_string(&inventory_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", inventory_path.display()));
    let mut seen_paths = BTreeSet::new();
    for line in inventory_src.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let count_str = parts
            .next()
            .unwrap_or_else(|| panic!("malformed unsafe-inventory line: {trimmed}"));
        let path = parts
            .next()
            .unwrap_or_else(|| panic!("missing path on unsafe-inventory line: {trimmed}"));
        let status = parts
            .next()
            .unwrap_or_else(|| panic!("missing status on unsafe-inventory line: {trimmed}"));
        let count: usize = count_str
            .parse()
            .unwrap_or_else(|e| panic!("invalid count `{count_str}` for {path}: {e}"));
        assert!(
            status == "miri" || status == "exempt",
            "unexpected unsafe-inventory status `{status}` for {path}"
        );
        assert!(count > 0, "zero-count entry for {path} in unsafe-inventory");
        assert!(
            seen_paths.insert(path.to_string()),
            "DRIFT DETECTED: duplicate path `{path}` in .github/unsafe-inventory.txt!"
        );
    }

    // Delegate exact per-file token count verification to the repo checker.
    let output = Command::new("python3")
        .arg(&checker_path)
        .current_dir(&root)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute python3 check_unsafe_inventory.py: {e}"));
    assert!(
        output.status.success(),
        "DRIFT DETECTED: check_unsafe_inventory.py failed!\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Also guard against untracked non-ignored `.rs` files under `crates/` introducing
    // `unsafe` before `git add` (since `check_unsafe_inventory.py` scans `git ls-files`).
    // Fails CLOSED if git is present and fails, or if any untracked file cannot be read!
    if root.join(".git").exists() {
        let untracked = Command::new("git")
            .args([
                "ls-files",
                "-z",
                "--others",
                "--exclude-standard",
                "--",
                "crates",
            ])
            .current_dir(&root)
            .output()
            .unwrap_or_else(|e| {
                panic!("failed to run `git ls-files -z` for untracked unsafe check: {e}")
            });
        assert!(
            untracked.status.success(),
            "DRIFT DETECTED: `git ls-files -z` failed: {}",
            String::from_utf8_lossy(&untracked.stderr)
        );
        for raw_path in untracked.stdout.split(|&b| b == 0) {
            if raw_path.is_empty() {
                continue;
            }
            let rel = std::str::from_utf8(raw_path)
                .unwrap_or_else(|e| panic!("non-UTF-8 untracked path under crates/: {e}"));
            if !rel.ends_with(".rs") {
                continue;
            }
            let src = std::fs::read_to_string(root.join(rel))
                .unwrap_or_else(|e| panic!("failed to read untracked Rust file `{rel}`: {e}"));
            let has_unsafe = has_unsafe_keyword_token(&src).unwrap_or_else(|e| {
                panic!("failed to scan untracked Rust file `{rel}` for unsafe tokens: {e}")
            });
            assert!(
                !has_unsafe,
                "DRIFT DETECTED: untracked file `{rel}` contains `unsafe` not tracked by .github/unsafe-inventory.txt!"
            );
        }
    }
}

// ============================================================================
// PILLAR 6: P0.C1 ZERO-SILENT-SKIP EEST / EF-TEST / HIVE / LEVM INVENTORY LOCK
// ============================================================================

#[test]
fn ef_eest_hive_skip_inventory_lock() {
    let root = repo_root();
    let inv_path = root.join(".github/ef-skip-inventory.txt");
    let inv_src = std::fs::read_to_string(&inv_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", inv_path.display()));

    let valid_suites: BTreeSet<&str> = [
        "ef-blockchain:SKIPPED_TESTS",
        "ef-blockchain:EXTRA_SKIPS",
        "ef-engine:SKIP_PATTERNS",
        "ef-state:IGNORED_TESTS",
        "ef-state:SPECIFIC_IGNORED_TESTS",
        "ef-state-v2:IGNORED_TESTS",
        "hive-rpc-compat:KNOWN_EXCLUDED_TESTS",
        "rust-ignore:ef-tests-and-levm",
    ]
    .into_iter()
    .collect();

    let valid_categories: BTreeSet<&str> = [
        "slow-passes",
        "legacy-unrepresentable",
        "legacy-state-v2",
        "stale-upstream-pin",
        "timing-guard",
        "eip7702-pre-9710",
    ]
    .into_iter()
    .collect();

    let mut expected_by_suite: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for suite in &valid_suites {
        expected_by_suite.insert((*suite).to_string(), BTreeSet::new());
    }

    for (idx, line) in inv_src.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line_no = idx + 1;
        let (lhs, justification) = trimmed.split_once('|').unwrap_or_else(|| {
            panic!("ef-skip-inventory.txt:{line_no}: missing `| <justification>`: {trimmed}")
        });
        assert!(
            !justification.trim().is_empty(),
            "ef-skip-inventory.txt:{line_no}: empty justification"
        );
        let mut fields = lhs.split_whitespace();
        let suite = fields
            .next()
            .unwrap_or_else(|| panic!("ef-skip-inventory.txt:{line_no}: missing suite field"));
        let category = fields
            .next()
            .unwrap_or_else(|| panic!("ef-skip-inventory.txt:{line_no}: missing category field"));
        let entry = fields
            .next()
            .unwrap_or_else(|| panic!("ef-skip-inventory.txt:{line_no}: missing entry field"));
        assert!(
            fields.next().is_none(),
            "ef-skip-inventory.txt:{line_no}: unexpected extra whitespace tokens before `|`: {lhs}"
        );
        assert!(
            valid_suites.contains(suite),
            "ef-skip-inventory.txt:{line_no}: unknown suite `{suite}`"
        );
        assert!(
            valid_categories.contains(category),
            "ef-skip-inventory.txt:{line_no}: unknown category `{category}`"
        );
        let set = expected_by_suite
            .get_mut(suite)
            .unwrap_or_else(|| panic!("missing initialized suite bucket for `{suite}`"));
        assert!(
            set.insert(entry.to_string()),
            "DRIFT DETECTED: duplicate skip entry `{entry}` in suite `{suite}` at line {line_no}"
        );
    }

    // 1. AST-extract Rust const skip arrays across all EF test crates.
    let rust_const_checks = [
        (
            "ef-blockchain:SKIPPED_TESTS",
            "tooling/ef_tests/blockchain/test_runner.rs",
            "SKIPPED_TESTS",
        ),
        (
            "ef-blockchain:EXTRA_SKIPS",
            "tooling/ef_tests/blockchain/tests/all.rs",
            "EXTRA_SKIPS",
        ),
        (
            "ef-engine:SKIP_PATTERNS",
            "tooling/ef_tests/engine/tests/all.rs",
            "SKIP_PATTERNS",
        ),
        (
            "ef-state:IGNORED_TESTS",
            "tooling/ef_tests/state/parser.rs",
            "IGNORED_TESTS",
        ),
        (
            "ef-state:SPECIFIC_IGNORED_TESTS",
            "tooling/ef_tests/state/parser.rs",
            "SPECIFIC_IGNORED_TESTS",
        ),
        (
            "ef-state-v2:IGNORED_TESTS",
            "tooling/ef_tests/state_v2/src/modules/parser.rs",
            "IGNORED_TESTS",
        ),
    ];

    for (suite, rel_path, const_name) in rust_const_checks {
        let src = std::fs::read_to_string(root.join(rel_path))
            .unwrap_or_else(|e| panic!("failed to read `{rel_path}`: {e}"));
        let parsed = extract_const_str_slice(&src, const_name).unwrap_or_else(|e| {
            panic!("DRIFT DETECTED extracting `{const_name}` from `{rel_path}`: {e}")
        });
        let mut actual = BTreeSet::new();
        for item in parsed {
            assert!(
                actual.insert(item.clone()),
                "DRIFT DETECTED: duplicate entry `{item}` in `{rel_path}::{const_name}`"
            );
        }
        let expected = &expected_by_suite[suite];
        assert_eq!(
            &actual, expected,
            "DRIFT DETECTED in `{suite}` ({rel_path}::{const_name}): actual skips differ from `.github/ef-skip-inventory.txt`!\nUpdate `.github/ef-skip-inventory.txt` ONLY after auditing every added/removed skip."
        );
    }

    // 2. Lock `ef-blockchain:EXTRA_SKIPS` and `ef-engine:SKIP_PATTERNS` strictly empty.
    assert!(
        expected_by_suite["ef-blockchain:EXTRA_SKIPS"].is_empty(),
        "ef-blockchain:EXTRA_SKIPS must remain empty (0 entries)"
    );
    assert!(
        expected_by_suite["ef-engine:SKIP_PATTERNS"].is_empty(),
        "ef-engine:SKIP_PATTERNS must remain empty (0 entries)"
    );

    // 2b. Negative self-tests for the AST ignore scanner & unconditional-loop checker so silent
    //     bypass forms (`#[cfg_attr(test, ignore)]`, nested `cfg_attr`, or `if ... { continue; }`)
    //     cannot go undetected.
    {
        let probe_ignores = collect_ignored_fns_in_rust_src(
            r#"
            #[test]
            fn active_test() {}
            #[ignore]
            #[test]
            fn direct_ignored() {}
            #[cfg_attr(test, ignore)]
            #[test]
            fn cfg_attr_ignored() {}
            #[cfg_attr(all(test, unix), cfg_attr(feature = "x", ignore = "slow"))]
            #[test]
            fn nested_cfg_attr_ignored() {}
            "#,
        )
        .unwrap_or_else(|e| panic!("ignore scanner self-test failed: {e}"));
        let probe_set: BTreeSet<String> = probe_ignores.into_iter().collect();
        let want_set: BTreeSet<String> = [
            "direct_ignored",
            "cfg_attr_ignored",
            "nested_cfg_attr_ignored",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            probe_set, want_set,
            "AST ignore scanner failed self-test on direct/cfg_attr/nested cfg_attr ignores"
        );
        assert!(
            assert_fn_for_loop_unconditional(
                r#"
                pub async fn run_tests(tests: Vec<u32>) {
                    for t in tests {
                        if t == 0 { continue; }
                        run_test(t).await;
                    }
                }
                "#,
                "run_tests",
                "run_test",
            )
            .is_err(),
            "unconditional-loop checker must reject `if ... {{ continue; }}` inside run_tests"
        );
        assert!(
            assert_fn_for_loop_unconditional(
                r#"
                pub async fn run_tests(tests: Vec<u32>) {
                    for t in tests {
                        if allowed(t) {
                            run_test(t).await;
                        }
                    }
                }
                "#,
                "run_tests",
                "run_test",
            )
            .is_err(),
            "unconditional-loop checker must reject `if allowed(t) {{ run_test(t); }}`"
        );
        assert!(
            assert_fn_for_loop_unconditional(
                r#"
                pub async fn run_tests(tests: Vec<Option<u32>>) {
                    for t in tests {
                        let Some(x) = t else { continue; };
                        run_test(x).await;
                    }
                }
                "#,
                "run_tests",
                "run_test",
            )
            .is_err(),
            "unconditional-loop checker must reject `let ... else {{ continue; }}`"
        );
    }

    // 3. Ensure BOTH primary `ef_tests-state` AND `ef_tests-statev2` keep all 6 post-Merge forks
    //    enabled by default, and `state_v2`'s `run_tests` loops have ZERO conditional skips.
    let state_runner_src =
        std::fs::read_to_string(root.join("tooling/ef_tests/state/runner/mod.rs"))
            .unwrap_or_else(|e| panic!("read tooling/ef_tests/state/runner/mod.rs: {e}"));
    assert!(
        state_runner_src
            .contains(r#"default_value = "Paris,Shanghai,Cancun,Prague,Osaka,Amsterdam""#),
        "DRIFT DETECTED: primary EF state runner (`tooling/ef_tests/state/runner/mod.rs`) modified default fork list!"
    );

    let state_v2_types_src =
        std::fs::read_to_string(root.join("tooling/ef_tests/state_v2/src/modules/types.rs"))
            .unwrap_or_else(|e| panic!("read state_v2 types.rs: {e}"));
    let default_forks: BTreeSet<String> =
        extract_const_str_slice(&state_v2_types_src, "DEFAULT_FORKS")
            .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting DEFAULT_FORKS: {e}"))
            .into_iter()
            .collect();
    for required_fork in [
        "Paris",
        "Shanghai",
        "Cancun",
        "Prague",
        "Osaka",
        "Amsterdam",
    ] {
        assert!(
            default_forks.contains(required_fork),
            "DRIFT DETECTED: `tooling/ef_tests/state_v2/src/modules/types.rs::DEFAULT_FORKS` dropped required post-Merge fork `{required_fork}`!"
        );
    }
    for rel_path in [
        "tooling/ef_tests/state_v2/src/modules/runner.rs",
        "tooling/ef_tests/state_v2/src/modules/block_runner.rs",
    ] {
        let src = std::fs::read_to_string(root.join(rel_path))
            .unwrap_or_else(|e| panic!("read `{rel_path}`: {e}"));
        assert_fn_for_loop_unconditional(&src, "run_tests", "run_test")
            .unwrap_or_else(|e| panic!("DRIFT DETECTED in `{rel_path}::run_tests`: {e}"));
    }

    // 4. Parse `KNOWN_EXCLUDED_TESTS=( ... )` in `.github/scripts/check-hive-results.sh`,
    //    rejecting inline opening-line entries or secondary `KNOWN_EXCLUDED_TESTS+=` mutations,
    //    and verify every entry matches `.github/ef-skip-inventory.txt` AND is documented in `docs/known_issues.md`.
    let hive_script = std::fs::read_to_string(root.join(".github/scripts/check-hive-results.sh"))
        .unwrap_or_else(|e| panic!("read check-hive-results.sh: {e}"));
    let mut in_known_excluded = false;
    let mut array_open_count = 0usize;
    let mut found_array_end = false;
    let mut hive_actual = BTreeSet::new();
    for (idx, line) in hive_script.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if !in_known_excluded {
            if trimmed.starts_with("KNOWN_EXCLUDED_TESTS+=") {
                panic!(
                    "DRIFT DETECTED: check-hive-results.sh:{} appends to KNOWN_EXCLUDED_TESTS outside audited block: `{trimmed}`",
                    idx + 1
                );
            }
            if let Some(rest) = trimmed.strip_prefix("KNOWN_EXCLUDED_TESTS=(") {
                assert!(
                    rest.trim().is_empty(),
                    "DRIFT DETECTED: check-hive-results.sh:{} has unexpected inline content on KNOWN_EXCLUDED_TESTS=( line: `{trimmed}`",
                    idx + 1
                );
                array_open_count += 1;
                in_known_excluded = true;
            }
            continue;
        }
        if trimmed == ")" {
            in_known_excluded = false;
            found_array_end = true;
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        let unquoted = trimmed
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or_else(|| {
                panic!(
                    "DRIFT DETECTED: unexpected non-quoted entry in KNOWN_EXCLUDED_TESTS: `{trimmed}`"
                )
            });
        assert!(
            hive_actual.insert(unquoted.to_string()),
            "DRIFT DETECTED: duplicate `{unquoted}` in check-hive-results.sh::KNOWN_EXCLUDED_TESTS"
        );
    }
    assert!(
        array_open_count == 1 && found_array_end && !in_known_excluded,
        "DRIFT DETECTED: expected unique KNOWN_EXCLUDED_TESTS=( ... ) block in .github/scripts/check-hive-results.sh (found {array_open_count})"
    );
    assert_eq!(
        &hive_actual, &expected_by_suite["hive-rpc-compat:KNOWN_EXCLUDED_TESTS"],
        "DRIFT DETECTED in `hive-rpc-compat:KNOWN_EXCLUDED_TESTS` (.github/scripts/check-hive-results.sh)"
    );
    let known_issues_doc = std::fs::read_to_string(root.join("docs/known_issues.md"))
        .unwrap_or_else(|e| panic!("read docs/known_issues.md: {e}"));
    for entry in &hive_actual {
        let family = entry.split('/').next().unwrap_or(entry);
        assert!(
            known_issues_doc.contains(entry) || known_issues_doc.contains(family),
            "DRIFT DETECTED: Hive exclusion `{entry}` is not documented in `docs/known_issues.md`"
        );
    }

    // 5. Exhaustive AST scan for `#[ignore]` and `#[cfg_attr(..., ignore)]` across ALL `.rs`
    //    files in `tooling/ef_tests/` and `crates/vm/levm/` so no test can ever be silently ignored.
    fn scan_dir_for_ignores(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut BTreeSet<String>,
    ) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("dir entry in {}: {e}", dir.display()));
            let path = entry.path();
            let file_type = entry
                .file_type()
                .unwrap_or_else(|e| panic!("file_type {}: {e}", path.display()));
            if file_type.is_dir() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                // Only skip generated build/fixture directories at known crate roots.
                let is_generated_dir = path.file_name().is_some_and(|n| n == "target")
                    || matches!(
                        rel.as_str(),
                        "tooling/ef_tests/blockchain/vectors"
                            | "tooling/ef_tests/blockchain/vectors_zkevm"
                            | "tooling/ef_tests/blockchain/vectors_zkevm_engine"
                            | "tooling/ef_tests/blockchain/vectors_zkevm_benchmark"
                            | "tooling/ef_tests/engine/vectors"
                            | "tooling/ef_tests/state/vectors"
                            | "tooling/ef_tests/state_v2/vectors"
                    );
                if is_generated_dir {
                    continue;
                }
                scan_dir_for_ignores(root, &path, out);
            } else if file_type.is_file() && path.extension().is_some_and(|e| e == "rs") {
                let src = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                let ignored = collect_ignored_fns_in_rust_src(&src)
                    .unwrap_or_else(|e| panic!("AST scan failed on {}: {e}", path.display()));
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                for fn_name in ignored {
                    let key = format!("{rel}::{fn_name}");
                    assert!(
                        out.insert(key.clone()),
                        "DRIFT DETECTED: duplicate ignored function `{key}`"
                    );
                }
            }
        }
    }
    let mut actual_ignores = BTreeSet::new();
    scan_dir_for_ignores(&root, &root.join("tooling/ef_tests"), &mut actual_ignores);
    scan_dir_for_ignores(&root, &root.join("crates/vm/levm"), &mut actual_ignores);
    assert_eq!(
        &actual_ignores, &expected_by_suite["rust-ignore:ef-tests-and-levm"],
        "DRIFT DETECTED in `#[ignore]` functions under `tooling/ef_tests/` and `crates/vm/levm/`!"
    );

    // 6. Scoped verification of `.github/workflows/pr-main_l1.yaml` `run-hive:` job matrix:
    //    lock BOTH EELS simulations, ALL post-Merge forks, ZERO `exclude:` entries, and
    //    complementary Amsterdam-1 / Amsterdam-2 lookahead partition regexes!
    let l1_workflow = std::fs::read_to_string(root.join(".github/workflows/pr-main_l1.yaml"))
        .unwrap_or_else(|e| panic!("read .github/workflows/pr-main_l1.yaml: {e}"));
    let mut in_run_hive = false;
    let mut run_hive_lines: Vec<&str> = Vec::new();
    for line in l1_workflow.lines() {
        if !in_run_hive {
            if line.trim_end() == "  run-hive:" {
                in_run_hive = true;
            }
            continue;
        }
        if line.starts_with("  ")
            && !line.starts_with("   ")
            && !line.trim_start().starts_with('#')
            && line.trim_end().ends_with(':')
        {
            break;
        }
        run_hive_lines.push(line);
    }
    assert!(
        !run_hive_lines.is_empty(),
        "DRIFT DETECTED: missing `run-hive:` job in .github/workflows/pr-main_l1.yaml"
    );
    // Strip commented-out YAML lines so commented regexes or matrix entries can never satisfy checks.
    let active_run_hive_lines: Vec<&str> = run_hive_lines
        .iter()
        .copied()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    let active_run_hive_block = active_run_hive_lines.join("\n");
    assert!(
        !active_run_hive_lines
            .iter()
            .any(|l| l.trim_start().starts_with("exclude:")),
        "DRIFT DETECTED: `run-hive:` matrix added an `exclude:` block!"
    );
    let sim_line = active_run_hive_lines
        .iter()
        .find(|l| l.trim_start().starts_with("simulation: ["))
        .unwrap_or_else(|| panic!("DRIFT DETECTED: missing `simulation: [...]` in `run-hive:`"));
    for required_sim in [
        "ethereum/eels/consume-enginex",
        "ethereum/eels/consume-wirex",
    ] {
        assert!(
            sim_line.contains(required_sim),
            "DRIFT DETECTED: `run-hive:` dropped required simulation `{required_sim}`"
        );
    }
    let fork_line = active_run_hive_lines
        .iter()
        .find(|l| l.trim_start().starts_with("fork: ["))
        .unwrap_or_else(|| {
            panic!("DRIFT DETECTED: missing `fork: [...]` matrix line in `run-hive:`")
        });
    let fork_list_inner = fork_line
        .split_once('[')
        .and_then(|(_, rest)| rest.rsplit_once(']'))
        .map(|(inner, _)| inner)
        .unwrap_or_else(|| panic!("DRIFT DETECTED: malformed `fork:` line: `{fork_line}`"));
    let workflow_forks: BTreeSet<&str> = fork_list_inner
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    for required_fork in [
        "Paris",
        "Shanghai",
        "Cancun",
        "Prague",
        "Osaka",
        "BPO",
        "Amsterdam-1",
        "Amsterdam-2",
    ] {
        assert!(
            workflow_forks.contains(required_fork),
            "DRIFT DETECTED: `run-hive:` matrix dropped `{required_fork}` (found {workflow_forks:?})!"
        );
    }
    assert!(
        active_run_hive_block.contains("(?=.*tests/(amsterdam|cancun|prague)/).*fork_Amsterdam.*")
            && active_run_hive_block
                .contains("(?!.*tests/(amsterdam|cancun|prague)/).*fork_Amsterdam.*"),
        "DRIFT DETECTED: `run-hive:` Amsterdam-1 / Amsterdam-2 complementary lookahead partition regexes drifted!"
    );
}

// ============================================================================
// PILLAR 7: ARCHIVE, PACKED-HISTORY, POST-MERGE & ERA1 SAFETY ANCHORS
// ============================================================================

#[test]
fn archive_protocol_ordering_and_safety_anchors() {
    let assert_token_order =
        |rel_path: &str, impl_type: Option<&str>, fn_name: &str, anchors: &[&str]| {
            let src = std::fs::read_to_string(repo_root().join(rel_path))
                .unwrap_or_else(|e| panic!("read {rel_path}: {e}"));
            let tokens = extract_unique_fn_tokens(&src, impl_type, fn_name)
                .unwrap_or_else(|e| panic!("DRIFT DETECTED extracting {rel_path}::{fn_name}: {e}"));
            let compact = compact_rust_tokens(&tokens);
            let mut cursor = 0usize;
            let mut prev_anchor: Option<&str> = None;
            for &anchor in anchors {
                let needle = compact_rust_tokens(anchor);
                let Some(rel_pos) = compact[cursor..].find(&needle) else {
                    if compact.contains(&needle) {
                        panic!(
                            "DRIFT DETECTED (ORDERING VIOLATION) in {rel_path}::{fn_name}: \
                         anchor `{anchor}` appeared BEFORE `{}`!",
                            prev_anchor.unwrap_or("<start>")
                        );
                    }
                    panic!(
                        "DRIFT DETECTED (MISSING ANCHOR) in {rel_path}::{fn_name}: \
                     missing required safety anchor `{anchor}`!"
                    );
                };
                cursor += rel_pos + needle.len();
                prev_anchor = Some(anchor);
            }
        };

    // 1. EthrexDB v6 3-DB archive checkpoint ordering, whatever asks for the checkpoint:
    //    `seal_durable_head` MUST commit the attached archive (`before_superblock_seal`), and
    //    propagate its error, strictly BEFORE it advances EthrexDB's superblock, and MUST settle
    //    the archive (`after_superblock_seal`) with the outcome strictly AFTER. What the archive
    //    could not settle MUST NOT turn a seal that went through into an error, nor hide the error
    //    of one that did not.
    const HYBRID: &str = "crates/storage/backend/ethrexdb_hybrid.rs";
    const HYBRID_BACKEND: Option<&str> = Some("EthrexDbHybridBackend");
    assert_token_order(
        HYBRID,
        HYBRID_BACKEND,
        "seal_durable_head",
        &[
            "let token = archive.map(|hook| hook.before_superblock_seal(&seal)).transpose()?;",
            "let sealed = self.advance_superblock(store, target);",
            "self.sealed_rollback_floor.fetch_max(selected.number, Ordering::AcqRel);",
            "if let Err(error) = hook.after_superblock_seal(&seal, token, &sealed) {",
            "warn!(",
            "sealed?;",
            "Ok((durable.number, seal_time))",
        ],
    );
    //    Both the checkpoints of the background worker, of capacity relief, of explicit requests,
    //    flushes and shutdown (`flush_or_checkpoint_canonical`), and the one that a copy of the
    //    database takes (`create_checkpoint`), MUST go through it, with their locks taken in one
    //    order and the chain history synced to disk first.
    assert_token_order(
        HYBRID,
        HYBRID_BACKEND,
        "flush_or_checkpoint_canonical",
        &[
            "archive.as_deref().map(|hook| hook.enter()).transpose()?;",
            "self.ckpt_lock.lock()",
            "self.v2_branch_lock.lock()",
            "self.pub_fence.acquire_shared()?;",
            "store.flush_code_slab()",
            "self.history.flush()?;",
            "StorageBackend::sync_wal(&*self.history)?;",
            "self.seal_durable_head(&store, archive.as_deref(), selected)?;",
        ],
    );
    assert_token_order(
        HYBRID,
        HYBRID_BACKEND,
        "create_checkpoint",
        &[
            "archive.as_deref().map(|hook| hook.enter()).transpose()?;",
            "self.ckpt_lock.lock()",
            "self.v2_branch_lock.lock()",
            "self.pub_fence.acquire_exclusive()?;",
            "store.flush_code_slab()",
            "self.history.flush()?;",
            "self.seal_durable_head(&store, archive.as_deref(), selected)?;",
            "self.history.create_checkpoint(path)?;",
        ],
    );
    //    Nothing else in production may advance the superblock: a second call site would bypass
    //    the archive.
    let hybrid = std::fs::read_to_string(repo_root().join(HYBRID))
        .unwrap_or_else(|e| panic!("read {HYBRID}: {e}"));
    let production = compact_rust_tokens(
        hybrid
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default(),
    );
    for (call, caller) in [
        (".checkpoint_through(", "advance_superblock"),
        ("self.advance_superblock(", "seal_durable_head"),
    ] {
        let calls = production.matches(call).count();
        assert_eq!(
            calls, 1,
            "DRIFT DETECTED (SECOND CALL SITE) in {HYBRID}: `{call}..)` is called {calls} times, \
             but only `{caller}` may call it!"
        );
    }
    //    The archive side: the durable Archive RocksDB commit MUST have succeeded before the token
    //    that lets the seal go on exists, a failed seal MUST fence later checkpoints, and nothing
    //    is evicted before the seal succeeded.
    assert_token_order(
        "crates/storage/v6_archive.rs",
        Some("V6ArchiveCheckpoints"),
        "before_superblock_seal",
        &[
            "self.check_not_fenced()?;",
            "let layers = self.layers_of(&blocks)?;",
            "self.archive.on_before_commit_with_native_merkle(",
            ")?;",
            "Ok(ArchiveSealToken::new(Arc::clone(&self.indeterminate)))",
        ],
    );
    assert_token_order(
        "crates/storage/v6_archive.rs",
        Some("V6ArchiveCheckpoints"),
        "after_superblock_seal",
        &[
            "if let Err(err) = seal_result",
            "self.indeterminate.store(true, Ordering::SeqCst);",
            "return Ok(());",
            "token.settle();",
            "self.archive.on_after_commit(None)?;",
            ".evict_through(target_number);",
        ],
    );

    // 2. Global lock order in `commit_to_disk_inner`:
    //    `commits.lock_commit_outcome_write()` MUST be acquired strictly BEFORE
    //    `stage_replay_prune` (which takes `replay_prune_lock`), and strictly BEFORE
    //    `write_tx.commit()`.
    assert_token_order(
        "crates/storage/store.rs",
        None,
        "commit_to_disk_inner",
        &[
            "let _outcome_guard = commits.lock_commit_outcome_write();",
            "crate::packed_history::stage_replay_prune(",
            "result = write_tx.commit();",
        ],
    );

    // 3. `packed_history::delete_legacy_receipts_v2` MUST guard `prefix_iterator` with
    //    `if !key.starts_with(prefix) { break; }` strictly BEFORE `tx.delete(RECEIPTS_V2, &key)?`
    //    so overwriting one block's receipts can NEVER wipe lexicographically larger blocks.
    assert_token_order(
        "crates/storage/packed_history.rs",
        None,
        "delete_legacy_receipts_v2",
        &[
            "read.prefix_iterator(RECEIPTS_V2, prefix)?",
            "if !key.starts_with(prefix) { break; }",
            "tx.delete(RECEIPTS_V2, &key)?;",
        ],
    );

    // 4. RLPx eth/68/69 and eth/70 receipt handlers MUST check `payload_pruned_sync` and
    //    `break` strictly BEFORE pushing an empty receipt list for a pruned block.
    assert_token_order(
        "crates/networking/p2p/rlpx/connection/server.rs",
        None,
        "fetch_receipts_bounded_sync",
        &[
            "if block_receipts.is_empty() && payload_pruned_sync(storage, *hash)",
            "break;",
            "all_receipts.push(block_receipts);",
        ],
    );
    assert_token_order(
        "crates/networking/p2p/rlpx/connection/server.rs",
        None,
        "fetch_receipts_70_bounded_sync",
        &[
            "payload_pruned_sync(storage, *hash)",
            "break;",
            "all_receipts.push(block_receipt_list);",
        ],
    );

    // 5. Offline `.era1` import MUST bound each batch by `execution_subchunk_capacity`
    //    strictly BEFORE executing blocks so EthrexDB v6's 255-slot rollback ring is never
    //    overflowed.
    assert_token_order(
        "tooling/archive/src/era1.rs",
        Some("Import"),
        "execute_chunk",
        &[
            "let cap = execution_subchunk_capacity(self.store, self.head.1)?;",
            "add_blocks_in_batch",
            "self.canonicalize_through((last_number, last_hash)).await?",
        ],
    );

    // 6. Multi-segment archive mounting (`open_mounted_segments`) MUST validate clean relative
    //    paths and reject symlinks strictly BEFORE read-only RocksDB open, and verify no pending
    //    reorg and exact end-block header hash before returning mounted segments.
    assert_token_order(
        "tooling/archive/src/segments.rs",
        None,
        "open_mounted_segments",
        &[
            "validate_relative_segment_path(&desc.path)?;",
            "verify_no_symlink_dir(archive_dir, &rel)?;",
            "DB::open_cf_descriptors_read_only(",
            "PENDING_REORG_KEY",
            "end_hdr.block_hash != desc.end_hash",
        ],
    );

    // 7. Streaming Snapshot Sync (`stream_verified_artifact`) MUST verify exact wire byte length
    //    and SHA-256 digest strictly BEFORE atomic `fs::rename(&publish_source, &final_path)`.
    assert_token_order(
        "tooling/archive/src/snapshot_sync.rs",
        None,
        "stream_verified_artifact",
        &[
            "if total_wire != expected_size",
            "if actual_sha != expected_sha_for_thread",
            "fs::rename(&publish_source, &final_path)",
        ],
    );

    //    It expands artifacts in this process: the runtime image has no `zstd` program to run.
    let snapshot_sync =
        std::fs::read_to_string(repo_root().join("tooling/archive/src/snapshot_sync.rs"))
            .expect("read snapshot_sync.rs");
    assert!(
        !snapshot_sync.contains("process::") && !snapshot_sync.contains("Command::new"),
        "DRIFT DETECTED: snapshot_sync.rs runs another program!"
    );

    // 7b. A restore MUST look for a database at its destination before it writes its journal,
    //     MUST make files durable before the journal counts on them, and MUST publish
    //     `segments.json`, which makes the archive look finished, only after the headers, the
    //     block, and the bodies and receipts of the last ones are checked and the archive is
    //     anchored. The command MUST hold the datadir lock
    //     before any of it, and end the restore after everything.
    const RESTORE: &str = "tooling/archive/src/snapshot_sync.rs";
    const RESTORE_TYPE: Option<&str> = Some("SnapshotRestore");
    assert_token_order(
        RESTORE,
        RESTORE_TYPE,
        "begin",
        &[
            "find_database(self.datadir, self.archive_dir)?",
            "return Err(",
            "journal.save_atomic(self.datadir)?;",
        ],
    );
    assert_token_order(
        RESTORE,
        RESTORE_TYPE,
        "install_files",
        &[
            "stream_verified_artifact(",
            "contents.allows(",
            "fs::rename(&path, &target)",
            "sync_dir(self.datadir)?;",
            "self.record(journal, key, sha256)?;",
        ],
    );
    assert_token_order(
        RESTORE,
        RESTORE_TYPE,
        "anchor",
        &[
            "verify_canonical_header_chain(store, genesis_hash, plan.target_block, plan.target_hash)?;",
            "if held != target",
            "check_restored_tail(store, plan.target_block).await?;",
            "store.anchor_archive_at_current_head(&tip)?;",
            ".check(block_hash, state_root,",
            ".write_atomic(self.archive_dir)?;",
        ],
    );
    assert_token_order(
        "cmd/ethrex/archive/mod.rs",
        Some("SnapshotSyncCommand"),
        "run",
        &[
            "DatadirLock::try_acquire(&datadir)?;",
            "restore.begin(&lock)?;",
            "restore.download(&mut journal).await?;",
            ".anchor(",
            "open_for_inspection(opts).await?;",
            "restore.finish()?;",
        ],
    );

    // 7c. A deep reorg MUST be durable in the main database before the archive applies it, which
    //     deletes the abandoned chain's history.
    assert_token_order(
        "crates/storage/store.rs",
        None,
        "settle_archive_reorg",
        &[
            "backend.sync_wal()?;",
            "archive.on_after_commit(reorg_heights)",
        ],
    );

    // 7d. Pruning mounted history MUST open the generation it leaves before a dry run returns,
    //     and raise the floors, then switch to it, before any file is deleted.
    assert_token_order(
        "crates/storage/history_router.rs",
        None,
        "prune_mounted_segments_below",
        &[
            "HistorySegmentRouter::open(",
            "if dry_run {",
            "stage_history_generation(datadir, &next_manifest, false)?;",
            "raise_floors(floor)?;",
            "activate_history_generation(datadir, next_manifest.generation)?;",
            "retire_superseded_generations(datadir, &next_manifest)?;",
        ],
    );

    // 8. HyperSync Instant Virtual Archive (`verify_historical_witness`) MUST cryptographically
    //    prove account inclusion/exclusion against `expected_state_root` BEFORE verifying
    //    `keccak(code) == account.code_hash` and proving storage slots against `account.storage_root`.
    assert_token_order(
        "tooling/archive/src/hypersync/witness.rs",
        None,
        "verify_historical_witness",
        &[
            "prove_path(",
            "expected_state_root",
            "keccak(code)",
            "acct.storage_root",
        ],
    );

    // 9. HyperSync 16-Shard Temporal Merkle Sweep (`verify_shard_temporal_sweep`) MUST enforce
    //    shard-nibble ownership and validate reverse-diff timelines BEFORE comparing computed
    //    shard commitments against authenticated `MERKLE_BLOCK_ROOT` summaries.
    assert_token_order(
        "tooling/archive/src/hypersync/temporal_sweep.rs",
        None,
        "verify_shard_temporal_sweep",
        &[
            "reverse_diffs_to_forward_timeline(",
            "compute_shard_subtree(",
            "extract_authenticated_shard_commitment(",
            "if cur_shard_subtree != expected_shard",
        ],
    );

    // 10. HyperSync Compact Transaction Locator (`locate_verified`) MUST independently verify the
    //     full 32-byte `tx_hash` against the canonical block body BEFORE returning a match.
    assert_token_order(
        "tooling/archive/src/hypersync/tx_locator.rs",
        Some("CompactTxLocator"),
        "locate_verified",
        &[
            "self.lookup_candidates(tx_hash)?",
            "fetch_tx_hash(cand.block_number, cand.tx_index)?",
            "actual_hash == tx_hash",
        ],
    );
}
