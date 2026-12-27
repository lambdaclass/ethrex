use ethrex_common::{H256, U256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use tracing::{debug, warn};

use crate::{
    rpc::{RpcApiContext, RpcHandler},
    utils::RpcErr,
};

/// The terminal total difficulty both layers send while none is decided: `2^256 - 2^10`
/// (execution-apis `paris.md`, `engine_exchangeTransitionConfigurationV1`, step 7).
pub const UNDECIDED_TERMINAL_TOTAL_DIFFICULTY: U256 =
    U256([0xffff_ffff_ffff_fc00, u64::MAX, u64::MAX, u64::MAX]);

/// `TransitionConfigurationV1`: its three fields, each once and in the Engine API encoding. A
/// missing or repeated field, or a value off its encoding, is an invalid parameter.
/// Other fields are ignored: the schema does not close the object
/// (`additionalProperties`), so a newer consensus client may send more.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeTransitionConfigPayload {
    #[serde(with = "quantity_u256")]
    terminal_total_difficulty: U256,
    #[serde(with = "hash32")]
    terminal_block_hash: H256,
    #[serde(with = "quantity_u64")]
    terminal_block_number: u64,
}

impl ExchangeTransitionConfigPayload {
    /// The settings this node answers with (EIP-3675, client software configuration): its
    /// terminal total difficulty, or [`UNDECIDED_TERMINAL_TOTAL_DIFFICULTY`] when its chain
    /// configuration sets none, and no terminal block, since the node has no terminal block
    /// hash setting.
    fn configured(terminal_total_difficulty: Option<U256>) -> Self {
        Self {
            terminal_total_difficulty: terminal_total_difficulty
                .unwrap_or(UNDECIDED_TERMINAL_TOTAL_DIFFICULTY),
            terminal_block_hash: H256::zero(),
            terminal_block_number: 0,
        }
    }
}

/// The digits of a `QUANTITY` below `2^bits`, written as the Engine API's encoding rule
/// `^0x(?:0|(?:[a-fA-F1-9][a-fA-F0-9]*))$` asks (execution-apis `common.md`): a lowercase
/// `0x` prefix, hex digits of either case, no leading zero, and at most `bits / 4` digits.
fn quantity_digits(text: &str, bits: usize) -> Option<&str> {
    text.strip_prefix("0x").filter(|digits| {
        !digits.is_empty()
            && digits.len() <= bits / 4
            && digits.bytes().all(|b| b.is_ascii_hexdigit())
            && (*digits == "0" || !digits.starts_with('0'))
    })
}

// The errors below name the expected form and never quote the value: they reach the
// JSON-RPC answer, and a value can be as long as the request.

mod quantity_u256 {
    use ethrex_common::U256;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    const INVALID: &str = "invalid 256-bit QUANTITY";

    pub fn serialize<S: Serializer>(value: &U256, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{value:#x}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<U256, D::Error> {
        let text = String::deserialize(deserializer)?;
        let digits = super::quantity_digits(&text, 256).ok_or_else(|| D::Error::custom(INVALID))?;
        U256::from_str_radix(digits, 16).map_err(|_| D::Error::custom(INVALID))
    }
}

mod quantity_u64 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    const INVALID: &str = "invalid 64-bit QUANTITY";

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{value:#x}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let text = String::deserialize(deserializer)?;
        let digits = super::quantity_digits(&text, 64).ok_or_else(|| D::Error::custom(INVALID))?;
        u64::from_str_radix(digits, 16).map_err(|_| D::Error::custom(INVALID))
    }
}

/// A 32-byte `DATA` value, written as the Engine API's encoding rule
/// `^0x(?:[a-fA-F0-9]{2})*$` asks: a lowercase `0x` prefix and here exactly 64 hex digits of
/// either case. Written back in lowercase.
mod hash32 {
    use ethrex_common::H256;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &H256, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{value:#x}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<H256, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.strip_prefix("0x")
            .filter(|digits| digits.len() == 64 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|digits| hex::decode(digits).ok())
            .map(|bytes| H256::from_slice(&bytes))
            .ok_or_else(|| D::Error::custom("invalid 32-byte DATA value"))
    }
}

