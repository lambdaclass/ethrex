use crate::types::{
    EFTest, EFTestAccessListItem, EFTestAuthorizationListTuple, EFTestPostValue, EFTests,
    TransactionExpectedException,
};
use bytes::Bytes;
use ethrex_common::{
    H256, U256,
    types::{Fork, ForkBlobSchedule},
};
use serde::{Deserialize, Deserializer};
use std::{collections::HashMap, str::FromStr};

use crate::types::{EFTestRawTransaction, EFTestTransaction};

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
                    "TransactionException.GAS_LIMIT_EXCEEDS_MAXIMUM" => {
                        TransactionExpectedException::TxMaxGasLimitExceeded
                    }
                    "TransactionException.INVALID_SIGNATURE_VRS" => {
                        TransactionExpectedException::InvalidSignatureVrs
                    }
                    "TransactionException.INVALID_CHAINID" => {
                        TransactionExpectedException::InvalidChainId
                    }
                    "TransactionException.TYPE_6_INVALID_FRAME_EXECUTION" => {
                        TransactionExpectedException::Type6InvalidFrameExecution
                    }
                    "TransactionException.TYPE_6_INVALID_FRAME_FORMAT" => {
                        TransactionExpectedException::Type6InvalidFrameFormat
                    }
                    "TransactionException.GASPRICE_OVERFLOW" => {
                        TransactionExpectedException::GasPriceOverflow
                    }
                    "TransactionException.PRIORITY_OVERFLOW" => {
                        TransactionExpectedException::PriorityOverflow
                    }
                    _other => TransactionExpectedException::Other, //TODO: Support exceptions that enter here.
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

pub fn deserialize_hex_bytes<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Ok(Bytes::from(
        hex::decode(s.trim_start_matches("0x")).map_err(|err| {
            serde::de::Error::custom(format!(
                "error decoding hex data when deserializing bytes: {err}"
            ))
        })?,
    ))
}

pub fn deserialize_hex_bytes_vec<'de, D>(deserializer: D) -> Result<Vec<Bytes>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = Vec::<String>::deserialize(deserializer)?;
    let mut ret = Vec::new();
    for s in s {
        ret.push(Bytes::from(
            hex::decode(s.trim_start_matches("0x")).map_err(|err| {
                serde::de::Error::custom(format!(
                    "error decoding hex data when deserializing bytes vec: {err}"
                ))
            })?,
        ));
    }
    Ok(ret)
}

pub fn deserialize_u256_safe<'de, D>(deserializer: D) -> Result<U256, D::Error>
where
    D: serde::Deserializer<'de>,
{
    U256::from_str(String::deserialize(deserializer)?.trim_start_matches("0x:bigint ")).map_err(
        |err| {
            serde::de::Error::custom(format!(
                "error parsing U256 when deserializing U256 safely: {err}"
            ))
        },
    )
}

/// This serializes a hexadecimal string to u64
pub fn deserialize_u64_safe<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    u64::from_str_radix(
        String::deserialize(deserializer)?.trim_start_matches("0x"),
        16,
    )
    .map_err(|err| {
        serde::de::Error::custom(format!(
            "error parsing U64 when deserializing U64 safely: {err}"
        ))
    })
}

pub fn deserialize_h256_vec_optional_safe<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<H256>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = Option::<Vec<String>>::deserialize(deserializer)?;
    match s {
        Some(s) => {
            let mut ret = Vec::new();
            for s in s {
                ret.push(H256::from_str(s.trim_start_matches("0x")).map_err(|err| {
                    serde::de::Error::custom(format!(
                        "error parsing H256 when deserializing H256 vec optional: {err}"
                    ))
                })?);
            }
            Ok(Some(ret))
        }
        None => Ok(None),
    }
}

pub fn deserialize_access_lists<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<Vec<EFTestAccessListItem>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let access_lists: Option<Vec<Option<Vec<EFTestAccessListItem>>>> =
        Option::<Vec<Option<Vec<EFTestAccessListItem>>>>::deserialize(deserializer)?;

    let mut final_access_lists: Vec<Vec<EFTestAccessListItem>> = Vec::new();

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
) -> Result<Option<Vec<EFTestAuthorizationListTuple>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let authorization_list: Option<Vec<EFTestAuthorizationListTuple>> =
        Option::<Vec<EFTestAuthorizationListTuple>>::deserialize(deserializer)?;

    Ok(authorization_list)
}

