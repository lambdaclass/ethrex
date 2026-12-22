use std::time::Duration;

use serde::{Deserialize, Deserializer, Serializer, de::Error, ser::SerializeSeq};

/// Splits a quantity string the way geth's `math.ParseUint64` does: a `0x` or `0X`
/// prefix means hex, anything else is decimal. Returns `None` unless at least one digit
/// of that radix follows and nothing else does, so a sign or a second prefix is rejected.
fn hex_or_dec_digits(value: &str) -> Option<(&str, u32)> {
    let (digits, radix) = match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => (hex, 16),
        None => (value, 10),
    };
    (!digits.is_empty() && digits.chars().all(|c| c.is_digit(radix))).then_some((digits, radix))
}

pub mod u256 {
    use super::*;
    use ethereum_types::U256;

    pub mod dec_str {
        use super::*;
        pub fn deserialize<'de, D>(d: D) -> Result<U256, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(d)?;
            U256::from_dec_str(&value).map_err(|e| D::Error::custom(e.to_string()))
        }

        pub fn serialize<S>(value: &U256, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&value.to_string())
        }
    }

    pub fn deser_hex_str<'de, D>(d: D) -> Result<U256, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(d)?;
        U256::from_str_radix(value.trim_start_matches("0x"), 16)
            .map_err(|_| D::Error::custom("Failed to deserialize u256 value"))
    }

    pub fn deser_hex_str_opt<'de, D>(d: D) -> Result<Option<U256>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = Option::<String>::deserialize(d)?;
        match s {
            Some(s) => U256::from_str_radix(s.trim_start_matches("0x"), 16)
                .map_err(|_| D::Error::custom("Failed to deserialize u256 value"))
                .map(Some),
            None => Ok(None),
        }
    }

    pub fn deser_hex_or_dec_str<'de, D>(d: D) -> Result<U256, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(d)?;
        if value.starts_with("0x") {
            U256::from_str_radix(value.trim_start_matches("0x"), 16)
                .map_err(|_| D::Error::custom("Failed to deserialize u256 value"))
        } else {
            U256::from_dec_str(&value).map_err(|e| D::Error::custom(e.to_string()))
        }
    }

    pub fn serialize_number<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    /// Reads a `U256` the way geth reads genesis balances: a JSON number, a `0x`-prefixed
    /// hex string or a decimal string, with an empty string read as 0.
    pub mod hex_or_dec {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<U256, D::Error>
        where
            D: Deserializer<'de>,
        {
            let text = match serde_json::Value::deserialize(d)? {
                // serde_json holds an integer above `u64::MAX` as a float, whose text is
                // not all digits, so it is rejected rather than rounded.
                serde_json::Value::Number(number) => number.to_string(),
                serde_json::Value::String(text) => text,
                other => {
                    return Err(D::Error::custom(format!(
                        "expected a number or a string for a u256 value, got {other}"
                    )));
                }
            };
            if text.is_empty() {
                return Ok(U256::zero());
            }
            hex_or_dec_digits(&text)
                .and_then(|(digits, radix)| U256::from_str_radix(digits, radix).ok())
                .ok_or_else(|| {
                    D::Error::custom(format!("Failed to deserialize u256 value {text:?}"))
                })
        }
    }

    pub mod vec {
        use super::*;
        use serde::de::IntoDeserializer;
        use serde::{Deserialize, Deserializer};

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<U256>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let raw_vec = Vec::<String>::deserialize(deserializer)?;
            raw_vec
                .into_iter()
                .map(|s| {
                    let deser = s.into_deserializer();
                    super::deser_hex_or_dec_str(deser)
                })
                .collect()
        }
    }

    pub mod hashmap {
        use super::*;
        use serde::de::IntoDeserializer;
        use serde::{Deserialize, Deserializer};
        use std::collections::HashMap;

        pub fn deserialize<'de, D>(deserializer: D) -> Result<HashMap<U256, U256>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let raw_map = HashMap::<String, String>::deserialize(deserializer)?;
            raw_map
                .into_iter()
                .map(|(k, v)| {
                    let key_deser = k.into_deserializer();
                    let val_deser = v.into_deserializer();

                    let key = super::deser_hex_or_dec_str(key_deser)?;
                    let value = super::deser_hex_or_dec_str(val_deser)?;
                    Ok((key, value))
                })
                .collect()
        }
    }
    pub mod hex_str_opt {
        use serde::Serialize;

        use super::*;

        pub fn serialize<S>(value: &Option<U256>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Option::<String>::serialize(&value.map(|v| format!("{v:#x}")), serializer)
        }

        /// Accepts a hex string and a JSON integer, and takes `null` and an empty string as
        /// absent, as [`u64::hex_str_opt`](super::super::u64::hex_str_opt) does, so a field
        /// can be widened without rejecting requests it used to take. A boolean, an array or
        /// an object is an error, not an absent value.
        pub fn deserialize<'de, D>(d: D) -> Result<Option<U256>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let invalid = || D::Error::custom("Failed to deserialize U256 value");
            match Option::<serde_json::Value>::deserialize(d)? {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::String(s)) if s.is_empty() => Ok(None),
                Some(serde_json::Value::String(s)) => {
                    let digits = s.trim_start_matches("0x");
                    if digits.is_empty() {
                        return Err(invalid());
                    }
                    U256::from_str_radix(digits, 16)
                        .map(Some)
                        .map_err(|_| invalid())
                }
                // Integers above `u64::MAX` reach here as floats, which are not exact.
                Some(serde_json::Value::Number(n)) => {
                    n.as_u64().map(|n| Some(n.into())).ok_or_else(invalid)
                }
                Some(
                    serde_json::Value::Bool(_)
                    | serde_json::Value::Array(_)
                    | serde_json::Value::Object(_),
                ) => Err(D::Error::custom(
                    "Expected a hex string or an integer for a U256 value",
                )),
            }
        }
    }

    /// Reads an `Option<U256>` from the two forms genesis files use, each exactly: a hex
    /// string, with or without its `0x` prefix, or a JSON number of decimal digits. Only
    /// `null` reads as `None`. Anything else is an error: a number with a sign, a fraction
    /// or an exponent, a value of `2^256` or more, an empty string, a boolean, an array or
    /// an object. Writes a `0x`-hex string.
    ///
    /// The number is read from its JSON text, since serde_json holds one above `u64::MAX`
    /// as an `f64`. That text comes from serde_json's own deserializers only.
    pub mod hex_str_or_number_opt {
        use serde::Serialize;
        use serde_json::value::RawValue;

        use super::*;

        pub fn serialize<S>(value: &Option<U256>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Option::<String>::serialize(&value.map(|v| format!("{v:#x}")), serializer)
        }

        pub fn deserialize<'de, D>(d: D) -> Result<Option<U256>, D::Error>
        where
            D: Deserializer<'de>,
        {
            Option::<Box<RawValue>>::deserialize(d)?
                .map(|json| {
                    parse(json.get()).ok_or_else(|| {
                        D::Error::custom(
                            "a u256 value must be null, a hex string or a number of decimal digits, below 2^256",
                        )
                    })
                })
                .transpose()
        }

        fn parse(json: &str) -> Option<U256> {
            if json.starts_with('"') {
                let text: String = serde_json::from_str(json).ok()?;
                let digits = text.strip_prefix("0x").unwrap_or(&text);
                // Checked here because `from_str_radix` takes a `0x` prefix of its own,
                // so it would read a repeated one.
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                return U256::from_str_radix(digits, 16).ok();
            }
            // `from_dec_str` takes decimal digits only, which refuses a sign, a fraction, an
            // exponent and every other JSON value.
            U256::from_dec_str(json).ok()
        }
    }
}

