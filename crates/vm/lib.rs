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
    set_ethrexdb_tight_stream_default, set_persistent_worker_start_hook, warm_up_execution_runtime,
};
pub use backends::{
    BlockExecutionResult, Evm, ParentHashWrite, SimTxConfig, TxGasBreakdown, TxStatus,
    compute_burned_fees, log_gas_used_mismatch,
};
pub use db::{DynVmDatabase, VmAccountStateWithRootHint, VmDatabase, VmStorageRootHint};
pub use errors::{EvmError, SimulationTxError};
pub use ethrex_levm::StatelessValidator;
pub use ethrex_levm::basic_block;
/// Allocator-rounded retained heap size estimators shared with stateless witness accounting.
pub use ethrex_levm::db::{
    alloc_size_bound, bytes_heap_bytes, code_heap_bytes, hash_map_table_bytes,
};

/// Returns `true` when LEVM selects `run_dispatch_tco` (with the 7 in-place TCO fusions)
/// on `Fork::Shanghai+`, and `false` when it selects `run_dispatch_fast` (compiled BB-IR).
#[inline]
pub const fn levm_uses_tco_on_shanghai() -> bool {
    cfg!(all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
}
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
    EXECUTE, PRECOMPILES, PrecompileCache, PrecompileMoves, is_precompile, precompiles_for_fork,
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
