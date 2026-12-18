#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! # `ethrex-verified-rpc` — Zero-Trust Cryptographically Verified Ethereum RPC
//!
//! Independently verifies every Ethereum state read (`eth_getBalance`, `eth_getTransactionCount`,
//! `eth_getStorageAt`, `eth_getCode`, `BLOCKHASH`) and executes `eth_call` locally inside
//! pure-Rust `LEVM` against a single trusted block header (`block_hash` or `state_root`), with
//! **zero trust in the upstream JSON-RPC server**.
//!
//! ## Security Guarantees
//! - Every account read is verified via Yellow Paper Appendix D / EIP-1186 MPT proofs against
//!   `header.state_root`, with every JSON field cross-checked against the proven `AccountState`.
//! - Every storage read is verified via MPT proof against the proven `account.storage_root`,
//!   rejecting non-canonical RLP, truncated/corrupted nodes, and explicit zero leaves.
//! - Every contract bytecode fetch is verified via `keccak256(code) == account.code_hash`.
//! - Every block header fetched by hash is verified via `keccak256(rlp(header)) == trusted_hash`.
//! - Fails closed (`Err(VerifiedRpcError::...)`) on any mismatch, tampering, or malformed proof.

pub mod client;
pub mod error;
pub mod evm;
pub mod proxy;
pub mod verify;

pub use client::{
    DEFAULT_RPC_TIMEOUT, MAX_BATCH_SLOTS, MAX_BYTECODE_BYTES, MAX_RPC_RESPONSE_BYTES, ProofSummary,
    VerifiedRpcClient, VerifiedRpcConfig, chain_config_for_hardfork, mainnet_chain_config,
    validate_http_url,
};
pub use error::VerifiedRpcError;
pub use evm::{MAX_CALL_GAS, VerifiedCallOutput, VerifiedVmDatabase, decode_revert_reason};
pub use proxy::{VerifiedProxyHandle, start_verified_proxy};
pub use verify::{
    MAX_MPT_NODE_BYTES, MAX_MPT_PROOF_NODES, parse_hex_address, parse_hex_bytes, parse_hex_h256,
    parse_hex_slot_key, parse_hex_u64, parse_hex_u256, parse_rpc_block_header,
    verify_account_proof, verify_block_header_hash, verify_bytecode, verify_storage_proof,
};