pub mod u32 {
    use super::*;

    pub mod hex_str {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u32, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(d)?;
            u32::from_str_radix(value.trim_start_matches("0x"), 16)
                .map_err(|_| D::Error::custom("Failed to deserialize u32 value"))
        }

        pub fn serialize<S>(value: &u32, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&format!("{value:#x}"))
        }
    }
}

pub mod u8 {
    use super::*;

    pub mod hex_str {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u8, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(d)?;
            u8::from_str_radix(value.trim_start_matches("0x"), 16)
                .map_err(|_| D::Error::custom("Failed to deserialize u8 value"))
        }

        pub fn serialize<S>(value: &u8, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&format!("{value:#x}"))
        }
    }
}

pub mod u64 {
    use serde::de::IntoDeserializer;

    use super::*;

    pub mod hex_str {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct U64HexVisitor;
            impl serde::de::Visitor<'_> for U64HexVisitor {
                type Value = u64;

                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("a 0x-prefixed hex u64 string")
                }

                fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                    u64::from_str_radix(value.trim_start_matches("0x"), 16)
                        .map_err(|_| E::custom("Failed to deserialize u64 value"))
                }
            }
            d.deserialize_str(U64HexVisitor)
        }

        pub fn deser_vec<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let raw_vec = Vec::<String>::deserialize(deserializer)?;
            raw_vec
                .into_iter()
                .map(|s| {
                    let deser = s.into_deserializer();
                    deserialize(deser)
                })
                .collect()
        }

        /// Writes `value` as a `0x`-prefixed lowercase hex quantity with no leading
        /// zeroes (`"0x0"` for zero), the text of `format!("{value:#x}")`, built in a
        /// stack buffer so no `String` is allocated per value.
        pub fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
            // `0x` and at most 16 digits, written from the right.
            let mut buf = [0u8; 18];
            let mut start = buf.len();
            let mut rest = *value;
            loop {
                start -= 1;
                buf[start] = HEX_DIGITS[(rest & 0xf) as usize];
                rest >>= 4;
                if rest == 0 {
                    break;
                }
            }
            start -= 2;
            buf[start..start + 2].copy_from_slice(b"0x");
            let text = std::str::from_utf8(&buf[start..])
                .map_err(<S::Error as serde::ser::Error>::custom)?;
            serializer.serialize_str(text)
        }
    }
    /// A `QUANTITY` of the Engine API (execution-apis common.md, encoding): a `0x`-prefixed
    /// hex string with the fewest digits, so zero is `0x0` and no other value starts with a
    /// zero digit. Nothing else is read as one, unlike with [`hex_str`].
    pub mod quantity {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(d)?;
            value
                .strip_prefix("0x")
                .filter(|digits| {
                    // `from_str_radix` takes a sign.
                    digits.bytes().all(|digit| digit.is_ascii_hexdigit())
                        && (*digits == "0" || !digits.starts_with('0'))
                })
                .and_then(|digits| u64::from_str_radix(digits, 16).ok())
                .ok_or_else(|| D::Error::custom(format!("{value:?} is not a u64 quantity")))
        }

        pub fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            super::hex_str::serialize(value, serializer)
        }
    }

    /// Reads a `u64` the way geth reads genesis quantities: a JSON number, a
    /// `0x`-prefixed hex string or a decimal string, with an empty string read as 0.
    /// Writes a `0x` hex string.
    pub mod hex_or_dec {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
        where
            D: Deserializer<'de>,
        {
            from_value(serde_json::Value::deserialize(d)?).map_err(D::Error::custom)
        }

        pub fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            super::hex_str::serialize(value, serializer)
        }

        pub(super) fn from_value(value: serde_json::Value) -> Result<u64, String> {
            let text = match value {
                serde_json::Value::Number(number) => number.to_string(),
                serde_json::Value::String(text) => text,
                other => {
                    return Err(format!(
                        "expected a number or a string for a u64 value, got {other}"
                    ));
                }
            };
            if text.is_empty() {
                return Ok(0);
            }
            hex_or_dec_digits(&text)
                .and_then(|(digits, radix)| u64::from_str_radix(digits, radix).ok())
                .ok_or_else(|| format!("Failed to deserialize u64 value {text:?}"))
        }
    }

    /// [`hex_or_dec`] for an optional quantity: a missing field, `null` or an empty
    /// string is `None`. Writes a `0x` hex string.
    pub mod hex_or_dec_opt {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<Option<u64>, D::Error>
        where
            D: Deserializer<'de>,
        {
            match Option::<serde_json::Value>::deserialize(d)? {
                None => Ok(None),
                Some(serde_json::Value::String(text)) if text.is_empty() => Ok(None),
                Some(value) => super::hex_or_dec::from_value(value)
                    .map(Some)
                    .map_err(D::Error::custom),
            }
        }

        pub fn serialize<S>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            super::hex_str_opt::serialize(value, serializer)
        }
    }

    pub mod hex_str_padding {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
        where
            D: Deserializer<'de>,
        {
            super::hex_str::deserialize(d)
        }

        pub fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&format!("{value:#018x}"))
        }
    }

    pub mod hex_str_opt {
        use serde::Serialize;

        use super::*;

        pub fn serialize<S>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Option::<String>::serialize(&value.map(|v| format!("{v:#x}")), serializer)
        }

        pub fn deserialize<'de, D>(d: D) -> Result<Option<u64>, D::Error>
        where
            D: Deserializer<'de>,
        {
            use serde::de::{self, Visitor};
            struct OptHexU64Visitor;

            impl<'de> Visitor<'de> for OptHexU64Visitor {
                type Value = Option<u64>;

                fn expecting(&self, formatter: &mut core::fmt::Formatter) -> core::fmt::Result {
                    formatter.write_str("an optional hex string or integer")
                }

                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }

                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }

                fn visit_some<D2: Deserializer<'de>>(
                    self,
                    deserializer: D2,
                ) -> Result<Self::Value, D2::Error> {
                    deserializer.deserialize_any(self)
                }

                fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
                    if s.is_empty() {
                        return Ok(None);
                    }
                    u64::from_str_radix(s.trim_start_matches("0x"), 16)
                        .map_err(|_| E::custom("Failed to deserialize u64 value"))
                        .map(Some)
                }

                fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(Some(v))
                }

                fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                    u64::try_from(v)
                        .map_err(|_| E::custom("Failed to deserialize u64 value"))
                        .map(Some)
                }

                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(None)
                }

                fn visit_seq<A: de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                    Ok(None)
                }

                fn visit_map<A: de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(None)
                }
            }

            d.deserialize_option(OptHexU64Visitor)
        }
    }

    pub mod hex_str_opt_padded {
        use serde::Serialize;

        use super::*;
        pub fn serialize<S>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Option::<String>::serialize(&value.map(|v| format!("{v:#018x}")), serializer)
        }

        pub fn deserialize<'de, D>(d: D) -> Result<Option<u64>, D::Error>
        where
            D: Deserializer<'de>,
        {
            super::hex_str_opt::deserialize(d)
        }
    }

    pub fn deser_dec_str<'de, D>(d: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(d)?;
        value
            .parse()
            .map_err(|_| D::Error::custom("Failed to deserialize u64 value"))
    }

    pub fn deser_hex_or_dec_str<'de, D>(d: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(d)?;
        if value.starts_with("0x") {
            u64::from_str_radix(value.trim_start_matches("0x"), 16)
                .map_err(|_| D::Error::custom("Failed to deserialize u64 value"))
        } else {
            value
                .parse()
                .map_err(|_| D::Error::custom("Failed to deserialize u64 value"))
        }
    }
}

