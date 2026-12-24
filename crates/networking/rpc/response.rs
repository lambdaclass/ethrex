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
//!
//! A large result already serialized is not copied next to its envelope: the response
//! keeps the two apart ([`ResponseBytes::Spliced`]) and they are written one after the
//! other, over HTTP as frames of a body whose length is known up front
//! ([`VectoredJsonBody`]), over IPC with one vectored write. A batch holding such results
//! keeps each of them apart in the same way ([`ResponseBytes::Chunks`]).

use std::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use ethrex_common::{U256, serde_utils};
use hyper::body::{Body, Frame, SizeHint};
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

    /// [`Self::serialize`] into a buffer allocated at `capacity` bytes, which never grows when
    /// the result takes no more than that.
    pub(crate) fn serialize_with_capacity<T: Serialize + ?Sized>(
        result: &T,
        capacity: usize,
    ) -> Result<Self, RpcErr> {
        let mut raw = Vec::with_capacity(capacity);
        serde_json::to_writer(&mut raw, result)
            .map_err(|error| RpcErr::Internal(error.to_string()))?;
        Ok(RpcOutput::Raw(raw.into()))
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
    write_success_envelope(buf, id)?;
    match output {
        RpcOutput::Value(value) => serde_json::to_writer(&mut *buf, &value)?,
        RpcOutput::Raw(raw) => {
            buf.reserve(raw.len().saturating_add(SUCCESS_END.len()));
            buf.extend_from_slice(&raw);
        }
    }
    buf.extend_from_slice(SUCCESS_END);
    Ok(())
}

/// What a success response holds before its result.
fn write_success_envelope(buf: &mut Vec<u8>, id: &RpcRequestId) -> Result<(), serde_json::Error> {
    buf.extend_from_slice(b"{\"id\":");
    serde_json::to_writer(&mut *buf, id)?;
    buf.extend_from_slice(b",\"jsonrpc\":\"2.0\",\"result\":");
    Ok(())
}

/// What a success response holds after its result.
const SUCCESS_END: &[u8] = b"}";

/// Results at least this long are kept apart from their envelope rather than copied next
/// to it. Below it, one buffer written at once costs less than the extra writes.
const MIN_SPLICED_RESULT_BYTES: usize = 8 * 1024;

/// One response, ready to be written.
#[derive(Debug)]
pub(crate) enum ResponseBytes {
    /// The whole response in one buffer.
    Whole(Vec<u8>),
    /// A success response whose result was already serialized: `envelope`, then `result`
    /// as it is, then [`SUCCESS_END`].
    Spliced { envelope: Vec<u8>, result: Bytes },
    /// A batch holding spliced responses, as the chunks it is written in: each spliced
    /// result as it is, and the bytes between two of them copied into one chunk.
    Chunks(Vec<Bytes>),
}

impl From<Vec<u8>> for ResponseBytes {
    fn from(response: Vec<u8>) -> Self {
        ResponseBytes::Whole(response)
    }
}

impl ResponseBytes {
    /// The response's length in bytes.
    pub(crate) fn len(&self) -> usize {
        self.parts()
            .fold(0, |total, part| total.saturating_add(part.len()))
    }

    /// The response's parts in the order they are written: three for a response kept
    /// whole or spliced, the ones past its last empty, and one per chunk for a batch
    /// written in chunks.
    pub(crate) fn parts(&self) -> impl Iterator<Item = &[u8]> {
        let (single, single_parts, chunks): ([&[u8]; 3], usize, &[Bytes]) = match self {
            ResponseBytes::Whole(response) => ([response.as_slice(), &[], &[]], 3, &[]),
            ResponseBytes::Spliced { envelope, result } => {
                ([envelope.as_slice(), result.as_ref(), SUCCESS_END], 3, &[])
            }
            ResponseBytes::Chunks(chunks) => ([&[], &[], &[]], 0, chunks.as_slice()),
        };
        single
            .into_iter()
            .take(single_parts)
            .chain(chunks.iter().map(Bytes::as_ref))
    }

    /// The response in one buffer, allocated at its exact length when it was spliced or
    /// written in chunks.
    pub(crate) fn into_vec(self) -> Vec<u8> {
        match self {
            ResponseBytes::Whole(response) => response,
            parted => {
                let mut buf = Vec::with_capacity(parted.len());
                for part in parted.parts() {
                    buf.extend_from_slice(part);
                }
                buf
            }
        }
    }