pub fn deserialize_u256_optional_safe<'de, D>(deserializer: D) -> Result<Option<U256>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = Option::<String>::deserialize(deserializer)?;
    match s {
        Some(s) => U256::from_str(s.trim_start_matches("0x:bigint "))
            .map_err(|err| {
                serde::de::Error::custom(format!(
                    "error parsing U256 when deserializing U256 safely: {err}"
                ))
            })
            .map(Some),
        None => Ok(None),
    }
}

pub fn deserialize_u256_vec_safe<'de, D>(deserializer: D) -> Result<Vec<U256>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|s| {
            U256::from_str(s.trim_start_matches("0x:bigint ")).map_err(|err| {
                serde::de::Error::custom(format!(
                    "error parsing U256 when deserializing U256 vector safely: {err}"
                ))
            })
        })
        .collect()
}
pub fn deserialize_u64_vec_safe<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|s| {
            u64::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|err| {
                serde::de::Error::custom(format!(
                    "error parsing u64 when deserializing u64 vector safely: {err}"
                ))
            })
        })
        .collect()
}

pub fn deserialize_u256_valued_hashmap_safe<'de, D>(
    deserializer: D,
) -> Result<HashMap<U256, U256>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    HashMap::<String, String>::deserialize(deserializer)?
        .iter()
        .map(|(key, value)| {
            let key = U256::from_str(key.trim_start_matches("0x:bigint ")).map_err(|err| {
                serde::de::Error::custom(format!(
                    "(key) error parsing U256 when deserializing U256 valued hashmap safely: {err}"
                ))
            })?;
            let value = U256::from_str(value.trim_start_matches("0x:bigint ")).map_err(|err| {
                serde::de::Error::custom(format!(
                    "(value) error parsing U256 when deserializing U256 valued hashmap safely: {err}"
                ))
            })?;
            Ok((key, value))
        })
        .collect()
}

pub fn deserialize_post<'de, D>(
    deserializer: D,
) -> Result<HashMap<Fork, Vec<EFTestPostValue>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let post_deserialized = HashMap::<String, Vec<EFTestPostValue>>::deserialize(deserializer)?;
    let mut post_parsed = HashMap::new();
    for (fork_str, values) in post_deserialized {
        let fork = fork_from_name(&fork_str)
            .ok_or_else(|| serde::de::Error::custom(format!("Unknown fork name: {fork_str}")))?;
        post_parsed.insert(fork, values);
    }

    Ok(post_parsed)
}

/// The fork a fixture names, for the forks a state test runs at.
fn fork_from_name(name: &str) -> Option<Fork> {
    let fork = match name {
        "Frontier" => Fork::Frontier,
        "Homestead" => Fork::Homestead,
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
        "Amsterdam" => Fork::Amsterdam,
        // The fixtures name Hegota `Bogota`.
        "Bogota" | "Hegota" => Fork::Hegota,
        "Byzantium" => Fork::Byzantium,
        "EIP158" | "SpuriousDragon" => Fork::SpuriousDragon,
        "EIP150" | "TangerineWhistle" => Fork::Tangerine,
        _ => return None,
    };
    Some(fork)
}

/// Reads the blob parameters a fixture fills each fork with, from its
/// `config.blobSchedule`. Entries for forks a state test never runs at, such as the
/// BPO forks, are left out, and a fixture without the field yields none.
fn deserialize_blob_schedule(
    config: Option<&serde_json::Value>,
) -> Result<HashMap<Fork, ForkBlobSchedule>, serde_json::Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        #[serde(with = "ethrex_common::serde_utils::u32::hex_str")]
        target: u32,
        #[serde(with = "ethrex_common::serde_utils::u32::hex_str")]
        max: u32,
        #[serde(with = "ethrex_common::serde_utils::u64::hex_str")]
        base_fee_update_fraction: u64,
    }

    let Some(schedule) = config.and_then(|config| config.get("blobSchedule")) else {
        return Ok(HashMap::new());
    };
    let entries = HashMap::<String, Entry>::deserialize(schedule)?;
    Ok(entries
        .into_iter()
        .filter_map(|(name, entry)| {
            let fork = fork_from_name(&name)?;
            Some((
                fork,
                ForkBlobSchedule {
                    target: entry.target,
                    max: entry.max,
                    base_fee_update_fraction: entry.base_fee_update_fraction,
                },
            ))
        })
        .collect())
}

impl<'de> Deserialize<'de> for EFTests {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut ef_tests = Vec::new();
        let aux: HashMap<String, HashMap<String, serde_json::Value>> =
            HashMap::deserialize(deserializer)?;

