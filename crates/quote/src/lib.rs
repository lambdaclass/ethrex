//! Exact native swap quotes. Every result must equal the contract's, to the last wei.
//!
//! This crate knows nothing about the node: callers load pool state and hand it over.

pub mod ekubo;
pub mod fluid;
mod limit;
pub mod math;
pub mod route;
pub mod sampled;
pub mod stable;
pub mod stream;
pub mod v2;
pub mod v3;
mod wire;

pub use ekubo::EkuboPool;
pub use fluid::FluidPool;
pub use route::{AnyPool, Edge, Leg, Route, rate, resting_prices, route, route_that_fits};
pub use sampled::SampledPool;
pub use stable::StablePool;
pub use v2::V2Pool;
pub use v3::V3Pool;
