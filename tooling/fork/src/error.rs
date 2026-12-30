#![forbid(unsafe_code)]

use bytes::Bytes;
use thiserror::Error;

/// Structured errors for `ethrex fork` with explicit JSON-RPC error code mapping.
#[derive(Debug, Error)]
pub enum ForkError {
    #[error("invalid params: {0}")]
    InvalidParams(String),

    #[error("method not found: {0}")]
    MethodNotFound(String),

    #[error("execution reverted{}: {}", .reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default(), hex::encode(.data))]
    Revert { reason: Option<String>, data: Bytes },

    #[error("transaction rejected: {0}")]
    TxRejected(String),

    #[error("cryptographic RPC integrity check failed: {0}")]
    RpcIntegrity(String),

    #[error("upstream RPC error: {0}")]
    UpstreamRpc(String),

    #[error("security policy blocked request: {0}")]
    SecurityBlocked(String),

    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("VM error: {0}")]
    Vm(String),

    #[error("snapshot or branch not found: {0}")]
    NotFound(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl ForkError {
    /// Standard Ethereum JSON-RPC error code.
    pub fn rpc_code(&self) -> i64 {
        match self {
            Self::InvalidParams(_) => -32602,
            Self::MethodNotFound(_) => -32601,
            Self::Revert { .. } => 3,
            Self::TxRejected(_) => -32003,
            Self::SecurityBlocked(_) => -32001,
            Self::ResourceLimit(_) => -32005,
            Self::RpcIntegrity(_)
            | Self::UpstreamRpc(_)
            | Self::Storage(_)
            | Self::Vm(_)
            | Self::NotFound(_)
            | Self::Internal(_) => -32000,
        }
    }

    pub fn rpc_data(&self) -> Option<serde_json::Value> {
        match self {
            Self::Revert { data, .. } => Some(serde_json::Value::String(format!(
                "0x{}",
                hex::encode(data)
            ))),
            _ => None,
        }
    }
}

/// Decode Solidity `Error(string)` or `Panic(uint256)` revert payload into a human-readable message.
pub fn decode_revert_reason(data: &[u8]) -> Option<String> {
    if data.len() >= 4 && data[..4] == [0x08, 0xc3, 0x79, 0xa0] {
        // Error(string)
        if data.len() >= 68 {
            let offset = usize::try_from(u64::from_be_bytes(data[28..36].try_into().ok()?)).ok()?;
            let str_start = 4usize.checked_add(offset)?;
            if data.len() >= str_start.checked_add(32)? {
                let len = usize::try_from(u64::from_be_bytes(
                    data[str_start + 24..str_start + 32].try_into().ok()?,
                ))
                .ok()?;
                let content_start = str_start + 32;
                let content_end = content_start.checked_add(len)?;
                if data.len() >= content_end {
                    return String::from_utf8(data[content_start..content_end].to_vec()).ok();
                }
            }
        }
    } else if data.len() >= 36 && data[..4] == [0x4e, 0x48, 0x7b, 0x71] {
        // Panic(uint256)
        let code = u64::from_be_bytes(data[28..36].try_into().ok()?);
        let desc = match code {
            0x00 => "generic compiler panic",
            0x01 => "assertion failed",
            0x11 => "arithmetic overflow or underflow",
            0x12 => "division or modulo by zero",
            0x21 => "invalid enum value",
            0x22 => "incorrectly encoded storage byte array",
            0x31 => "pop on empty array",
            0x32 => "array index out of bounds",
            0x41 => "too much memory allocated",
            0x51 => "zero-initialized variable of internal function type",
            _ => "unknown panic code",
        };
        return Some(format!("Panic(0x{code:02x}: {desc})"));
    }
    None
}