    /// The response as text. Everything written here is UTF-8, being JSON written by
    /// `serde_json`; should it ever not be, there is nothing to send.
    pub(crate) fn into_string(self) -> Option<String> {
        String::from_utf8(self.into_vec()).ok()
    }
}

/// The response to the request `id` with `result`: a result already serialized and
/// [`MIN_SPLICED_RESULT_BYTES`] long or more is kept as it is, beside its envelope;
/// anything else is written whole, as [`write_response`] writes it.
pub(crate) fn response_parts<E: Into<RpcErrorMetadata>>(
    id: &RpcRequestId,
    result: Result<RpcOutput, E>,
) -> ResponseBytes {
    if let Ok(RpcOutput::Raw(raw)) = &result
        && raw.len() >= MIN_SPLICED_RESULT_BYTES
    {
        let mut envelope = Vec::with_capacity(64);
        if write_success_envelope(&mut envelope, id).is_ok() {
            return ResponseBytes::Spliced {
                envelope,
                result: raw.clone(),
            };
        }
    }
    let mut buf = Vec::with_capacity(128);
    write_response(&mut buf, id, result);
    ResponseBytes::Whole(buf)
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

/// Writes the responses of a batch as one JSON array, into a buffer allocated once at
/// the array's exact length.
pub(crate) fn write_batch(responses: Vec<ResponseBytes>) -> Vec<u8> {
    // The brackets and a comma between each two responses.
    let framing = responses.len().saturating_add(1).max(2);
    let total = responses.iter().fold(framing, |total, response| {
        total.saturating_add(response.len())
    });
    let mut buf = Vec::with_capacity(total);
    buf.push(b'[');
    for (index, response) in responses.iter().enumerate() {
        if index > 0 {
            buf.push(b',');
        }
        for part in response.parts() {
            buf.extend_from_slice(part);
        }
    }
    buf.push(b']');
    buf
}

/// Writes the responses of a batch as one JSON array. With no spliced response among
/// them it is one buffer, as [`write_batch`] writes it. Otherwise each spliced result is
/// kept as it is, a chunk of its own, and the bytes between two of them, envelopes, small
/// responses and the array's punctuation, are copied into one chunk allocated at its exact
/// length; the chunks are written one after the other (see [`VectoredJsonBody`]).
pub(crate) fn write_batch_vectored(responses: Vec<ResponseBytes>) -> ResponseBytes {
    if !responses
        .iter()
        .any(|response| matches!(response, ResponseBytes::Spliced { .. }))
    {
        return ResponseBytes::Whole(write_batch(responses));
    }
    // The length of each run of copied bytes, the one before each spliced result and the
    // one after the last.
    let mut runs = Vec::new();
    let mut run = 1;
    for (index, response) in responses.iter().enumerate() {
        if index > 0 {
            run += 1;
        }
        match response {
            ResponseBytes::Spliced { envelope, .. } => {
                runs.push(run + envelope.len());
                run = SUCCESS_END.len();
            }
            copied => run += copied.len(),
        }
    }
    runs.push(run + 1);

    let mut runs = runs.into_iter();
    let mut chunks = Vec::with_capacity(runs.len() * 2);
    let mut copied = Vec::with_capacity(runs.next().unwrap_or_default());
    copied.push(b'[');
    for (index, response) in responses.into_iter().enumerate() {
        if index > 0 {
            copied.push(b',');
        }
        match response {
            ResponseBytes::Spliced { envelope, result } => {
                copied.extend_from_slice(&envelope);
                let next = Vec::with_capacity(runs.next().unwrap_or_default());
                chunks.push(Bytes::from(std::mem::replace(&mut copied, next)));
                chunks.push(result);
                copied.extend_from_slice(SUCCESS_END);
            }
            response => {
                for part in response.parts() {
                    copied.extend_from_slice(part);
                }
            }
        }
    }
    copied.push(b']');
    chunks.push(Bytes::from(copied));
    ResponseBytes::Chunks(chunks)
}

/// An HTTP response carrying a JSON body, with the content type axum's `Json` sends.
pub(crate) fn json_http_response(status: StatusCode, body: Vec<u8>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        Bytes::from(body),
    )
        .into_response()
}

