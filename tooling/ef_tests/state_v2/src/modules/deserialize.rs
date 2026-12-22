use crate::modules::types::{
    AccessListItem, AuthorizationListTuple, RawPostValue, TransactionExpectedException,
};

use ethrex_common::{U256, types::Fork};
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;

pub fn deserialize_transaction_expected_exception<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<TransactionExpectedException>>, D::Error>
where
    D: Deserializer<'de>,
{
    let option: Option<String> = Option::deserialize(deserializer)?;

    if let Some(value) = option {
        let exceptions = value
            .split('|')
            .map(|s| {
                match s.trim() {
                    "TransactionException.INITCODE_SIZE_EXCEEDED" => {
                        TransactionExpectedException::InitcodeSizeExceeded
                    }
                    "TransactionException.NONCE_IS_MAX" => TransactionExpectedException::NonceIsMax,
                    "TransactionException.TYPE_3_TX_BLOB_COUNT_EXCEEDED" => {
                        TransactionExpectedException::Type3TxBlobCountExceeded
                    }
                    "TransactionException.TYPE_3_TX_ZERO_BLOBS" => {
                        TransactionExpectedException::Type3TxZeroBlobs
                    }
                    "TransactionException.TYPE_3_TX_CONTRACT_CREATION" => {
                        TransactionExpectedException::Type3TxContractCreation
                    }
                    "TransactionException.TYPE_3_TX_INVALID_BLOB_VERSIONED_HASH" => {
                        TransactionExpectedException::Type3TxInvalidBlobVersionedHash
                    }
                    "TransactionException.INTRINSIC_GAS_TOO_LOW" => {
                        TransactionExpectedException::IntrinsicGasTooLow
                    }
                    "TransactionException.INTRINSIC_GAS_BELOW_FLOOR_GAS_COST" => {
                        TransactionExpectedException::IntrinsicGasBelowFloorGasCost
                    }
                    "TransactionException.INSUFFICIENT_ACCOUNT_FUNDS" => {
                        TransactionExpectedException::InsufficientAccountFunds
                    }
                    "TransactionException.SENDER_NOT_EOA" => {
                        TransactionExpectedException::SenderNotEoa
                    }
                    "TransactionException.PRIORITY_GREATER_THAN_MAX_FEE_PER_GAS" => {
                        TransactionExpectedException::PriorityGreaterThanMaxFeePerGas
                    }
                    "TransactionException.GAS_ALLOWANCE_EXCEEDED" => {
                        TransactionExpectedException::GasAllowanceExceeded
                    }
                    "TransactionException.INSUFFICIENT_MAX_FEE_PER_GAS" => {
                        TransactionExpectedException::InsufficientMaxFeePerGas
                    }
                    "TransactionException.RLP_INVALID_VALUE" => {
                        TransactionExpectedException::RlpInvalidValue
                    }
                    "TransactionException.GASLIMIT_PRICE_PRODUCT_OVERFLOW" => {
                        TransactionExpectedException::GasLimitPriceProductOverflow
                    }
                    "TransactionException.TYPE_3_TX_PRE_FORK" => {
                        TransactionExpectedException::Type3TxPreFork
                    }
                    "TransactionException.TYPE_4_TX_CONTRACT_CREATION" => {
                        TransactionExpectedException::Type4TxContractCreation
                    }
                    "TransactionException.INSUFFICIENT_MAX_FEE_PER_BLOB_GAS" => {
                        TransactionExpectedException::InsufficientMaxFeePerBlobGas
                    }
                    "TransactionException.INVALID_SIGNATURE_VRS" => {
                        TransactionExpectedException::InvalidSignatureVrs
                    }
                    "TransactionException.INVALID_CHAINID" => {
                        TransactionExpectedException::InvalidChainId
                    }
                    "TransactionException.GAS_LIMIT_EXCEEDS_MAXIMUM" => {
                        TransactionExpectedException::TxMaxGasLimitExceeded
                    }
                    "TransactionException.NONCE_MISMATCH_TOO_LOW" => {
                        TransactionExpectedException::NonceMismatchTooLow
                    }
                    "TransactionException.NONCE_MISMATCH_TOO_HIGH" => {
                        TransactionExpectedException::NonceMismatchTooHigh
                    }
                    // More blobs than a block holds, not only than a transaction may carry.
                    "TransactionException.TYPE_3_TX_MAX_BLOB_GAS_ALLOWANCE_EXCEEDED" => {
                        TransactionExpectedException::Type3TxMaxBlobGasAllowanceExceeded
                    }
                    "TransactionException.TYPE_4_TX_PRE_FORK" => {
                        TransactionExpectedException::Type4TxPreFork
                    }
                    "TransactionException.TYPE_4_EMPTY_AUTHORIZATION_LIST" => {
                        TransactionExpectedException::Type4EmptyAuthorizationList
                    }
                    "TransactionException.TYPE_6_INVALID_FRAME_EXECUTION" => {
                        TransactionExpectedException::Type6InvalidFrameExecution
                    }
                    "TransactionException.TYPE_6_INVALID_FRAME_FORMAT" => {
                        TransactionExpectedException::Type6InvalidFrameFormat
                    }
                    "TransactionException.TYPE_6_FIELD_WIDTH_EXCEEDED" => {
                        TransactionExpectedException::Type6FieldWidthExceeded
                    }
                    "TransactionException.GASPRICE_OVERFLOW" => {
                        TransactionExpectedException::GasPriceOverflow
                    }
                    "TransactionException.PRIORITY_OVERFLOW" => {
                        TransactionExpectedException::PriorityOverflow
                    }
                    other => TransactionExpectedException::Unsupported(other.to_string()),
                }
            })
            .collect();

        Ok(Some(exceptions))
    } else {
        Ok(None)
    }
}

