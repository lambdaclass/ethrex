use ethrex_common::serde_utils::is_data;
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    rpc::{ClientVersion, RpcApiContext, RpcHandler},
    utils::RpcErr,
};

/// Client version information as defined in the Engine API specification.
///
/// This structure identifies a client implementation with a standardized format
/// that includes both human-readable and machine-readable fields.
///
/// See: https://github.com/ethereum/execution-apis/blob/main/src/engine/identification.md
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientVersionV1 {
    /// Two-letter client code (e.g., "GE" for go-ethereum, "NM" for nethermind).
    /// Ethrex uses "EX".
    #[serde(deserialize_with = "deserialize_code")]
    pub code: String,
    /// Human-readable name of the client (e.g., "ethrex", "go-ethereum").
    pub name: String,
    /// Version string of the client (e.g., "v0.1.0", "1.0.0-alpha.1").
    pub version: String,
    /// First four bytes of the latest commit hash, as `DATA` (e.g., "0xfa4ff922").
    #[serde(deserialize_with = "deserialize_commit")]
    pub commit: String,
}

/// Any two ASCII letters: a client the specification reserves no code for picks its own.
fn deserialize_code<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let code = String::deserialize(deserializer)?;
    if code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        Ok(code)
    } else {
        Err(D::Error::custom("code must be two letters"))
    }
}

/// `DATA`, 4 bytes.
fn deserialize_commit<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let commit = String::deserialize(deserializer)?;
    if commit.len() == "0x".len() + 2 * 4 && is_data(&commit) {
        Ok(commit)
    } else {
        Err(D::Error::custom("commit must be 4 bytes of hex data"))
    }
}

impl ClientVersionV1 {
    /// Creates a new ClientVersionV1 for the ethrex client from the ClientVersion struct.
    pub fn from_client_version(cv: &ClientVersion) -> Self {
        Self {
            code: "EX".to_string(),
            name: cv.name.clone(),
            version: format!("v{}", cv.version),
            commit: commit_data(&cv.commit),
        }
    }
}

/// The first four bytes of `commit` as `DATA, 4 bytes`: `0x` and eight lowercase hex
/// digits (execution-apis identification.md, `ClientVersionV1`; common.md, "Encoding":
/// `DATA` is 0x-prefixed). A commit that does not start with eight hex digits, as in a
/// build without git metadata, is reported as zero rather than as malformed `DATA`.
fn commit_data(commit: &str) -> String {
    let digits = commit.strip_prefix("0x").unwrap_or(commit);
    match digits.get(..8) {
        Some(first_four_bytes)
            if first_four_bytes
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()) =>
        {
            format!("0x{}", first_four_bytes.to_ascii_lowercase())
        }
        _ => "0x00000000".to_string(),
    }
}

/// Request handler for `engine_getClientVersionV1`.
///
/// This method allows consensus and execution layer clients to exchange version
/// information. The execution client returns its own version information in response.
#[derive(Debug)]
pub struct GetClientVersionV1Request {
    /// The consensus client's version information (provided as input parameter).
    #[allow(dead_code)]
    consensus_client: ClientVersionV1,
}

impl std::fmt::Display for GetClientVersionV1Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GetClientVersionV1Request {{ consensus_client: {} {} {} }}",
            self.consensus_client.code, self.consensus_client.name, self.consensus_client.version
        )
    }
}

impl RpcHandler for GetClientVersionV1Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        }
        // Serde would also read the structure from an array of its values in field order. The
        // parameter is valid JSON, so an object is exactly a text starting with `{`.
        let text = params[0].get();
        if !text.trim_start().starts_with('{') {
            return Err(RpcErr::BadParams(
                "ClientVersionV1 must be a JSON object".to_owned(),
            ));
        }
        let consensus_client: ClientVersionV1 = serde_json::from_str(text)?;
        Ok(GetClientVersionV1Request { consensus_client })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Requested engine_getClientVersionV1: {self}");

        // Return an array with a single ClientVersionV1 for this execution client.
        // When connected to multiple execution clients via a multiplexer, the multiplexer
        // would concatenate responses, but ethrex is a single client.
        let client_version =
            ClientVersionV1::from_client_version(&context.node_data.client_version);

        serde_json::to_value(vec![client_version])
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }
}
