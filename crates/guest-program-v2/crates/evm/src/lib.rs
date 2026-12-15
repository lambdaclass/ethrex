//! The EVM: the interpreter for one frame, generic over the fork; the state overlay and the
//! transaction layer around it; and the evm-test vectors (state tests and bare frames) that the
//! host tests and the ZisK guest's `evm-test` build parse and run with the same code.
#![cfg_attr(not(test), no_std)]
// The threaded interpreter's hand-offs are guaranteed tail calls on ZisK, whose pinned toolchain
// has the feature.
#![cfg_attr(
    all(target_os = "zkvm", target_vendor = "zisk"),
    feature(explicit_tail_calls),
    allow(incomplete_features)
)]

extern crate alloc;

pub mod arith;
pub mod bal;
mod bal_order;
mod bitwise;
pub mod code;
pub mod delegation;
pub mod environment;
pub mod execution;
pub mod fork;
mod frames;
pub mod gas;
pub mod interpreter;
pub mod logs;
pub mod memory;
pub mod precompiles;
pub mod state;
pub mod storage;
mod system;
pub mod test_vector;
pub mod transaction;

#[cfg(test)]
#[global_allocator]
static HEAP: primitives::testing::CountingAlloc = primitives::testing::CountingAlloc;