pub mod u128 {
    use super::*;

    pub mod hex_str {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<u128, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(d)?;
            u128::from_str_radix(value.trim_start_matches("0x"), 16)
                .map_err(|_| D::Error::custom("Failed to deserialize u128 value"))
        }

        pub fn serialize<S>(value: &u128, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&format!("{value:#x}"))
        }
    }
}

pub mod vec_u8 {
    use ::bytes::Bytes;

    use super::*;

    pub fn deserialize<'de, D>(d: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HexVecVisitor;
        impl serde::de::Visitor<'_> for HexVecVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a 0x-prefixed hex string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                hex_simd::decode_to_vec(value.trim_start_matches("0x"))
                    .map_err(|e| E::custom(e.to_string()))
            }
        }
        d.deserialize_str(HexVecVisitor)
    }

    pub fn serialize<S>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("0x{:x}", Bytes::copy_from_slice(value)))
    }
}

/// Serializes to and deserializes from 0x prefixed hex string
pub mod bytes {
    use ::bytes::Bytes;

    use super::*;

    pub fn deserialize<'de, D>(d: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        vec_u8::deserialize(d).map(Bytes::from)
    }

    pub fn serialize<S>(value: &Bytes, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("0x{value:x}"))
    }

    pub mod vec {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<Vec<Bytes>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = Vec::<String>::deserialize(d)?;
            let mut output = Vec::new();
            for str in value {
                let bytes = hex_simd::decode_to_vec(str.trim_start_matches("0x"))
                    .map_err(|e| D::Error::custom(e.to_string()))?
                    .into();
                output.push(bytes);
            }
            Ok(output)
        }

        pub fn serialize<S>(value: &Vec<Bytes>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serialize_vec_of_hex_encodables(value, serializer)
        }
    }
}