/// [`json_http_response`] of a response that may have been spliced, whose result then
/// goes out as it is, in a body of its own (see [`VectoredJsonBody`]).
pub(crate) fn json_http_response_bytes(status: StatusCode, response: ResponseBytes) -> Response {
    match response {
        ResponseBytes::Whole(body) => json_http_response(status, body),
        ResponseBytes::Spliced { envelope, result } => (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            axum::body::Body::new(VectoredJsonBody::new([
                Bytes::from(envelope),
                result,
                Bytes::from_static(SUCCESS_END),
            ])),
        )
            .into_response(),
        ResponseBytes::Chunks(chunks) => (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            axum::body::Body::new(VectoredJsonBody::new(chunks)),
        )
            .into_response(),
    }
}

/// An HTTP body sent as frames that are already in memory, whose total length is
/// declared up front: the server then sends a `Content-Length` header, as it does for a
/// body of one buffer, and writes the frames one after the other without joining them.
#[derive(Debug)]
pub(crate) struct VectoredJsonBody<F = [Bytes; 3]> {
    /// The frames, the ones sent already left empty.
    frames: F,
    /// The first frame not sent yet.
    next: usize,
    /// Bytes not sent yet.
    remaining: u64,
}

impl<F: AsRef<[Bytes]>> VectoredJsonBody<F> {
    pub(crate) fn new(frames: F) -> Self {
        let remaining = frames.as_ref().iter().map(|frame| frame.len() as u64).sum();
        Self {
            frames,
            next: 0,
            remaining,
        }
    }
}

impl<F: AsMut<[Bytes]> + Unpin> Body for VectoredJsonBody<F> {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let body = self.get_mut();
        while let Some(frame) = body.frames.as_mut().get_mut(body.next) {
            body.next += 1;
            // Empty frames are skipped, never sent.
            if !frame.is_empty() {
                body.remaining = body.remaining.saturating_sub(frame.len() as u64);
                return Poll::Ready(Some(Ok(Frame::data(std::mem::take(frame)))));
            }
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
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

/// Appends `bytes` to `out` as a `0x`-prefixed lowercase hex JSON string.
pub(crate) fn write_hex_json(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    serde_utils::push_hex_prefixed(out, bytes);
    out.push(b'"');
}

/// Appends `value` to `out` as [`HexQuantity`] serializes it: a `0x`-prefixed hex JSON string
/// without leading zeros, `"0x0"` for zero.
pub(crate) fn write_quantity_json(out: &mut Vec<u8>, value: U256) {
    let mut text = [0u8; 66];
    serde_utils::write_hex_prefixed(&mut text, &value.to_big_endian());
    let digits = &text[2..];
    let zeros = digits.iter().take_while(|&&digit| digit == b'0').count();
    out.extend_from_slice(b"\"0x");
    // Zero keeps its last digit.
    out.extend_from_slice(&digits[zeros.min(digits.len() - 1)..]);
    out.push(b'"');
}

/// Appends `text` to `out` as a JSON string, as `serde_json` writes it.
pub(crate) fn write_str_json(out: &mut Vec<u8>, text: &str) -> serde_json::Result<()> {
    serde_json::to_writer(out, text)
}

/// Appends `items` to `out` as a JSON array, each written by `write`.
pub(crate) fn write_json_array<T>(
    out: &mut Vec<u8>,
    items: &[T],
    mut write: impl FnMut(&mut Vec<u8>, &T) -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    out.push(b'[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write(out, item)?;
    }
    out.push(b']');
    Ok(())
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
            write_batch(vec![
                b"{\"a\":1}".to_vec().into(),
                b"{\"b\":2}".to_vec().into()
            ]),
            br#"[{"a":1},{"b":2}]"#
        );
    }

    fn ids() -> [RpcRequestId; 4] {
        [
            RpcRequestId::Number(7),
            RpcRequestId::Number(u64::MAX),
            RpcRequestId::String(String::new()),
            RpcRequestId::String("a\"b\\c\u{1}é".to_string()),
        ]
    }

    fn raw_result(len: usize) -> Bytes {
        // A JSON string `len` bytes long.
        let mut raw = vec![b'x'; len.max(2)];
        raw[0] = b'"';
        raw[len.max(2) - 1] = b'"';
        Bytes::from(raw)
    }

