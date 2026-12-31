use crate::utils::RpcErrorMetadata;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Error deserializing config from env: {0}")]
    ConfigDeserializationError(#[from] envy::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum EngineClientError {
    #[error("Error sending request {0}")]
    RequestError(String),
    #[error("reqwest error: {0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("Auth failed: {0}")]
    Unauthorized(String),
    #[error("Request rejected with HTTP {0}: {1}")]
    Rejected(reqwest::StatusCode, String),
    #[error("{0}")]
    FailedDuringExchangeCapabilities(#[from] ExchangeCapabilitiesError),
    #[error("{0}")]
    FailedDuringForkChoiceUpdate(#[from] ForkChoiceUpdatedError),
    #[error("{0}")]
    FailedDuringGetPayload(#[from] GetPayloadError),
    #[error("{0}")]
    FailedDuringNewPayload(#[from] NewPayloadError),
    #[error("EngineClient failed to prepare JWT: {0}")]
    FailedToGetSystemTime(#[from] std::time::SystemTimeError),
    #[error("EngineClient failed to decode JWT secret: {0}")]
    FailedToDecodeJWTSecret(String),
    #[error("EngineClient failed to encode JWT: {0}")]
    FailedToEncodeJWT(#[from] jsonwebtoken::errors::Error),
    #[error("EngineClient failed read secret: {0}")]
    FailedToReadSecret(#[from] std::io::Error),
    #[error("EngineClient failed to serialize request body: {0}")]
    FailedToSerializeRequestBody(String),
    #[error("EngineClient System Failed after: {0}")]
    SystemFailed(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ExchangeCapabilitiesError {
    #[error("{0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("{0}")]
    SerdeJSONError(#[from] serde_json::Error),
    #[error("{0}")]
    RPCError(String),
    #[error("{0}")]
    ParseIntError(#[from] std::num::ParseIntError),
}

#[derive(Debug, thiserror::Error)]
pub enum ForkChoiceUpdatedError {
    #[error("{0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("{0}")]
    SerdeJSONError(#[from] serde_json::Error),
    #[error("{0}")]
    RPCError(String),
    /// `-38006`: the reorg is deeper than the node can go. Its head did not move.
    #[error("{0}")]
    TooDeepReorg(String),
    #[error("{0}")]
    ParseIntError(#[from] std::num::ParseIntError),
    #[error("{0}")]
    ConversionError(String),
}

#[derive(Debug, thiserror::Error)]
pub enum GetPayloadError {
    #[error("{0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("{0}")]
    SerdeJSONError(#[from] serde_json::Error),
    #[error("{0}")]
    RPCError(String),
    #[error("{0}")]
    ParseIntError(#[from] std::num::ParseIntError),
}

#[derive(Debug, thiserror::Error)]
pub enum NewPayloadError {
    #[error("{0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("{0}")]
    SerdeJSONError(#[from] serde_json::Error),
    #[error("{0}")]
    RPCError(String),
    #[error("{0}")]
    ParseIntError(#[from] std::num::ParseIntError),
}

impl From<RpcErrorMetadata> for ForkChoiceUpdatedError {
    fn from(error: RpcErrorMetadata) -> Self {
        let message = match error.data {
            Some(data) => format!("{}: {data:?}", error.message),
            None => error.message,
        };
        match error.code {
            -38006 => Self::TooDeepReorg(message),
            _ => Self::RPCError(message),
        }
    }
}
