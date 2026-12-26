//! Fills signed orders: picks those the market can fill, finds each a route, and says what the
//! owner gets.
//!
//! The orders come in auctions as CoW Protocol sends them to solvers, see [`auction`]. Routes
//! come from whatever implements [`Quotes`]: a node with the `quote` feature.

pub mod auction;
mod solve;

pub use solve::{Limits, Quote, Quotes, Swap, solve};