#[derive(Debug)]
pub struct ExchangeTransitionConfigV1Req {
    payload: ExchangeTransitionConfigPayload,
}

impl std::fmt::Display for ExchangeTransitionConfigV1Req {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ExchangeTransitionConfigV1Req {{ terminal_total_difficulty: {}, terminal_block_hash: {:?}, terminal_block_number: {} }}",
            self.payload.terminal_total_difficulty,
            self.payload.terminal_block_hash,
            self.payload.terminal_block_number
        )
    }
}

impl RpcHandler for ExchangeTransitionConfigV1Req {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<ExchangeTransitionConfigV1Req, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        // The structure is a JSON object; decoding the text alone would also take an array
        // of its three values in field order. The param is valid JSON, so its first
        // character tells an object, with nothing parsed twice. Decoding the text rather
        // than a `Value` keeps a repeated field an error.
        if !params[0].get().trim_start().starts_with('{') {
            return Err(RpcErr::BadParams(
                "TransitionConfigurationV1 must be a JSON object".to_owned(),
            ));
        }
        let payload: ExchangeTransitionConfigPayload = serde_json::from_str(params[0].get())?;
        Ok(ExchangeTransitionConfigV1Req { payload })
    }

    /// Answers with this node's own configuration, whatever the request holds (paris.md,
    /// step 1). A request whose terminal total difficulty or terminal block hash differs
    /// from it is reported; its terminal block number is not compared (step 2).
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Requested new engine request: {self}");
        let payload = &self.payload;

        let configured = ExchangeTransitionConfigPayload::configured(
            context.storage.get_chain_config().terminal_total_difficulty,
        );

        if payload.terminal_total_difficulty != configured.terminal_total_difficulty
            || payload.terminal_block_hash != configured.terminal_block_hash
        {
            warn!(
                "Transition configuration mismatch: execution terminal total difficulty {} and terminal block hash {:#x}, consensus {} and {:#x}",
                configured.terminal_total_difficulty,
                configured.terminal_block_hash,
                payload.terminal_total_difficulty,
                payload.terminal_block_hash
            );
        };

        serde_json::to_value(configured).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TEST_GENESIS, default_context_with_storage, raw_params};
    use crate::utils::RpcErrorMetadata;
    use ethrex_common::types::Genesis;
    use ethrex_storage::{EngineType, Store};
    use serde_json::json;

    const UNDECIDED_HEX: &str =
        "0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffc00";
    const ZERO_HASH: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

    /// A store holding the test genesis, with its terminal total difficulty replaced.
    async fn store_with_terminal_total_difficulty(ttd: Option<U256>) -> Store {
        let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
        genesis.config.terminal_total_difficulty = ttd;
        let mut store = Store::new("in-mem", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    /// A store holding the test genesis file, its `terminalTotalDifficulty` value
    /// replaced in the text by `ttd`, so the value goes through the genesis file parser.
    async fn store_with_genesis_terminal_total_difficulty(ttd: &str) -> Store {
        let original = r#""terminalTotalDifficulty": "0x0""#;
        assert_eq!(TEST_GENESIS.matches(original).count(), 1);
        let text = TEST_GENESIS.replace(original, &format!(r#""terminalTotalDifficulty": {ttd}"#));
        let mut store = Store::new("in-mem", EngineType::InMemory).unwrap();
        store
            .add_initial_state(serde_json::from_str(&text).unwrap())
            .await
            .unwrap();
        store
    }

    async fn answer(store: Store, request: Value) -> Value {
        let context = default_context_with_storage(store).await;
        let request = ExchangeTransitionConfigV1Req::parse(&raw_params(&Some(vec![request])))
            .expect("a canonical request is accepted");
        request.handle((*context).clone()).await.unwrap()
    }

    fn config(ttd: &str, hash: &str, number: &str) -> Value {
        json!({
            "terminalTotalDifficulty": ttd,
            "terminalBlockHash": hash,
            "terminalBlockNumber": number,
        })
    }

    fn rejection_code(params: Option<Vec<Value>>) -> i32 {
        let err = ExchangeTransitionConfigV1Req::parse(&raw_params(&params))
            .expect_err("the request is not a canonical TransitionConfigurationV1");
        RpcErrorMetadata::from(err).code
    }

    #[test]
    fn undecided_terminal_total_difficulty_is_two_to_the_256_minus_two_to_the_10() {
        assert_eq!(
            UNDECIDED_TERMINAL_TOTAL_DIFFICULTY,
            U256::MAX - U256::from(1023)
        );
        assert_eq!(
            format!("{UNDECIDED_TERMINAL_TOTAL_DIFFICULTY:#x}"),
            UNDECIDED_HEX
        );

        let request = ExchangeTransitionConfigV1Req::parse(&raw_params(&Some(vec![config(
            UNDECIDED_HEX,
            ZERO_HASH,
            "0x0",
        )])))
        .expect("the undecided value is a 256-bit QUANTITY");
        assert_eq!(
            request.payload.terminal_total_difficulty,
            UNDECIDED_TERMINAL_TOTAL_DIFFICULTY
        );
        assert_eq!(
            serde_json::to_value(&request.payload).unwrap(),
            config(UNDECIDED_HEX, ZERO_HASH, "0x0")
        );
    }

    #[tokio::test]
    async fn the_answer_is_the_configuration_of_the_node_and_not_the_request() {
        // The test genesis sets a terminal total difficulty of 0.
        let store = store_with_terminal_total_difficulty(Some(U256::zero())).await;
        let own = config("0x0", ZERO_HASH, "0x0");

        // Block 0 exists, but the node has no terminal block: its hash is not looked up.
        let genesis_hash = store.get_block_header(0).unwrap().unwrap().hash();
        assert_ne!(format!("{genesis_hash:#x}"), ZERO_HASH);
        assert_eq!(
            answer(store.clone(), config(UNDECIDED_HEX, ZERO_HASH, "0x0")).await,
            own
        );

        // The terminal block of the request is neither echoed nor looked up.
        let some_hash = "0x1111111111111111111111111111111111111111111111111111111111111111";
        assert_eq!(answer(store, config("0x1", some_hash, "0x5")).await, own);
    }

    #[tokio::test]
    async fn a_node_without_a_terminal_total_difficulty_answers_the_undecided_value() {
        let store = store_with_terminal_total_difficulty(None).await;
        assert_eq!(
            answer(store, config(UNDECIDED_HEX, ZERO_HASH, "0x0")).await,
            config(UNDECIDED_HEX, ZERO_HASH, "0x0")
        );

        let store = store_with_terminal_total_difficulty(Some(U256::from(u128::MAX))).await;
        assert_eq!(
            answer(store, config(UNDECIDED_HEX, ZERO_HASH, "0x0")).await,
            config("0xffffffffffffffffffffffffffffffff", ZERO_HASH, "0x0")
        );
    }

    /// The terminal total difficulty is a 256-bit QUANTITY, so a configured value above
    /// `u128::MAX` is answered whole, whether set on the chain configuration or written in
    /// the genesis file as a hex string or a bare number.
    #[tokio::test]
    async fn a_terminal_total_difficulty_above_u128_max_is_answered_whole() {
        let above_u128 = U256::from(u128::MAX) + 1;
        let above_u128_hex = "0x100000000000000000000000000000000";
        let max_hex = format!("0x{}", "f".repeat(64));
        for (ttd, hex) in [
            (above_u128, above_u128_hex),
            (UNDECIDED_TERMINAL_TOTAL_DIFFICULTY, UNDECIDED_HEX),
            (U256::MAX, max_hex.as_str()),
        ] {
            let store = store_with_terminal_total_difficulty(Some(ttd)).await;
            assert_eq!(
                answer(store, config(UNDECIDED_HEX, ZERO_HASH, "0x0")).await,
                config(hex, ZERO_HASH, "0x0"),
                "{hex}"
            );
        }

        // A hex string in the genesis file, with or without `0x`.
        for (text, expected) in [
            (format!(r#""{above_u128_hex}""#), above_u128_hex),
            (format!(r#""{}""#, &UNDECIDED_HEX[2..]), UNDECIDED_HEX),
        ] {
            let store = store_with_genesis_terminal_total_difficulty(&text).await;
            assert_eq!(
                answer(store, config("0x0", ZERO_HASH, "0x0")).await,
                config(expected, ZERO_HASH, "0x0"),
                "{text}"
            );
        }
    }

    /// A genesis file states the same terminal total difficulty in decimal digits or as a
    /// hex string, and the node answers the same either way.
    #[tokio::test]
    async fn decimal_and_hex_genesis_files_get_the_same_answer() {
        for (decimal, hex) in [
            ("0", "0x0"),
            ("58750000000000000000000", "0xc70d808a128d7380000"),
            (
                "115792089237316195423570985008687907853269984665640564039457584007913129638912",
                UNDECIDED_HEX,
            ),
        ] {
            for text in [decimal.to_owned(), format!(r#""{hex}""#)] {
                let store = store_with_genesis_terminal_total_difficulty(&text).await;
                assert_eq!(
                    answer(store, config("0x0", ZERO_HASH, "0x0")).await,
                    config(hex, ZERO_HASH, "0x0"),
                    "{text}"
                );
            }
        }
    }

    /// The encoding takes hex digits of either case after a lowercase `0x`, and the node
    /// writes lowercase ones.
    #[test]
    fn uppercase_hex_digits_are_read_and_written_in_lowercase() {
        let mixed_hash = format!("0x{}", "aBCdEf0123456789".repeat(4));
        let request = ExchangeTransitionConfigV1Req::parse(&raw_params(&Some(vec![config(
            "0xC70D808a128D7380000",
            &mixed_hash,
            "0xABCDEF",
        )])))
        .expect("hex digits of either case are accepted");
        assert_eq!(
            request.payload.terminal_total_difficulty,
            U256::from(58_750_000_000_000_000_000_000u128)
        );
        assert_eq!(request.payload.terminal_block_number, 0xabcdef);
        assert_eq!(
            serde_json::to_value(&request.payload).unwrap(),
            config(
                "0xc70d808a128d7380000",
                &mixed_hash.to_ascii_lowercase(),
                "0xabcdef"
            )
        );
    }

    /// The schema leaves the structure open, so a field it does not name is ignored, and
    /// the answer is still the node's configuration.
    #[tokio::test]
    async fn fields_the_structure_does_not_name_are_ignored() {
        let store = store_with_terminal_total_difficulty(Some(U256::zero())).await;
        let mut request = config(UNDECIDED_HEX, ZERO_HASH, "0x0");
        request["extraField"] = json!("ignored");
        request["terminalBlockTimestamp"] = json!({"nested": [null, 1]});
        assert_eq!(
            answer(store, request).await,
            config("0x0", ZERO_HASH, "0x0")
        );
    }

    #[test]
    fn requests_off_the_schema_are_invalid_params() {
        // The parameter list holds exactly one object.
        assert_eq!(rejection_code(None), -32602);
        assert_eq!(rejection_code(Some(vec![])), -32602);
        let valid = config("0x0", ZERO_HASH, "0x0");
        assert_eq!(rejection_code(Some(vec![valid.clone(), valid])), -32602);
        assert_eq!(rejection_code(Some(vec![json!(null)])), -32602);
        assert_eq!(rejection_code(Some(vec![json!("0x0")])), -32602);

        // The three values as an array, in field order, are not the structure.
        assert_eq!(
            rejection_code(Some(vec![json!(["0x0", ZERO_HASH, "0x0"])])),
            -32602
        );
        // Nor is an object naming a field twice.
        let repeated_field = RawValue::from_string(format!(
            r#"{{"terminalTotalDifficulty":"0x0","terminalTotalDifficulty":"0x1","terminalBlockHash":"{ZERO_HASH}","terminalBlockNumber":"0x0"}}"#
        ))
        .unwrap();
        let err = ExchangeTransitionConfigV1Req::parse(&Some(vec![repeated_field]))
            .expect_err("a field named twice is accepted");
        assert_eq!(RpcErrorMetadata::from(err).code, -32602);

        // Each of the three fields of the structure.
        let mut missing = config("0x0", ZERO_HASH, "0x0");
        missing
            .as_object_mut()
            .unwrap()
            .remove("terminalBlockNumber");
        assert_eq!(rejection_code(Some(vec![missing])), -32602);

        // terminalTotalDifficulty: a 256-bit QUANTITY.
        for ttd in [
            json!("0x01"),
            json!("0x"),
            json!("1"),
            json!("0x0A"),
            json!("0xG"),
            json!("0X1"),
            json!("0x0x1"),
            json!(" 0x1"),
            json!(format!("0x1{}", "0".repeat(64))),
            json!(1),
        ] {
            let request = json!({
                "terminalTotalDifficulty": ttd,
                "terminalBlockHash": ZERO_HASH,
                "terminalBlockNumber": "0x0",
            });
            assert_eq!(rejection_code(Some(vec![request])), -32602, "{ttd}");
        }

        // terminalBlockNumber: a 64-bit QUANTITY.
        for number in [
            json!("0x00"),
            json!("0x10000000000000000"),
            json!("0x0F"),
            json!("0XF"),
            json!("15"),
            json!(15),
        ] {
            let request = json!({
                "terminalTotalDifficulty": "0x0",
                "terminalBlockHash": ZERO_HASH,
                "terminalBlockNumber": number,
            });
            assert_eq!(rejection_code(Some(vec![request])), -32602, "{number}");
        }

        // terminalBlockHash: 32 bytes of DATA behind a lowercase 0x.
        for hash in [
            json!(ZERO_HASH.trim_start_matches("0x")),
            json!(ZERO_HASH.replace("0x", "0X")),
            json!(format!("0x{}", "G".repeat(64))),
            json!(format!("0x{}", "0".repeat(62))),
            json!(format!("0x{}", "0".repeat(66))),
            json!(format!("0x{} {}", "0".repeat(32), "0".repeat(32))),
            json!(null),
        ] {
            let request = json!({
                "terminalTotalDifficulty": "0x0",
                "terminalBlockHash": hash,
                "terminalBlockNumber": "0x0",
            });
            assert_eq!(rejection_code(Some(vec![request])), -32602, "{hash}");
        }
    }

    /// The error for a malformed value does not quote it: the message is the JSON-RPC
    /// answer's, so a 64 KiB value would make a 64 KiB answer.
    #[test]
    fn a_malformed_value_is_not_quoted_in_the_error() {
        let long = format!("0x{}", "g".repeat(64 * 1024));
        for field in [
            "terminalTotalDifficulty",
            "terminalBlockHash",
            "terminalBlockNumber",
        ] {
            let mut request = config("0x0", ZERO_HASH, "0x0");
            request[field] = json!(long);
            let err = ExchangeTransitionConfigV1Req::parse(&raw_params(&Some(vec![request])))
                .expect_err("a malformed value is refused");
            let error = RpcErrorMetadata::from(err);
            assert_eq!(error.code, -32602, "{field}");
            assert!(
                error.message.len() < 256,
                "{field}: {} bytes",
                error.message.len()
            );
            assert!(
                !error.message.contains("gggg"),
                "{field}: {}",
                error.message
            );
        }
    }
}