/// Serializes to and deserializes from 0x prefixed hex string
pub mod bool {
    use super::*;

    pub fn deserialize<'de, D>(d: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(d)?;
        Ok(u8::from_str_radix(value.trim_start_matches("0x"), 16)
            .map_err(|_| D::Error::custom("Failed to deserialize hex string to boolean value"))?
            != 0)
    }

    pub fn serialize<S>(value: &bool, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{:#x}", *value as u8))
    }
}

/// Appends `"0x"` followed by lowercase SIMD-encoded hex for `bytes` into `out`.
pub fn push_hex_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(b"0x");
    let start = out.len();
    out.resize(start + bytes.len() * 2, 0);
    let _ = hex_simd::encode(
        bytes,
        hex_simd::Out::from_slice(&mut out[start..]),
        hex_simd::AsciiCase::Lower,
    );
}

/// Writes `bytes` as `0x`-prefixed lowercase hex into `out`, which takes exactly
/// `2 + 2 * bytes.len()` bytes, using SIMD.
///
/// # Panics
///
/// If `out` is shorter than that.
pub fn write_hex_prefixed(out: &mut [u8], bytes: &[u8]) {
    let (prefix, hex) = out.split_at_mut(2);
    prefix.copy_from_slice(b"0x");
    let _ = hex_simd::encode(
        bytes,
        hex_simd::Out::from_slice(hex),
        hex_simd::AsciiCase::Lower,
    );
}

