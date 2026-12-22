use super::payload::{PayloadStatus, PayloadStatusSortedKeys};
use ethrex_common::{Address, H256, serde_utils, types::Withdrawal};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkChoiceState {
    #[allow(unused)]
    pub head_block_hash: H256,
    pub safe_block_hash: H256,
    pub finalized_block_hash: H256,
}

#[derive(Debug, Deserialize, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(unused)]
pub struct PayloadAttributesV3 {
    #[serde(with = "serde_utils::u64::quantity")]
    pub timestamp: u64,
    pub prev_randao: H256,
    pub suggested_fee_recipient: Address,
    pub withdrawals: Option<Vec<Withdrawal>>,
    pub parent_beacon_block_root: Option<H256>,
}

#[derive(Debug, Deserialize, Default, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
#[allow(unused)]
pub struct PayloadAttributesV4 {
    #[serde(with = "serde_utils::u64::quantity")]
    pub timestamp: u64,
    pub prev_randao: H256,
    pub suggested_fee_recipient: Address,
    pub withdrawals: Option<Vec<Withdrawal>>,
    pub parent_beacon_block_root: Option<H256>,
    #[serde(with = "serde_utils::u64::quantity")]
    pub slot_number: u64,
    // execution-apis#796: CL-supplied target gas limit for local payload
    // building. Required on V4; an absent field fails deserialization and the
    // FCUv4 request is rejected (see `parse_v4`).
    #[serde(with = "serde_utils::u64::quantity")]
    pub target_gas_limit: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkChoiceResponse {
    pub payload_status: PayloadStatus,
    #[serde(with = "serde_utils::u64::hex_str_opt_padded")]
    pub payload_id: Option<u64>,
}

impl ForkChoiceResponse {
    pub fn set_id(&mut self, id: u64) {
        self.payload_id = Some(id)
    }
}

impl From<PayloadStatus> for ForkChoiceResponse {
    fn from(value: PayloadStatus) -> Self {
        Self {
            payload_status: value,
            payload_id: None,
        }
    }
}

/// A [`ForkChoiceResponse`] written with its keys in alphabetical order, at every level, the
/// order a JSON tree (`serde_json::Value`) writes an object's keys in: its bytes are the
/// ones the response gets when turned into such a tree first, without the tree being built.
#[derive(Debug)]
pub(crate) struct ForkChoiceResponseSortedKeys(pub ForkChoiceResponse);

impl Serialize for ForkChoiceResponseSortedKeys {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        /// The payload id as [`ForkChoiceResponse`] writes it.
        struct PayloadId(Option<u64>);

        impl Serialize for PayloadId {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serde_utils::u64::hex_str_opt_padded::serialize(&self.0, serializer)
            }
        }

        let response = &self.0;
        let mut object = serializer.serialize_struct("ForkChoiceResponse", 2)?;
        object.serialize_field("payloadId", &PayloadId(response.payload_id))?;
        object.serialize_field(
            "payloadStatus",
            &PayloadStatusSortedKeys(&response.payload_status),
        )?;
        object.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::payload::PayloadValidationStatus;
    use ethrex_common::Bytes;

    /// The response written with sorted keys SHALL be byte for byte the response turned
    /// into a JSON tree and written, for every status, with and without a payload id and
    /// each optional status field.
    #[test]
    fn sorted_key_response_matches_the_json_tree() {
        let statuses = [
            PayloadValidationStatus::Valid,
            PayloadValidationStatus::Invalid,
            PayloadValidationStatus::Syncing,
            PayloadValidationStatus::Accepted,
        ];
        for status in statuses {
            for payload_id in [None, Some(0), Some(0x0123_4567_89ab_cdef), Some(u64::MAX)] {
                for latest_valid_hash in [None, Some(H256::repeat_byte(0xab))] {
                    for validation_error in [None, Some("bad \"block\"\n\u{1}é".to_string())] {
                        for witness in [None, Some(Bytes::from_static(&[1, 2]))] {
                            let response = ForkChoiceResponse {
                                payload_status: PayloadStatus {
                                    status: status.clone(),
                                    latest_valid_hash,
                                    validation_error: validation_error.clone(),
                                    witness,
                                },
                                payload_id,
                            };
                            let tree = serde_json::to_value(&response).unwrap();
                            assert_eq!(
                                serde_json::to_vec(&ForkChoiceResponseSortedKeys(response))
                                    .unwrap(),
                                serde_json::to_vec(&tree).unwrap(),
                                "{tree}"
                            );
                        }
                    }
                }
            }
        }
    }
}
