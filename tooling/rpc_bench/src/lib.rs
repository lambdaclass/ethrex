//! Open-loop JSON-RPC and WebSocket load generator for ethrex.
//!
//! - [`harvest`] builds a validated workload from a synced node;
//! - [`bench`] replays it open-loop over HTTP/1.1, HTTP/2 or IPC, as a rate sweep or a
//!   weighted production mix, while watching the node's Engine API latency;
//! - [`ws`] measures subscription fan-out and head-of-line blocking;
//! - [`compare`] puts two reports side by side.

pub mod bench;
pub mod cli;
pub mod client;
pub mod compare;
pub mod engine_metrics;
pub mod harvest;
pub mod jsonrpc;
pub mod prng;
pub mod report;
pub mod schedule;
pub mod stats;
pub mod transport;
pub mod workload;
pub mod ws;