/// Decodes a hex string (stripping any leading `"0x"` prefixes, matching
/// [`vec_u8::deserialize`]) into `out` using SIMD, reusing `out`'s allocation.
pub fn decode_hex_into(hex_str: &str, out: &mut Vec<u8>) -> Result<(), hex_simd::Error> {
    out.clear();
    decode_hex_append(hex_str, out).map(|_| ())
}

/// Appends the SIMD-decoded bytes of `hex_str` (stripping any leading `"0x"` prefixes)
/// onto `out`, returning the appended byte range `start..end`. Leaves `out` truncated back
/// to its original length on error.
pub fn decode_hex_append(
    hex_str: &str,
    out: &mut Vec<u8>,
) -> Result<core::ops::Range<usize>, hex_simd::Error> {
    let stripped = hex_str.trim_start_matches("0x").as_bytes();
    let start = out.len();
    if stripped.len() & 1 != 0 {
        return hex_simd::decode_to_vec(stripped).map(|_| start..start);
    }
    let decoded_len = stripped.len() / 2;
    let end = start + decoded_len;
    out.resize(end, 0);
    if let Err(err) = hex_simd::decode(stripped, hex_simd::Out::from_slice(&mut out[start..end])) {
        out.truncate(start);
        return Err(err);
    }
    Ok(start..end)
}

/// Encodes `bytes` into a `"0x"`-prefixed lowercase hex `String` in a single allocation using SIMD.
pub fn encode_hex_prefixed(bytes: &[u8]) -> String {
    let mut buf = Vec::with_capacity(2 + bytes.len() * 2);
    push_hex_prefixed(&mut buf, bytes);
    // `b"0x"` and lowercase ASCII hex digits emitted by `hex_simd::encode` are always valid UTF-8.
    String::from_utf8(buf).expect("hex_simd emits valid ASCII")
}