    /// A response SHALL be byte for byte what the single-buffer writer writes, whether
    /// kept whole or spliced, and only large results SHALL be spliced.
    #[test]
    fn spliced_responses_are_the_bytes_written_whole() {
        for id in ids() {
            for len in [
                2,
                100,
                MIN_SPLICED_RESULT_BYTES - 1,
                MIN_SPLICED_RESULT_BYTES,
                3 * MIN_SPLICED_RESULT_BYTES + 5,
            ] {
                let raw = raw_result(len);
                let expected = written(id.clone(), Ok(RpcOutput::Raw(raw.clone())));
                let response = response_parts(&id, Ok::<_, RpcErr>(RpcOutput::Raw(raw)));
                assert_eq!(
                    matches!(response, ResponseBytes::Spliced { .. }),
                    len >= MIN_SPLICED_RESULT_BYTES,
                    "{len}"
                );
                assert_eq!(response.len(), expected.len());
                assert_eq!(response.into_vec(), expected);
            }
            for result in [
                Ok(RpcOutput::Value(serde_json::json!({"b": 1, "a": "x"}))),
                Err(RpcErr::Internal("boom".to_string())),
            ] {
                let expected = {
                    let mut buf = Vec::new();
                    let result = match &result {
                        Ok(RpcOutput::Value(value)) => Ok(RpcOutput::Value(value.clone())),
                        Ok(RpcOutput::Raw(raw)) => Ok(RpcOutput::Raw(raw.clone())),
                        Err(error) => Err(error.clone()),
                    };
                    write_response(&mut buf, &id, result);
                    buf
                };
                let response = response_parts(&id, result);
                assert!(matches!(response, ResponseBytes::Whole(_)));
                assert_eq!(response.into_vec(), expected);
            }
        }
    }

    /// A batch SHALL be the JSON array of its responses, whole or spliced, in a buffer
    /// allocated once at its exact length.
    #[test]
    fn batches_are_allocated_at_their_exact_length() {
        let id = RpcRequestId::Number(1);
        let large = raw_result(2 * MIN_SPLICED_RESULT_BYTES);
        let responses = || {
            vec![
                response_parts(&id, Ok::<_, RpcErr>(RpcOutput::Raw(large.clone()))),
                b"{\"a\":1}".to_vec().into(),
                response_parts(&id, Err::<RpcOutput, _>(RpcErr::Internal("x".into()))),
            ]
        };
        let expected = {
            let parts: Vec<Vec<u8>> = responses()
                .into_iter()
                .map(ResponseBytes::into_vec)
                .collect();
            let mut joined = b"[".to_vec();
            joined.extend_from_slice(&parts.join(&b","[..]));
            joined.push(b']');
            joined
        };
        let batch = write_batch(responses());
        assert_eq!(batch, expected);
        assert_eq!(batch.capacity(), batch.len());
        let single = write_batch(vec![b"{}".to_vec().into()]);
        assert_eq!(single, b"[{}]");
        assert_eq!(single.capacity(), single.len());
    }

    /// A batch holding spliced responses SHALL be written in chunks whose bytes are the
    /// ones [`write_batch`] writes, each spliced result kept as it is, in a chunk of its
    /// own; one with none SHALL be the very buffer `write_batch` writes.
    #[test]
    fn batches_keep_spliced_results_as_their_own_chunks() {
        let id = RpcRequestId::String("q".to_string());
        let large = raw_result(2 * MIN_SPLICED_RESULT_BYTES);
        let other = raw_result(3 * MIN_SPLICED_RESULT_BYTES + 1);
        let spliced =
            |raw: &Bytes| response_parts(&id, Ok::<_, RpcErr>(RpcOutput::Raw(raw.clone())));
        let small = || -> ResponseBytes { b"{\"a\":1}".to_vec().into() };
        let error = || response_parts(&id, Err::<RpcOutput, _>(RpcErr::Internal("x".into())));
        let batches: Vec<(Vec<ResponseBytes>, Vec<Option<&Bytes>>)> = vec![
            (vec![spliced(&large)], vec![Some(&large)]),
            (
                vec![spliced(&large), spliced(&other)],
                vec![Some(&large), Some(&other)],
            ),
            (vec![small(), spliced(&large), error()], vec![Some(&large)]),
            (
                vec![spliced(&large), small(), small(), spliced(&other), small()],
                vec![Some(&large), Some(&other)],
            ),
        ];
        for (responses, kept) in batches {
            let expected = {
                let copies: Vec<ResponseBytes> = responses
                    .iter()
                    .map(|response| {
                        ResponseBytes::Whole(response.parts().flatten().copied().collect())
                    })
                    .collect();
                write_batch(copies)
            };
            let batch = write_batch_vectored(responses);
            let ResponseBytes::Chunks(chunks) = &batch else {
                panic!("a batch with spliced responses is written in chunks");
            };
            // One chunk before each kept result, the result, and one after the last.
            assert_eq!(chunks.len(), 2 * kept.len() + 1);
            for (chunk, result) in chunks.iter().skip(1).step_by(2).zip(kept) {
                assert_eq!(chunk.as_ptr(), result.unwrap().as_ptr(), "kept as it is");
            }
            assert_eq!(batch.len(), expected.len());
            assert_eq!(batch.into_vec(), expected);
        }
        let whole = write_batch_vectored(vec![small(), error()]);
        assert!(matches!(whole, ResponseBytes::Whole(_)));
        assert_eq!(whole.into_vec(), write_batch(vec![small(), error()]));
    }

