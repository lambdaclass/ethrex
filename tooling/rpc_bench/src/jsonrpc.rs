//! JSON-RPC envelopes: building requests, judging responses, fingerprinting results.
//!
//! A response is judged by its top-level members only. Results legitimately carry
//! nested `error` fields (call-trace frames, simulated calls, bundle results), so a
//! byte scan for `"error"` would misreport good answers.

use serde::{Deserialize, Deserializer};
use serde_json::{Value, json, value::RawValue};

use crate::prng::fnv1a64;

/// How one HTTP 200 body answered its request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// `result` present and not `null`, no `error` (every element, for a batch).
    Ok,
    /// `result` is `null` and no `error` (at least one element, for a batch).
    NullResult,
    /// A top-level `error` member (on at least one element, for a batch).
    RpcError,
    /// Not a JSON-RPC response: invalid JSON, wrong shape or a batch of the wrong size.
    Malformed,
}

/// A top-level member: absent, or present with its raw text (which may be `null`).
#[derive(Default)]
enum Member<'a> {
    #[default]
    Absent,
    Present(&'a RawValue),
}

impl<'de: 'a, 'a> Deserialize<'de> for Member<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <&'a RawValue>::deserialize(deserializer).map(Member::Present)
    }
}

impl Member<'_> {
    fn is_present_non_null(&self) -> bool {
        matches!(self, Member::Present(raw) if raw.get() != "null")
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    result: Member<'a>,
    #[serde(borrow, default)]
    error: Member<'a>,
}

impl Envelope<'_> {
    fn verdict(&self) -> Verdict {
        if self.error.is_present_non_null() {
            return Verdict::RpcError;
        }
        match self.result {
            Member::Present(raw) if raw.get() == "null" => Verdict::NullResult,
            Member::Present(_) => Verdict::Ok,
            Member::Absent => Verdict::Malformed,
        }
    }
}

/// Judges a response body. `batch_len` is `None` for a single request and the number
/// of calls for a batch.
pub fn classify(body: &[u8], batch_len: Option<usize>) -> Verdict {
    match batch_len {
        None => match serde_json::from_slice::<Envelope>(body) {
            Ok(envelope) => envelope.verdict(),
            Err(_) => Verdict::Malformed,
        },
        Some(expected) => {
            let Ok(envelopes) = serde_json::from_slice::<Vec<Envelope>>(body) else {
                return Verdict::Malformed;
            };
            if envelopes.len() != expected {
                return Verdict::Malformed;
            }
            let mut verdict = Verdict::Ok;
            for envelope in &envelopes {
                match envelope.verdict() {
                    Verdict::Ok => {}
                    Verdict::Malformed => return Verdict::Malformed,
                    Verdict::RpcError => verdict = Verdict::RpcError,
                    Verdict::NullResult if verdict == Verdict::Ok => verdict = Verdict::NullResult,
                    Verdict::NullResult => {}
                }
            }
            verdict
        }
    }
}