pub mod bytes48 {
    use super::*;

    pub fn serialize<S>(value: &[u8; 48], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut buf = [0u8; 2 + 48 * 2];
        buf[0] = b'0';
        buf[1] = b'x';
        let _ = hex_simd::encode(
            value,
            hex_simd::Out::from_slice(&mut buf[2..]),
            hex_simd::AsciiCase::Lower,
        );
        let hex = std::str::from_utf8(&buf).expect("hex_simd emits valid ASCII");
        serializer.serialize_str(hex)
    }

    pub mod vec {
        use super::*;

        pub fn serialize<S>(value: &Vec<[u8; 48]>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serialize_vec_of_hex_encodables(value, serializer)
        }

        pub fn deserialize<'de, D>(d: D) -> Result<Vec<[u8; 48]>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = Vec::<String>::deserialize(d)?;
            let mut output = Vec::new();
            for str in value {
                let bytes = hex_simd::decode_to_vec(str.trim_start_matches("0x"))
                    .map_err(|e| D::Error::custom(e.to_string()))?;
                if bytes.len() != 48 {
                    return Err(D::Error::custom(format!(
                        "Expected 48 bytes, got {}",
                        bytes.len()
                    )));
                }
                let mut blob = [0u8; 48];
                blob.copy_from_slice(&bytes);
                output.push(blob);
            }
            Ok(output)
        }
    }
}

pub mod blob {
    use super::*;
    use crate::types::BYTES_PER_BLOB;

    pub fn serialize<S>(value: &[u8; BYTES_PER_BLOB], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&encode_hex_prefixed(value))
    }

    pub mod vec {
        use super::*;

        pub fn serialize<S>(
            value: &Vec<[u8; BYTES_PER_BLOB]>,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serialize_vec_of_hex_encodables(value, serializer)
        }

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<[u8; BYTES_PER_BLOB]>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = Vec::<String>::deserialize(deserializer)?;
            let mut output = Vec::new();
            for str in value {
                let bytes = hex_simd::decode_to_vec(str.trim_start_matches("0x"))
                    .map_err(|e| D::Error::custom(e.to_string()))?;
                if bytes.len() != BYTES_PER_BLOB {
                    return Err(D::Error::custom(format!(
                        "Expected {} bytes, got {}",
                        BYTES_PER_BLOB,
                        bytes.len()
                    )));
                }
                let mut blob = [0u8; BYTES_PER_BLOB];
                blob.copy_from_slice(&bytes);
                output.push(blob);
            }
            Ok(output)
        }
    }
}

// Const generics are not supported on `Serialize` impls so we need separate impls for different array sizes
fn serialize_vec_of_hex_encodables<S: Serializer, T: std::convert::AsRef<[u8]>>(
    value: &Vec<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut seq_serializer = serializer.serialize_seq(Some(value.len()))?;
    let mut buf = Vec::new();
    for encoded in value {
        let bytes = encoded.as_ref();
        buf.clear();
        push_hex_prefixed(&mut buf, bytes);
        let hex = std::str::from_utf8(&buf).expect("hex_simd emits valid ASCII");
        seq_serializer.serialize_element(hex)?;
    }
    seq_serializer.end()
}

pub mod duration {
    use std::time::Duration;

    use super::*;
    pub fn deserialize<'de, D>(d: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(d)?;
        parse_duration(value.clone())
            .ok_or_else(|| D::Error::custom(format!("Failed to parse Duration: {value}")))
    }

    pub mod opt {
        use super::*;

        pub fn deserialize<'de, D>(d: D) -> Result<Option<Duration>, D::Error>
        where
            D: Deserializer<'de>,
        {
            if let Some(value) = Option::<String>::deserialize(d)? {
                Ok(Some(parse_duration(value.clone()).ok_or_else(|| {
                    D::Error::custom(format!("Failed to parse Duration: {value}"))
                })?))
            } else {
                Ok(None)
            }
        }
    }
}