        for test_name in aux.keys() {
            let test_data = aux
                .get(test_name)
                .ok_or(serde::de::Error::missing_field("test data value"))?;

            let mut raw_tx_value = test_data
                .get("transaction")
                .ok_or(serde::de::Error::missing_field("transaction"))?
                .clone();
            // A frame transaction (EIP-8141) runs from its signed `post[].txbytes`, so its
            // priority fee is never read from here, and an invalid-transaction case sets it
            // past 2**256, where it would fail the whole file.
            if let Some(tx) = raw_tx_value.as_object_mut()
                && tx.contains_key("frames")
            {
                tx.remove("maxPriorityFeePerGas");
            }
            let raw_tx: EFTestRawTransaction =
                serde_json::from_value(raw_tx_value).map_err(|err| {
                    serde::de::Error::custom(format!(
                        "error deserializing test \"{test_name}\", \"transaction\" field: {err}"
                    ))
                })?;

            let mut transactions = HashMap::new();

            // Note that in this order of iteration, in an example tx with 2 datas, 2 gasLimit and 2 values, order would be
            // 111, 112, 121, 122, 211, 212, 221, 222
            for (data_id, data) in raw_tx.data.iter().enumerate() {
                for (gas_limit_id, gas_limit) in raw_tx.gas_limit.iter().enumerate() {
                    for (value_id, value) in raw_tx.value.iter().enumerate() {
                        let tx = EFTestTransaction {
                            data: data.clone(),
                            gas_limit: *gas_limit,
                            gas_price: raw_tx.gas_price,
                            nonce: raw_tx.nonce,
                            secret_key: raw_tx.secret_key,
                            sender: raw_tx.sender,
                            to: raw_tx.to.clone(),
                            value: *value,
                            blob_versioned_hashes: raw_tx
                                .blob_versioned_hashes
                                .clone()
                                .unwrap_or_default(),
                            max_fee_per_blob_gas: raw_tx.max_fee_per_blob_gas,
                            max_priority_fee_per_gas: raw_tx.max_priority_fee_per_gas,
                            max_fee_per_gas: raw_tx.max_fee_per_gas,
                            access_list: raw_tx
                                .access_lists
                                .clone()
                                .unwrap_or_default()
                                .get(data_id)
                                .cloned()
                                .unwrap_or_default(),
                            authorization_list: raw_tx.authorization_list.clone(),
                        };
                        transactions.insert((data_id, gas_limit_id, value_id), tx);
                    }
                }
            }

            let ef_test = EFTest {
                name: test_name.to_owned().to_owned(),
                dir: String::default(),
                _info: serde_json::from_value(
                    test_data
                        .get("_info")
                        .ok_or(serde::de::Error::missing_field("_info"))?
                        .clone(),
                )
                .map_err(|err| {
                    serde::de::Error::custom(format!(
                        "error deserializing test \"{test_name}\", \"_info\" field: {err}"
                    ))
                })?,
                env: serde_json::from_value(
                    test_data
                        .get("env")
                        .ok_or(serde::de::Error::missing_field("env"))?
                        .clone(),
                )
                .map_err(|err| {
                    serde::de::Error::custom(format!(
                        "error deserializing test \"{test_name}\", \"env\" field: {err}"
                    ))
                })?,
                post: serde_json::from_value(
                    test_data
                        .get("post")
                        .ok_or(serde::de::Error::missing_field("post"))?
                        .clone(),
                )
                .map_err(|err| {
                    serde::de::Error::custom(format!(
                        "error deserializing test \"{test_name}\", \"post\" field: {err}"
                    ))
                })?,
                pre: serde_json::from_value(
                    test_data
                        .get("pre")
                        .ok_or(serde::de::Error::missing_field("pre"))?
                        .clone(),
                )
                .map_err(|err| {
                    serde::de::Error::custom(format!(
                        "error deserializing test \"{test_name}\", \"pre\" field: {err}"
                    ))
                })?,
                transactions,
                blob_schedule: deserialize_blob_schedule(test_data.get("config")).map_err(
                    |err| {
                        serde::de::Error::custom(format!(
                            "error deserializing test \"{test_name}\", \"config\" field: {err}"
                        ))
                    },
                )?,
            };
            ef_tests.push(ef_test);
        }
        Ok(Self(ef_tests))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::EFTests;
    use ethrex_levm::EVMConfig;

