//! Exact native swap quotes. Every result must equal the contract's, to the last wei.
//!
//! This crate knows nothing about the node: callers load pool state and hand it over.

pub mod math;
pub mod split;
pub mod v2;
pub mod v3;

pub use split::{AnyPool, Leg, Split, split};
pub use v2::V2Pool;
pub use v3::V3Pool;