/// Parses a Duration in string format
/// The acceptable format is a concatentation of positive numeric values (with decimals allowed) followed by a time unit of measurement.
/// The units accepted are: Hours(h), Minutes(m), Senconds(s), Milliseconds(ms), Microseconds (us|µs) and Nanoseconds(ns)
/// For example, a duration such as "1h30m" or "1.6m" will be accepted but "-1s" or "30mh" will not
/// Each value is converted exactly and rounded to whole nanoseconds
/// If the format is incorrect, or the duration does not fit a `Duration`, this function
/// returns None
pub fn parse_duration(input: String) -> Option<Duration> {
    const NANOS_PER_MICRO: u128 = 1_000;
    const NANOS_PER_MILLI: u128 = 1_000_000;
    const NANOS_PER_SEC: u128 = 1_000_000_000;
    let mut res = Duration::ZERO;
    let mut integer_buffer = String::new();
    let mut chars = input.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            // Numeric Value
            char @ '0'..='9' | char @ '.' => integer_buffer.push(char),
            // Unit of Measurement
            char => {
                // The numeric value we collected must be a number (one `.` at most).
                let _: f64 = integer_buffer.parse().ok()?;
                // The length of the unit of measurement, in nanoseconds
                let unit = match char {
                    // Hour
                    'h' => 3600 * NANOS_PER_SEC,
                    'm' => {
                        if chars.peek().is_some_and(|c| *c == 's') {
                            chars.next();
                            // Millisecond
                            NANOS_PER_MILLI
                        } else {
                            // Minute
                            60 * NANOS_PER_SEC
                        }
                    }
                    // Second
                    's' => NANOS_PER_SEC,
                    // Microsecond
                    'u' | 'µ' => {
                        if chars.next().is_some_and(|c| c == 's') {
                            NANOS_PER_MICRO
                        } else {
                            return None;
                        }
                    }
                    // Nanosecond
                    'n' if chars.next().is_some_and(|c| c == 's') => 1,
                    _ => return None,
                };
                // Add duration component to result. A client sends this string: a
                // duration too large for `Duration` is rejected rather than panicking.
                res = res.checked_add(duration_component(&integer_buffer, unit)?)?;
                // Clear state so we can parse the next value
                integer_buffer.clear();
            }
        }
    }
    Some(res)
}

/// `value` (decimal digits with at most one `.`) times `unit` nanoseconds, rounded half up
/// to whole nanoseconds, or `None` when that does not fit a `Duration`. The digits are
/// converted exactly, without going through `f64`, so a value near the limit is neither
/// rounded across it nor saturated.
fn duration_component(value: &str, unit: u128) -> Option<Duration> {
    const NANOS_PER_SEC: u128 = 1_000_000_000;
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let whole: u128 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut nanos = whole.checked_mul(unit)?;
    if !fraction.is_empty() {
        // `0.fraction * unit`, exactly and in constant space: multiply the fraction's
        // digits by `unit` from the least significant one, carrying. The last digit this
        // produces is the product's first fractional digit, which decides the rounding,
        // and the final carry is its whole part (below `unit`, as the fraction is below
        // one).
        let mut carry: u128 = 0;
        let mut first_fractional_digit: u128 = 0;
        for digit in fraction.bytes().rev() {
            let value = u128::from(digit.wrapping_sub(b'0')) * unit + carry;
            first_fractional_digit = value % 10;
            carry = value / 10;
        }
        nanos = nanos
            .checked_add(carry)?
            .checked_add(u128::from(first_fractional_digit >= 5))?;
    }
    let secs = u64::try_from(nanos / NANOS_PER_SEC).ok()?;
    let subsec = u32::try_from(nanos % NANOS_PER_SEC).ok()?;
    Some(Duration::new(secs, subsec))
}

pub mod block_access_list {

    use super::*;
    use ethrex_rlp::decode::RLPDecode;
    use ethrex_rlp::encode::RLPEncode;

    pub mod rlp_str {

        use crate::types::block_access_list::BlockAccessList;