    /// A one-case state fixture at Bogota, with the BPO2 blob parameters it inherits.
    fn bogota_fixture(transaction: serde_json::Value) -> serde_json::Value {
        let bpo2 = serde_json::json!({"target": "0x0e", "max": "0x15", "baseFeeUpdateFraction": "0xb24b3f"});
        serde_json::json!({
            "case": {
                "_info": {},
                "env": {
                    "currentCoinbase": "0x2adc25665018aa1fe0e6bc666dac8fc2697ff9ba",
                    "currentGasLimit": "0x07270e00",
                    "currentNumber": "0x01",
                    "currentTimestamp": "0x03e8",
                    "currentDifficulty": "0x00",
                    "currentBaseFee": "0x07",
                },
                "pre": {},
                "transaction": transaction,
                "post": {
                    "Bogota": [{
                        "hash": "0x0000000000000000000000000000000000000000000000000000000000000000",
                        "logs": "0x0000000000000000000000000000000000000000000000000000000000000000",
                        "indexes": {"data": 0, "gas": 0, "value": 0},
                        "txbytes": "0x06",
                    }],
                },
                "config": {"blobSchedule": {"BPO2": bpo2, "Amsterdam": bpo2, "Bogota": bpo2}},
            }
        })
    }

    /// A transaction whose priority fee is one past the largest 256-bit number.
    fn transaction_with_overflowing_priority_fee(with_frames: bool) -> serde_json::Value {
        let mut transaction = serde_json::json!({
            "nonce": "0x00",
            "maxPriorityFeePerGas": "0x010000000000000000000000000000000000000000000000000000000000000000",
            "gasLimit": ["0x0186a0"],
            "to": "0x00000000000000000000000000000000000000aa",
            "value": ["0x00"],
            "data": ["0x"],
            "sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
        });
        if with_frames {
            transaction["frames"] = serde_json::json!([]);
        }
        transaction
    }

    #[test]
    fn frame_transaction_priority_fee_past_u256_does_not_fail_the_file() {
        let fixture = bogota_fixture(transaction_with_overflowing_priority_fee(true));
        let tests: EFTests = serde_json::from_value(fixture).expect("frame fixture parses");
        assert_eq!(tests.0.len(), 1);
        assert!(tests.0[0].post.forks.contains_key(&Fork::Hegota));
    }

    #[test]
    fn non_frame_priority_fee_past_u256_still_fails_to_parse() {
        let fixture = bogota_fixture(transaction_with_overflowing_priority_fee(false));
        assert!(serde_json::from_value::<EFTests>(fixture).is_err());
    }

    #[test]
    fn frame_transaction_exceptions_deserialize_to_their_own_variants() {
        let parse = |value: &str| {
            deserialize_transaction_expected_exception(serde_json::Value::from(value))
                .expect("the exception string parses")
                .expect("an exception is present")
        };
        assert!(matches!(
            parse("TransactionException.TYPE_6_INVALID_FRAME_EXECUTION").as_slice(),
            [TransactionExpectedException::Type6InvalidFrameExecution]
        ));
        assert!(matches!(
            parse("TransactionException.TYPE_6_INVALID_FRAME_FORMAT").as_slice(),
            [TransactionExpectedException::Type6InvalidFrameFormat]
        ));
        assert!(matches!(
            parse("TransactionException.GASPRICE_OVERFLOW").as_slice(),
            [TransactionExpectedException::GasPriceOverflow]
        ));
        assert!(matches!(
            parse("TransactionException.PRIORITY_OVERFLOW").as_slice(),
            [TransactionExpectedException::PriorityOverflow]
        ));
        assert!(matches!(
            parse(
                "TransactionException.TYPE_6_INVALID_FRAME_FORMAT|TransactionException.GAS_LIMIT_EXCEEDS_MAXIMUM"
            )
            .as_slice(),
            [
                TransactionExpectedException::Type6InvalidFrameFormat,
                TransactionExpectedException::TxMaxGasLimitExceeded
            ]
        ));
        // An exception this runner does not list still parses, as `Other`.
        assert!(matches!(
            parse("TransactionException.TYPE_6_NOT_A_LISTED_EXCEPTION").as_slice(),
            [TransactionExpectedException::Other]
        ));
    }

    #[test]
    fn blob_schedule_comes_from_the_fixture_per_fork() {
        let mut transaction = transaction_with_overflowing_priority_fee(false);
        transaction["maxPriorityFeePerGas"] = serde_json::json!("0x05");
        let tests: EFTests = serde_json::from_value(bogota_fixture(transaction)).unwrap();
        let test = &tests.0[0];

        let hegota = test.fork_blob_schedule(Fork::Hegota);
        assert_eq!(hegota.base_fee_update_fraction, 11_684_671);
        assert_eq!(hegota.max, 21);
        // The BPO forks are not forks a state test runs at.
        assert!(!test.blob_schedule.contains_key(&Fork::BPO2));
        // A fork the fixture does not list keeps its canonical values.
        assert_eq!(
            test.fork_blob_schedule(Fork::Prague),
            EVMConfig::canonical_values(Fork::Prague)
        );
    }
}