/// A short description of the first error in a body, for error samples in reports.
pub fn error_summary(body: &[u8]) -> String {
    let parsed: Result<Value, _> = serde_json::from_slice(body);
    let error = match &parsed {
        Ok(Value::Object(map)) => map.get("error"),
        Ok(Value::Array(items)) => items
            .iter()
            .find_map(|item| item.get("error").filter(|e| !e.is_null())),
        _ => None,
    };
    match error {
        Some(error) => {
            let code = error.get("code").map(Value::to_string).unwrap_or_default();
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("<no message>");
            truncate(&format!("{code} {message}"), 160)
        }
        None => truncate(&String::from_utf8_lossy(body), 160),
    }
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// A stable fingerprint of the result(s) in a body: the result is re-serialized with
/// sorted object keys before hashing, so two servers that order fields differently
/// still agree. `None` when the body does not hold the expected results.
pub fn fingerprint(body: &[u8], batch_len: Option<usize>) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let mut canonical = String::new();
    match (batch_len, &value) {
        (None, Value::Object(map)) => write_canonical(map.get("result")?, &mut canonical),
        (Some(expected), Value::Array(items)) if items.len() == expected => {
            // Responses to a batch may arrive in any order; sort them by id.
            let mut by_id: Vec<(String, &Value)> = items
                .iter()
                .map(|item| {
                    let id = item.get("id").map(Value::to_string).unwrap_or_default();
                    item.get("result").map(|result| (id, result))
                })
                .collect::<Option<_>>()?;
            by_id.sort_by(|a, b| a.0.cmp(&b.0));
            canonical.push('[');
            for (i, (_, result)) in by_id.iter().enumerate() {
                if i > 0 {
                    canonical.push(',');
                }
                write_canonical(result, &mut canonical);
            }
            canonical.push(']');
        }
        _ => return None,
    }
    Some(format!("{:016x}", fnv1a64(canonical.as_bytes())))
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                if let Some(inner) = map.get(*key) {
                    write_canonical(inner, out);
                }
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// A single request object with id 1.
pub fn request(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
}

/// A batch of requests with ids `1..=n`.
pub fn batch(calls: &[(String, Value)]) -> Value {
    Value::Array(
        calls
            .iter()
            .enumerate()
            .map(|(i, (method, params))| {
                json!({"jsonrpc": "2.0", "id": i + 1, "method": method, "params": params})
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single(body: &str) -> Verdict {
        classify(body.as_bytes(), None)
    }

    #[test]
    fn result_without_error_is_ok() {
        assert_eq!(
            single(r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#),
            Verdict::Ok
        );
        assert_eq!(
            single(r#"{"jsonrpc":"2.0","id":1,"result":false}"#),
            Verdict::Ok
        );
        assert_eq!(
            single(r#"{"jsonrpc":"2.0","id":1,"result":[]}"#),
            Verdict::Ok
        );
    }

    #[test]
    fn http_200_with_error_member_is_an_rpc_error() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":4444,"message":"Pruned history unavailable"}}"#;
        assert_eq!(single(body), Verdict::RpcError);
        assert_eq!(
            error_summary(body.as_bytes()),
            "4444 Pruned history unavailable"
        );
    }

    #[test]
    fn error_wins_over_result() {
        let body =
            r#"{"jsonrpc":"2.0","id":1,"result":"0x1","error":{"code":-32000,"message":"x"}}"#;
        assert_eq!(single(body), Verdict::RpcError);
    }

    #[test]
    fn null_error_member_is_ignored() {
        assert_eq!(
            single(r#"{"id":1,"result":"0x1","error":null}"#),
            Verdict::Ok
        );
    }

    #[test]
    fn nested_error_fields_inside_a_result_are_not_errors() {
        // A call trace with a reverted frame and a simulated call that failed: both are
        // successful JSON-RPC answers.
        let trace = r#"{"jsonrpc":"2.0","id":1,"result":[{"txHash":"0xab","result":{"type":"CALL","error":"execution reverted","calls":[{"error":"out of gas"}]}}]}"#;
        assert_eq!(single(trace), Verdict::Ok);
        let simulate = r#"{"jsonrpc":"2.0","id":1,"result":[{"calls":[{"status":"0x0","error":{"code":3,"message":"execution reverted"}}]}]}"#;
        assert_eq!(single(simulate), Verdict::Ok);
        let error_string_value =
            r#"{"jsonrpc":"2.0","id":1,"result":{"note":"\"error\": nothing"}}"#;
        assert_eq!(single(error_string_value), Verdict::Ok);
    }

    #[test]
    fn null_result_is_reported_apart() {
        assert_eq!(
            single(r#"{"jsonrpc":"2.0","id":1,"result":null}"#),
            Verdict::NullResult
        );
    }

    #[test]
    fn non_json_rpc_bodies_are_malformed() {
        assert_eq!(single(""), Verdict::Malformed);
        assert_eq!(single("<html>bad gateway</html>"), Verdict::Malformed);
        assert_eq!(single(r#"{"jsonrpc":"2.0","id":1}"#), Verdict::Malformed);
        assert_eq!(
            single(r#"{"jsonrpc":"2.0","id":1,"result":"0x1""#),
            Verdict::Malformed
        );
        assert_eq!(single("[]"), Verdict::Malformed);
        assert_eq!(single("42"), Verdict::Malformed);
    }

    #[test]
    fn batches_are_judged_per_element() {
        let ok = r#"[{"id":1,"result":"0x1"},{"id":2,"result":"0x2"}]"#;
        assert_eq!(classify(ok.as_bytes(), Some(2)), Verdict::Ok);
        let one_error =
            r#"[{"id":1,"result":"0x1"},{"id":2,"error":{"code":-32602,"message":"bad"}}]"#;
        assert_eq!(classify(one_error.as_bytes(), Some(2)), Verdict::RpcError);
        assert_eq!(error_summary(one_error.as_bytes()), "-32602 bad");
        let one_null = r#"[{"id":1,"result":null},{"id":2,"result":"0x2"}]"#;
        assert_eq!(classify(one_null.as_bytes(), Some(2)), Verdict::NullResult);
        assert_eq!(classify(ok.as_bytes(), Some(3)), Verdict::Malformed);
        // A batch-level error object instead of an array.
        let whole = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"too big"}}"#;
        assert_eq!(classify(whole.as_bytes(), Some(2)), Verdict::Malformed);
    }

    #[test]
    fn fingerprints_ignore_key_order_and_envelope() {
        let a = r#"{"jsonrpc":"2.0","id":1,"result":{"b":1,"a":[{"y":2,"x":1}]}}"#;
        let b = r#"{"result":{"a":[{"x":1,"y":2}],"b":1},"id":7,"jsonrpc":"2.0"}"#;
        assert_eq!(
            fingerprint(a.as_bytes(), None),
            fingerprint(b.as_bytes(), None)
        );
        let c = r#"{"jsonrpc":"2.0","id":1,"result":{"b":2,"a":[{"y":2,"x":1}]}}"#;
        assert_ne!(
            fingerprint(a.as_bytes(), None),
            fingerprint(c.as_bytes(), None)
        );
        assert!(fingerprint(br#"{"error":{"code":1}}"#, None).is_none());
    }

    #[test]
    fn batch_fingerprints_ignore_response_order() {
        let a = r#"[{"id":1,"result":"0x1"},{"id":2,"result":"0x2"}]"#;
        let b = r#"[{"id":2,"result":"0x2"},{"id":1,"result":"0x1"}]"#;
        assert_eq!(
            fingerprint(a.as_bytes(), Some(2)),
            fingerprint(b.as_bytes(), Some(2))
        );
        assert!(fingerprint(a.as_bytes(), Some(3)).is_none());
    }

    #[test]
    fn batch_ids_are_sequential() {
        let body = batch(&[
            ("eth_chainId".to_string(), json!([])),
            ("eth_blockNumber".to_string(), json!([])),
        ]);
        assert_eq!(body[0]["id"], 1);
        assert_eq!(body[1]["id"], 2);
        assert_eq!(body[1]["method"], "eth_blockNumber");
    }
}