        use super::*;
        pub fn deserialize<'de, D>(d: D) -> Result<BlockAccessList, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(d)?;
            // EIP-7928 blockAccessList is a DATA field (`^0x[0-9a-f]*$`): the `0x`
            // prefix is mandatory. Require it rather than silently trimming, so an
            // unprefixed (schema-invalid) value is rejected as strict clients do.
            let hex_body = value
                .strip_prefix("0x")
                .ok_or_else(|| D::Error::custom("blockAccessList must be 0x-prefixed"))?;
            let bytes = hex::decode(hex_body).map_err(|e| D::Error::custom(e.to_string()))?;
            BlockAccessList::decode(&bytes)
                .map_err(|_| D::Error::custom("Failed to RLP decode BAL"))
        }

        pub fn serialize<S>(value: &BlockAccessList, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            let buf = value.encode_to_vec();
            serializer.serialize_str(&format!("0x{}", hex::encode(buf)))
        }
    }

    pub mod rlp_str_opt {

        use serde::Serialize;

        use crate::types::block_access_list::BlockAccessList;

        use super::*;
        pub fn deserialize<'de, D>(d: D) -> Result<Option<BlockAccessList>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = Option::<String>::deserialize(d)?;
            match value {
                Some(s) => {
                    // EIP-7928 blockAccessList is a DATA field: the `0x` prefix is
                    // mandatory. An empty hex string ("0x") encodes the absence of a
                    // BAL (not an empty list), so pre-Amsterdam newPayload calls that
                    // send "0x" deserialize to None instead of failing RLP decode.
                    let hex_body = s
                        .strip_prefix("0x")
                        .ok_or_else(|| D::Error::custom("blockAccessList must be 0x-prefixed"))?;
                    if hex_body.is_empty() {
                        return Ok(None);
                    }
                    let bytes =
                        hex::decode(hex_body).map_err(|e| D::Error::custom(e.to_string()))?;
                    BlockAccessList::decode(&bytes)
                        .map(Some)
                        .map_err(|_| D::Error::custom("Failed to RLP decode BAL"))
                }
                None => Ok(None),
            }
        }

        pub fn serialize<S>(
            value: &Option<BlockAccessList>,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            let bal = value
                .as_ref()
                .map(|bal| bal.encode_to_vec())
                .map(|bytes| format!("0x{}", hex::encode(bytes)));
            Option::<String>::serialize(&bal, serializer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_hex_into_reuses_buffer_and_rejects_invalid_inputs() {
        let mut buf = Vec::new();
        decode_hex_into("0xdeadbeef", &mut buf).unwrap();
        assert_eq!(buf, vec![0xde, 0xad, 0xbe, 0xef]);

        decode_hex_into("0x0102", &mut buf).unwrap();
        assert_eq!(buf, vec![0x01, 0x02]);

        decode_hex_into("0x", &mut buf).unwrap();
        assert!(buf.is_empty());

        // Odd-length and non-hex strings must fail cleanly.
        assert!(decode_hex_into("0xabc", &mut buf).is_err());
        assert!(decode_hex_into("0xzzzz", &mut buf).is_err());
    }

    /// `u64::hex_str` writes exactly the text of `format!("{value:#x}")`: lowercase,
    /// `"0x0"` for zero, no leading zeroes, and all 18 bytes for the largest value.
    #[test]
    fn u64_hex_str_serializes_canonical_quantities() {
        let largest = 0xffff_ffff_ffff_ffff;
        for value in [0, 0x1, 0xa, 0xf, 0x10, 0xff, 0x100, 0xdead_beef, largest] {
            let json = super::u64::hex_str::serialize(&value, serde_json::value::Serializer)
                .expect("a u64 always serializes");
            assert_eq!(json, serde_json::Value::String(format!("{value:#x}")));
        }
        let text = |value| {
            super::u64::hex_str::serialize(&value, serde_json::value::Serializer)
                .expect("a u64 always serializes")
        };
        assert_eq!(text(0), "0x0");
        assert_eq!(text(0xa), "0xa");
        assert_eq!(text(largest), "0xffffffffffffffff");
    }
}
