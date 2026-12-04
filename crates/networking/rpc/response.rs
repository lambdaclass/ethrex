//! JSON-RPC 2.0 responses written in one pass, straight into the bytes that go out.
//!
//! A method's result reaches the client as JSON text. Turning it into a
//! `serde_json::Value` first, wrapping that in an envelope `Value` and serializing the
//! envelope builds the same tree twice and walks it three times; here the envelope is
//! written around the result directly, and methods with large results hand it over
//! already serialized ([`RpcOutput::Raw`]).
//!
//! The envelope keeps the key order the `Value`-based writer produced (`id`, `jsonrpc`,
//! `result` for a success; `error`, `id`, `jsonrpc` for an error), so error and small
//! responses are byte-for-byte the same as before. Objects inside a serialized result
//! keep the field order of their Rust type rather than being sorted; JSON objects are
//! unordered, so the fields and values are the same.

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::Value;

use crate::utils::{RpcErr, RpcErrorMetadata, RpcRequestId};

/// What a method produced.
#[derive(Debug)]
pub enum RpcOutput {
    /// A result built as a JSON tree.
    Value(Value),
    /// The result already serialized as JSON text, possibly shared with a cache.
    Raw(bytes::Bytes),
}

impl From<Value> for RpcOutput {
    fn from(value: Value) -> Self {
        RpcOutput::Value(value)
    }
}

impl RpcOutput {
    /// Serializes `result` as the output, without building a JSON tree.
    pub(crate) fn serialize<T: Serialize + ?Sized>(result: &T) -> Result<Self, RpcErr> {
        serde_json::to_vec(result)
            .map(|raw| RpcOutput::Raw(raw.into()))
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// Appends the response to the request `id` with `result` to `buf`.
pub(crate) fn write_response<E: Into<RpcErrorMetadata>>(
    buf: &mut Vec<u8>,
    id: &RpcRequestId,
    result: Result<RpcOutput, E>,
) {
    let start = buf.len();
    let written = match result {
        Ok(output) => write_success(buf, id, output),
        Err(error) => write_error(buf, Some(id), &error.into()),
    };
    if let Err(error) = written {
        // Writing to memory cannot fail, and every result type serializes; should one
        // ever not, the client still gets a well-formed error for its request.
        buf.truncate(start);
        let error = RpcErrorMetadata::from(RpcErr::Internal(error.to_string()));
        if write_error(buf, Some(id), &error).is_err() {
            buf.truncate(start);
        }
    }
}

fn write_success(
    buf: &mut Vec<u8>,
    id: &RpcRequestId,
    output: RpcOutput,
) -> Result<(), serde_json::Error> {
    buf.extend_from_slice(b"{\"id\":");
    serde_json::to_writer(&mut *buf, id)?;
    buf.extend_from_slice(b",\"jsonrpc\":\"2.0\",\"result\":");
    match output {
        RpcOutput::Value(value) => serde_json::to_writer(&mut *buf, &value)?,
        RpcOutput::Raw(raw) => buf.extend_from_slice(&raw),
    }
    buf.push(b'}');
    Ok(())
}

/// Appends an error response; a `None` id is written as `null`, for a request whose id
/// could not be read (JSON-RPC 2.0 §5.1).
pub(crate) fn write_error(
    buf: &mut Vec<u8>,
    id: Option<&RpcRequestId>,
    error: &RpcErrorMetadata,
) -> Result<(), serde_json::Error> {
    buf.extend_from_slice(b"{\"error\":");
    serde_json::to_writer(&mut *buf, error)?;
    buf.extend_from_slice(b",\"id\":");
    match id {
        Some(id) => serde_json::to_writer(&mut *buf, id)?,
        None => buf.extend_from_slice(b"null"),
    }
    buf.extend_from_slice(b",\"jsonrpc\":\"2.0\"}");
    Ok(())
}

/// An error response with a `null` id, as its own buffer.
pub(crate) fn null_id_error_bytes(error: RpcErr) -> Vec<u8> {
    let mut buf = Vec::with_capacity(96);
    if write_error(&mut buf, None, &error.into()).is_err() {
        buf.clear();
    }
    buf
}

/// Writes the responses of a batch as one JSON array.
pub(crate) fn write_batch(responses: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let mut iter = responses.into_iter();
    let Some(first) = iter.next() else {
        return b"[]".to_vec();
    };
    let mut buf = Vec::with_capacity(first.len().saturating_mul(2).saturating_add(2));
    buf.push(b'[');
    buf.extend_from_slice(&first);
    for response in iter {
        buf.push(b',');
        buf.extend_from_slice(&response);
    }
    buf.push(b']');
    buf
}

/// An HTTP response carrying a JSON body, with the content type axum's `Json` sends.
pub(crate) fn json_http_response(status: StatusCode, body: Vec<u8>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        bytes::Bytes::from(body),
    )
        .into_response()
}

/// A quantity serialized as a `0x`-prefixed hex JSON string, written straight into the
/// output without an intermediate `String`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HexQuantity<T = u64>(pub T);

impl<T: std::fmt::LowerHex> Serialize for HexQuantity<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:#x}", self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::rpc_response;

