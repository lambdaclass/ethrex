#![cfg_attr(
    all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    feature(explicit_tail_calls, rust_preserve_none_cc)
)]
#![cfg_attr(
    all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        target_arch = "x86_64"
    ),
    feature(fn_align)
)]
#![cfg_attr(
    all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    allow(incomplete_features)
)]

//! # LEVM - Lambda EVM
//!
//! A pure Rust implementation of the Ethereum Virtual Machine.
//!
//! ## Overview
//!
//! LEVM (Lambda EVM) is ethrex's native EVM implementation, designed for:
//! - **Correctness**: Full compatibility with Ethereum consensus tests
//! - **Performance**: Optimized opcode execution and memory management
//! - **Readability**: Clean, well-documented Rust code
//! - **Extensibility**: Modular design for easy feature additions
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                           VM                                 │
//! │  ┌─────────────┐  ┌─────────────┐  ┌─────────────────────┐ │
//! │  │  CallFrame  │  │   Memory    │  │       Stack         │ │
//! │  └─────────────┘  └─────────────┘  └─────────────────────┘ │
//! │                                                             │
//! │  ┌─────────────┐  ┌─────────────┐  ┌─────────────────────┐ │
//! │  │  Substate   │  │ Precompiles │  │   Environment       │ │
//! │  └─────────────┘  └─────────────┘  └─────────────────────┘ │
//! └─────────────────────────────────────────────────────────────┘
//!                              │
//!                              ▼
//! ┌─────────────────────────────────────────────────────────────┐
//! │                    GeneralizedDatabase                       │
//! │              (Account state, storage, code)                  │
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Key Components
//!
//! - [`vm::VM`]: Main EVM execution engine
//! - [`call_frame::CallFrame`]: Execution context for each call
//! - [`memory::Memory`]: EVM memory with expansion tracking
//! - [`environment::Environment`]: Block and transaction context
//! - [`precompiles`]: Native implementations of precompiled contracts
//! - [`hooks`]: Execution hooks for pre/post-execution logic and L2-specific behavior
//!
//! ## Supported Forks
//!
//! LEVM supports post-merge Ethereum forks:
//! - Paris (The Merge), Shanghai, Cancun, Prague, Osaka
//!
//! Note: ethrex is a post-merge client and does not support pre-merge forks.
//!
//! ## Usage
//!
//! ```ignore
//! use levm::{VM, Environment};
//!
//! // Create VM with database and environment
//! let mut vm = VM::new(env, db, &tx, tracer, vm_type, &NativeCrypto);
//!
//! // Execute the transaction
//! let report = vm.execute()?;
//!
//! // Check execution result
//! if report.is_success() {
//!     println!("Gas used: {}", report.gas_used);
//! }
//! ```

pub mod basic_block;
pub mod call_frame;
pub mod constants;
pub mod db;
pub mod debug;
pub mod environment;
pub mod errors;
pub mod execution_handlers;
pub mod gas_cost;
// `run_dispatch_fast` does not exist under `perf_opcode_timings`.
#[cfg(all(test, not(feature = "perf_opcode_timings")))]
mod gas_literal_parity_tests;
pub mod hooks;
pub mod memory;
pub mod opcode_handlers;
pub mod opcode_tracer;
pub mod opcodes;
pub mod precompiles;
pub mod tracing;
pub mod utils;
pub mod validation_observer;
pub mod vm;
pub use environment::*;
pub mod account;
pub mod execute_precompile;
pub(crate) mod hash_memo;
#[cfg(feature = "perf_pc_profile")]
pub mod pc_profile;
#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) mod tco_dispatch;
#[cfg(feature = "perf_opcode_timings")]
pub mod timings;

/// Trait for stateless block validation, used by the EXECUTE precompile.
///
/// Implemented in `crates/blockchain/` to break the dependency cycle:
/// LEVM defines the trait, the blockchain crate implements it with
/// `verify_stateless_new_payload`.
pub trait StatelessValidator: Send + Sync {
    /// Validate a stateless block execution.
    ///
    /// Input: the already-decoded `StatelessInput`. The EXECUTE precompile
    /// decodes the SSZ calldata once up front (to charge gas and check L2
    /// constraints) and hands the decoded value here, so the witness is not
    /// parsed a second time.
    /// Output: SSZ-encoded `StatelessValidationResult` bytes.
    fn verify(
        &self,
        input: &ethrex_common::types::stateless_ssz::SszStatelessInput,
    ) -> Result<Vec<u8>, errors::VMError>;
}
