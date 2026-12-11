pub mod blobs;
pub mod client_version;
pub mod exchange_transition_config;
pub mod fork_choice;
pub(crate) mod in_flight;
pub mod payload;

use crate::{
    rpc::{RpcApiContext, RpcHandler},
    utils::RpcErr,
    utils::RpcRequest,
};
use serde_json::{Value, json, value::RawValue};

pub type ExchangeCapabilitiesRequest = Vec<String>;

/// List of capabilities that the execution layer client supports. Add new capabilities here.
/// More info: https://github.com/ethereum/execution-apis/blob/main/src/engine/common.md#engine_exchangecapabilities
pub const CAPABILITIES: [&str; 27] = [
    "engine_forkchoiceUpdatedV1",
    "engine_forkchoiceUpdatedV2",
    "engine_forkchoiceUpdatedV3",
    "engine_forkchoiceUpdatedV4",
    "engine_newPayloadV1",
    "engine_newPayloadV2",
    "engine_newPayloadV3",
    "engine_newPayloadV4",
    "engine_newPayloadV5",
    "engine_newPayloadWithWitnessV4",
    "engine_newPayloadWithWitnessV5",
    "engine_getPayloadV1",
    "engine_getPayloadV2",
    "engine_getPayloadV3",
    "engine_getPayloadV4",
    "engine_getPayloadV5",
    "engine_getPayloadV6",
    "engine_exchangeTransitionConfigurationV1",
    "engine_getPayloadBodiesByHashV1",
    "engine_getPayloadBodiesByRangeV1",
    "engine_getPayloadBodiesByHashV2",
    "engine_getPayloadBodiesByRangeV2",
    "engine_getBlobsV1",
    "engine_getBlobsV2",
    "engine_getBlobsV3",
    "engine_getBlobsV4",
    "engine_getClientVersionV1",
];

impl From<ExchangeCapabilitiesRequest> for RpcRequest {
    fn from(val: ExchangeCapabilitiesRequest) -> Self {
        RpcRequest::new(
            "engine_exchangeCapabilities",
            Some(vec![serde_json::json!(val)]),
        )
    }
}

impl RpcHandler for ExchangeCapabilitiesRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        let [param] = params.as_slice() else {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        serde_json::from_str(param.get()).map_err(|error| RpcErr::BadParams(error.to_string()))
    }

    async fn handle(&self, _context: RpcApiContext) -> Result<Value, RpcErr> {
        Ok(json!(CAPABILITIES))
    }
}

#[cfg(test)]
mod tests {
    use super::{CAPABILITIES, ExchangeCapabilitiesRequest};
    use crate::{rpc::RpcHandler, utils::RpcErrorMetadata};
    use serde_json::value::RawValue;

    #[test]
    fn capabilities_include_new_payload_with_witness_v4_and_v5() {
        assert!(CAPABILITIES.contains(&"engine_newPayloadWithWitnessV4"));
        assert!(CAPABILITIES.contains(&"engine_newPayloadWithWitnessV5"));
    }

    /// The response lists the Engine API methods the client supports (execution-apis
    /// common.md, engine_exchangeCapabilities, point 2), and `engine_getBlobsV4` is served.
    #[test]
    fn capabilities_include_get_blobs_v4() {
        assert!(CAPABILITIES.contains(&"engine_getBlobsV4"));
    }

    fn params(values: &[&str]) -> Option<Vec<Box<RawValue>>> {
        Some(
            values
                .iter()
                .map(|value| RawValue::from_string((*value).to_owned()).unwrap())
                .collect(),
        )
    }

    /// `engine_exchangeCapabilities` takes exactly one parameter, the consensus client's
    /// method list; any other count is `-32602: Invalid params`.
    #[test]
    fn exchange_capabilities_rejects_a_param_count_other_than_one() {
        assert!(ExchangeCapabilitiesRequest::parse(&params(&["[]"])).is_ok());
        for values in [&[][..], &["[]", "[]"][..]] {
            let error = ExchangeCapabilitiesRequest::parse(&params(values))
                .expect_err("only one parameter is accepted");
            assert_eq!(RpcErrorMetadata::from(error).code, -32602, "{values:?}");
        }
    }
}
