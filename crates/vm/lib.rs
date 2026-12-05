//! # ethrex-vm
//!
//! High-level EVM execution layer for the ethrex Ethereum client.
//!
//! ## Overview
//!
//! This crate provides a high-level abstraction over the LEVM (Lambda EVM)
//! execution engine. It wraps LEVM with additional functionality for:
//!
//! - Block and transaction execution
//! - State management via [`VmDatabase`] trait
//! - Witness generation for zkVM proving
//! - System contract handling (EIP-7002, EIP-7251)
//!
//! ## Quick Start
//!
//! ```ignore
//! use ethrex_vm::{Evm, BlockExecutionResult, ExecutionResult};
//!
//! // Create EVM with database
//! let evm = Evm::new_for_l1(db)?;
//!
//! // Execute a full block
//! let result: BlockExecutionResult = evm.execute_block(&block, &header)?;
//!
//! // Or simulate a transaction
//! let result: ExecutionResult = evm.simulate_tx_from_generic(&tx, &header)?;
//! ```
//!
//! ## Core Types
//!
//! - [`Evm`]: Main execution engine wrapping LEVM
//! - [`VmDatabase`]: Trait for state access (account state, storage, code)
//! - [`ExecutionResult`]: Transaction execution outcome (Success/Revert/Halt)
//! - [`BlockExecutionResult`]: Block execution result with receipts and requests
//! - [`GuestProgramStateWrapper`]: Thread-safe wrapper for zkVM witness state
//!
//! ## Modules
//!
//! - [`backends`]: EVM backend implementations (LEVM wrapper)
//! - [`system_contracts`]: System contract addresses by fork
//! - [`tracing`]: Call tracing support
//!
//! ## Feature Flags
//!
//! | Feature | Description |
//! |---------|-------------|
//! | `secp256k1` | Production ECDSA library (default) |
//! | `c-kzg` | C KZG implementation for EIP-4844 |
//! | `sp1` | Succinct SP1 zkVM support |
//! | `risc0` | RISC Zero zkVM support |
//! | `zisk` | Polygon ZisK zkVM support |
//! | `openvm` | OpenVM zkVM support |

mod db;
mod errors;
mod execution_result;
pub mod tracing;
mod witness_db;

pub mod backends;

/// EIP-8037 (Amsterdam+, PR #2703) per-tx 2D inclusion check. Re-exported so the
/// payload builder can enforce it with identical semantics to the validator.
pub use backends::levm::check_2d_gas_allowance;
/// Bounds the parallel Amsterdam path uses to reject an over-limit block early.
pub use backends::levm::{
    CompletedGas, EarliestBalError, block_work_budget, check_minimum_block_work,
};
pub use backends::{
    BlockExecutionResult, Evm, SimTxConfig, TxGasBreakdown, TxStatus, compute_burned_fees,
    log_gas_used_mismatch,
};
pub use db::{DynVmDatabase, VmDatabase};
pub use errors::{EvmError, SimulationTxError};
pub use ethrex_levm::StatelessValidator;
/// Sentinel emitter address for `eth_simulateV1` traceTransfers logs,
/// re-exported so callers can filter them out of receipts/blooms.
pub use ethrex_levm::constants::TRACE_TRANSFER_ADDRESS;
pub use ethrex_levm::constants::TX_BASE_COST_AMSTERDAM;
/// Structured tx-validation failures, re-exported so `eth_simulateV1` can map
/// each variant to its spec error code.
pub use ethrex_levm::errors::TxValidationError;
/// Per-tx execution outcome types, re-exported for `eth_simulateV1` call
/// result classification.
pub use ethrex_levm::errors::{ExecutionReport, TxResult};
pub use ethrex_levm::errors::{InternalError, PrecompileError, VMError};
pub use ethrex_levm::precompiles::{
    PrecompileCache, PrecompileMoves, is_precompile, precompiles_for_fork,
};
/// EIP-8037 intrinsic gas split `(regular, state)` for a transaction.
/// Re-exported for mempool / payload-builder use.
pub use ethrex_levm::utils::intrinsic_gas_dimensions;
/// EIP-7623/7976/7981 floor gas for a transaction. Re-exported so the mempool
/// can match the VM's `validate_min_gas_limit` check at admission time.
pub use ethrex_levm::utils::intrinsic_gas_floor;
pub use ethrex_levm::vm::validate_frame_signatures;
pub use execution_result::ExecutionResult;
pub use witness_db::GuestProgramStateWrapper;
pub mod system_contracts;