    /// The body SHALL yield its non-empty frames in order, declare exactly the bytes it
    /// has left, and end only once none are left.
    #[test]
    fn vectored_body_declares_what_is_left() {
        fn drain<F: AsMut<[Bytes]> + Unpin>(mut body: VectoredJsonBody<F>, expected: &[u8]) {
            let mut cx = Context::from_waker(std::task::Waker::noop());
            let mut sent = Vec::new();
            loop {
                let left = (expected.len() - sent.len()) as u64;
                assert_eq!(body.size_hint().exact(), Some(left));
                assert_eq!(body.is_end_stream(), left == 0);
                match Pin::new(&mut body).poll_frame(&mut cx) {
                    Poll::Ready(Some(Ok(frame))) => {
                        let data = frame.into_data().unwrap();
                        assert!(!data.is_empty());
                        sent.extend_from_slice(&data);
                    }
                    Poll::Ready(None) => break,
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(sent, expected);
            assert!(body.is_end_stream());
        }
        for frames in [
            [
                Bytes::from("{\"id\":1,"),
                Bytes::from("[1,2]"),
                Bytes::from("}"),
            ],
            [Bytes::from("{"), Bytes::new(), Bytes::from("}")],
            [Bytes::new(), Bytes::new(), Bytes::new()],
        ] {
            let expected: Vec<u8> = frames.iter().flat_map(|f| f.to_vec()).collect();
            drain(VectoredJsonBody::new(frames.clone()), &expected);
            // Any number of frames, as a batch written in chunks has.
            let mut many = frames.to_vec();
            many.extend(frames);
            let expected = [expected.clone(), expected].concat();
            drain(VectoredJsonBody::new(many), &expected);
        }
    }

    /// Over real HTTP/1.1 and cleartext HTTP/2 connections, a spliced response SHALL go
    /// out with an exact `Content-Length`, never chunked, as JSON, with the bytes the
    /// single-buffer writer writes.
    #[tokio::test]
    async fn spliced_http_responses_declare_their_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let id = RpcRequestId::String("q\"1".to_string());
        let raw = raw_result(300 * 1024 + 7);
        let expected = written(id.clone(), Ok(RpcOutput::Raw(raw.clone())));
        let router = axum::Router::new()
            .route(
                "/",
                axum::routing::post(move || {
                    let (id, raw) = (id.clone(), raw.clone());
                    async move {
                        let response = response_parts(&id, Ok::<_, RpcErr>(RpcOutput::Raw(raw)));
                        assert!(matches!(response, ResponseBytes::Spliced { .. }));
                        json_http_response_bytes(StatusCode::OK, response)
                    }
                }),
            )
            .layer(tower_http::cors::CorsLayer::permissive());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let server = tokio::spawn(crate::server::serve(
            listener,
            router,
            crate::server::HttpServerConfig::default(),
            stop.clone().cancelled_owned(),
        ));

        // HTTP/1.1, read off the socket as sent.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"POST / HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream.read_to_end(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        let head_end = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8_lossy(&response[..head_end]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(
            head.lines()
                .any(|line| line == format!("content-length: {}", expected.len())),
            "{head}"
        );
        assert!(
            head.lines()
                .any(|line| line == "content-type: application/json"),
            "{head}"
        );
        assert!(!head.contains("transfer-encoding"), "{head}");
        assert_eq!(&response[head_end + 4..], expected.as_slice());

        // Cleartext HTTP/2.
        let client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap();
        let response = client.post(format!("http://{addr}")).send().await.unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert_eq!(
            response.headers()["content-length"],
            expected.len().to_string().as_str()
        );
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            expected.as_slice()
        );

        stop.cancel();
        server.await.unwrap().unwrap();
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