    fn written(id: RpcRequestId, result: Result<RpcOutput, RpcErr>) -> Vec<u8> {
        let mut buf = Vec::new();
        write_response(&mut buf, &id, result);
        buf
    }

    /// The direct writer produces the very bytes the `Value`-based path sent for every
    /// kind of id and for success and error responses alike.
    #[test]
    fn envelope_matches_value_based_responses_byte_for_byte() {
        let results = || -> Vec<Result<Value, RpcErr>> {
            vec![
                Ok(Value::String("0x1".to_string())),
                Ok(serde_json::json!({"b": 1, "a": [true, null, "x"]})),
                Ok(Value::Null),
                Err(RpcErr::MethodNotFound("eth_nope".to_string())),
                Err(RpcErr::Revert {
                    data: "0x".to_string(),
                }),
                Err(RpcErr::InvalidForkChoiceState("bad".to_string())),
                Err(RpcErr::PrunedHistoryUnavailable("gone".to_string())),
            ]
        };
        for id in [
            RpcRequestId::Number(7),
            RpcRequestId::String("a\"b\\c".to_string()),
        ] {
            for (direct, expected) in results().into_iter().zip(results()) {
                let expected = serde_json::to_vec(
                    &rpc_response(id.clone(), expected).expect("serializable response"),
                )
                .unwrap();
                let direct = written(id.clone(), direct.map(RpcOutput::Value));
                assert_eq!(
                    String::from_utf8(direct).unwrap(),
                    String::from_utf8(expected).unwrap()
                );
            }
        }
    }

    #[test]
    fn raw_results_are_spliced_verbatim() {
        let response = written(
            RpcRequestId::Number(1),
            Ok(RpcOutput::Raw(b"[1,2]".to_vec().into())),
        );
        assert_eq!(response, br#"{"id":1,"jsonrpc":"2.0","result":[1,2]}"#);
    }

    #[test]
    fn null_id_errors_match_the_value_based_shape() {
        let error = RpcErr::InvalidRequest("empty batch is not a valid Request".to_string());
        let expected = serde_json::json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": RpcErrorMetadata::from(error.clone()),
        });
        assert_eq!(
            null_id_error_bytes(error),
            serde_json::to_vec(&expected).unwrap()
        );
    }

    #[test]
    fn batches_are_json_arrays() {
        assert_eq!(write_batch(Vec::new()), b"[]");
        assert_eq!(
            write_batch(vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]),
            br#"[{"a":1},{"b":2}]"#
        );
    }

    #[test]
    fn hex_quantities_match_format() {
        for value in [0, 1, 0xf, 0x10, 0xdead_beef, u64::MAX] {
            assert_eq!(
                serde_json::to_vec(&HexQuantity(value)).unwrap(),
                serde_json::to_vec(&format!("{value:#x}")).unwrap()
            );
        }
    }
}
