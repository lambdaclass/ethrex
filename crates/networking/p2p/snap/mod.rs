//! Snap Sync Protocol Implementation
//!
//! This module contains the snap sync protocol implementation including
//! server-side request processing and client-side request methods.
//! The snap protocol enables fast state synchronization by requesting
//! account ranges, storage ranges, bytecodes, and trie nodes.
//!
//! ## Module Structure
//!
//! - `server`: Server-side request processing functions
//! - `client`: Client-side request methods for PeerHandler
//! - `constants`: Protocol constants and configuration values
//! - `error`: Unified error types for snap protocol operations

pub mod async_fs;
pub mod client;
pub mod constants;
pub mod error;
pub mod peer_scheduler;
mod server;
pub(crate) mod stall_probe;
pub mod telemetry;
#[cfg(test)]
#[cfg_attr(not(feature = "ethrexdb"), allow(dead_code))]
pub(crate) mod test_faults;

use bytes::Bytes;

// Re-export public server functions
pub use server::{
    MAX_SERVE_LOOKUPS, SnapServingLimiter, process_account_range_request,
    process_account_range_request_bounded, process_byte_codes_request,
    process_byte_codes_request_bounded, process_storage_ranges_request,
    process_storage_ranges_request_bounded, process_trie_nodes_request,
    process_trie_nodes_request_bounded, run_snap_blocking,
};

// Re-export error types
pub use error::{DumpError, SnapError};

// Re-export client types and functions
pub use client::{
    RequestMetadata, RequestStorageTrieNodesError, request_account_range, request_bytecodes,
    request_state_trienodes, request_storage_ranges, request_storage_trienodes,
};
pub(crate) use client::{request_bytecodes_speculative_streaming, request_bytecodes_streaming};

// Helper to convert proof to RLP-encodable format
#[inline]
pub(crate) fn proof_to_encodable(proof: Vec<Vec<u8>>) -> Vec<Bytes> {
    proof.into_iter().map(Bytes::from).collect()
}

// Helper to obtain proof from RLP-encodable format
#[inline]
pub(crate) fn encodable_to_proof(proof: &[Bytes]) -> Vec<Vec<u8>> {
    proof.iter().map(|bytes| bytes.to_vec()).collect()
}