pub fn deserialize_ef_post_value_indexes<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, U256>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let aux: HashMap<String, u64> = HashMap::deserialize(deserializer)?;
    let indexes = aux
        .iter()
        .map(|(key, value)| (key.clone(), U256::from(*value)))
        .collect();
    Ok(indexes)
}

pub fn deserialize_access_lists<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<Vec<AccessListItem>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let access_lists: Option<Vec<Option<Vec<AccessListItem>>>> =
        Option::<Vec<Option<Vec<AccessListItem>>>>::deserialize(deserializer)?;

    let mut final_access_lists: Vec<Vec<AccessListItem>> = Vec::new();

    if let Some(access_lists) = access_lists {
        for access_list in access_lists {
            // Treat `null` as an empty vector
            final_access_lists.push(access_list.unwrap_or_default());
        }
    }

    Ok(Some(final_access_lists))
}

pub fn deserialize_authorization_lists<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<AuthorizationListTuple>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let authorization_list: Option<Vec<AuthorizationListTuple>> =
        Option::<Vec<AuthorizationListTuple>>::deserialize(deserializer)?;

    Ok(authorization_list)
}

pub fn deserialize_post<'de, D>(
    deserializer: D,
) -> Result<HashMap<Fork, Vec<RawPostValue>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let post_deserialized = HashMap::<String, Vec<RawPostValue>>::deserialize(deserializer)?;
    let mut post_parsed = HashMap::new();
    for (fork_str, values) in post_deserialized {
        // Keep names in sync with the `Fork` enum in `crates/common/types/genesis.rs`.
        // An unknown fork name is a hard error so that newly-emitted fixture forks
        // surface as a build break (forcing a deserializer/Fork update), rather than
        // silently dropping test coverage.
        let fork = match fork_str.as_str() {
            "Frontier" => Fork::Frontier,
            "Homestead" => Fork::Homestead,
            "EIP150" | "TangerineWhistle" => Fork::Tangerine,
            "EIP158" | "SpuriousDragon" => Fork::SpuriousDragon,
            "Byzantium" => Fork::Byzantium,
            "Constantinople" => Fork::Constantinople,
            "ConstantinopleFix" | "Petersburg" => Fork::Petersburg,
            "Istanbul" => Fork::Istanbul,
            "Berlin" => Fork::Berlin,
            "London" => Fork::London,
            "Paris" | "Merge" => Fork::Paris,
            "Shanghai" => Fork::Shanghai,
            "Cancun" => Fork::Cancun,
            "Prague" => Fork::Prague,
            "Osaka" => Fork::Osaka,
            "BPO1" => Fork::BPO1,
            "BPO2" => Fork::BPO2,
            "BPO3" => Fork::BPO3,
            "BPO4" => Fork::BPO4,
            "BPO5" => Fork::BPO5,
            "Amsterdam" => Fork::Amsterdam,
            // The fixtures name Hegota `Bogota`.
            "Bogota" | "Hegota" => Fork::Hegota,
            other => {
                return Err(serde::de::Error::custom(format!(
                    "Unknown fork name: {other}",
                )));
            }
        };
        // Two names of one fork (`Paris` and `Merge`, ...) would otherwise overwrite each
        // other's cases in hash-map order; geth runs both lists, so refuse rather than drop one.
        if post_parsed.insert(fork, values).is_some() {
            return Err(serde::de::Error::custom(format!(
                "post lists {fork:?} under two names; split the fixture",
            )));
        }
    }

    Ok(post_parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_with_two_names_of_one_fork_is_refused() {
        let parse = |json: &str| {
            deserialize_post(&mut serde_json::Deserializer::from_str(json)).map(|post| post.len())
        };
        assert_eq!(parse(r#"{"Paris": [], "Shanghai": []}"#).unwrap(), 2);
        let err = parse(r#"{"Paris": [], "Merge": []}"#).unwrap_err();
        assert!(err.to_string().contains("under two names"), "{err}");
    }

    /// Every exception with an error of its own is read as itself, alone or as one of several,
    /// and any other keeps its name, which the failure of its test then shows.
    #[test]
    fn expected_exceptions_are_read_by_their_names() {
        use TransactionExpectedException::*;
        let parse = |names: &str| {
            let json = serde_json::to_string(names).unwrap();
            deserialize_transaction_expected_exception(&mut serde_json::Deserializer::from_str(
                &json,
            ))
            .unwrap()
            .unwrap()
        };
        for (name, exception) in [
            ("GAS_LIMIT_EXCEEDS_MAXIMUM", TxMaxGasLimitExceeded),
            ("NONCE_MISMATCH_TOO_LOW", NonceMismatchTooLow),
            ("NONCE_MISMATCH_TOO_HIGH", NonceMismatchTooHigh),
            ("TYPE_3_TX_BLOB_COUNT_EXCEEDED", Type3TxBlobCountExceeded),
            (
                "TYPE_3_TX_MAX_BLOB_GAS_ALLOWANCE_EXCEEDED",
                Type3TxMaxBlobGasAllowanceExceeded,
            ),
            ("TYPE_4_TX_PRE_FORK", Type4TxPreFork),
            (
                "TYPE_4_EMPTY_AUTHORIZATION_LIST",
                Type4EmptyAuthorizationList,
            ),
            ("TYPE_6_INVALID_FRAME_EXECUTION", Type6InvalidFrameExecution),
            ("TYPE_6_INVALID_FRAME_FORMAT", Type6InvalidFrameFormat),
            ("TYPE_6_FIELD_WIDTH_EXCEEDED", Type6FieldWidthExceeded),
            ("GASPRICE_OVERFLOW", GasPriceOverflow),
            ("PRIORITY_OVERFLOW", PriorityOverflow),
        ] {
            assert_eq!(parse(&format!("TransactionException.{name}")), [exception]);
        }
        let unlisted = "TransactionException.NOT_A_LISTED_EXCEPTION";
        assert_eq!(
            parse(&format!("TransactionException.NONCE_IS_MAX|{unlisted}")),
            [NonceIsMax, Unsupported(unlisted.to_string())]
        );
    }

    #[test]
    fn hegota_is_read_by_either_of_its_names() {
        for name in ["Hegota", "Bogota"] {
            let json = format!(r#"{{"Amsterdam": [], "{name}": []}}"#);
            let post = deserialize_post(&mut serde_json::Deserializer::from_str(&json)).unwrap();
            assert!(post.contains_key(&Fork::Hegota), "{name}");
            assert_eq!(post.len(), 2, "{name}");
        }
    }
}
