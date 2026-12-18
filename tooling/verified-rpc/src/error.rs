#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

use bytes::Bytes;
use thiserror::Error;

/// Errors returned by [`crate::VerifiedRpcClient`], proof verifiers, local LEVM execution, and
/// the optional read-only verified JSON-RPC proxy.
#[derive(Debug, Error)]
pub enum VerifiedRpcError {
    #[error("block header integrity error: {0}")]
    HeaderMismatch(String),

    #[error("MPT proof integrity error: {0}")]
    ProofIntegrity(String),

    #[error("bytecode integrity error: {0}")]
    BytecodeMismatch(String),

    #[error("upstream RPC protocol error: {0}")]
    RpcResponse(String),

    #[error("upstream RPC transport error: {0}")]
    Transport(String),

    #[error("local LEVM execution error: {0}")]
    Vm(String),

    #[error("{reason}")]
    Revert { reason: String, data: Bytes },

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("proxy server error: {0}")]
    Proxy(String),
}
