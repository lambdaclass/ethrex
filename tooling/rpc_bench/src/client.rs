//! A plain pooled HTTP client for the control path: harvesting, validation, health
//! checks and metrics scrapes. The load path uses [`crate::transport`] instead, which
//! controls connections explicitly.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, Uri, header};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde_json::Value;

use crate::jsonrpc;

#[derive(Clone)]
pub struct RpcClient {
    client: Client<HttpConnector, Full<Bytes>>,
    url: Uri,
    timeout: Duration,
}

/// The answer to one call made by [`RpcClient::call`].
#[derive(Debug)]
pub enum CallResult {
    /// The `result` member (possibly `null`).
    Result(Value),
    /// The `error` member.
    Error { code: i64, message: String },
}

impl RpcClient {
    pub fn new(url: &str, timeout: Duration) -> Result<Self> {
        let url: Uri = url
            .parse()
            .with_context(|| format!("invalid URL {url:?}"))?;
        if url.scheme_str() != Some("http") {
            bail!("only http:// URLs are supported for JSON-RPC, got {url}");
        }
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);
        Ok(Self {
            client,
            url,
            timeout,
        })
    }

    pub fn url(&self) -> &Uri {
        &self.url
    }

    /// POSTs a raw body and returns the status and the full response body.
    pub async fn post(&self, body: Bytes) -> Result<(u16, Bytes)> {
        let request = Request::builder()
            .method(Method::POST)
            .uri(self.url.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(body))?;
        let exchange = async {
            let response = self.client.request(request).await?;
            let status = response.status().as_u16();
            let body = response.into_body().collect().await?.to_bytes();
            Ok::<_, anyhow::Error>((status, body))
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| anyhow!("timed out after {:?}", self.timeout))?
    }

    /// Calls one method and returns its `result` or `error`.
    pub async fn call(&self, method: &str, params: Value) -> Result<CallResult> {
        let body = serde_json::to_vec(&jsonrpc::request(method, params))?;
        let (status, body) = self.post(Bytes::from(body)).await?;
        if status != 200 {
            bail!(
                "{method}: HTTP {status}: {}",
                jsonrpc::truncate(&String::from_utf8_lossy(&body), 200)
            );
        }
        let mut value: Value = serde_json::from_slice(&body)
            .with_context(|| format!("{method}: response is not JSON"))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            return Ok(CallResult::Error {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        match value.get_mut("result") {
            Some(result) => Ok(CallResult::Result(result.take())),
            None => bail!("{method}: response has neither result nor error"),
        }
    }

    /// Calls one method and requires a non-null result.
    pub async fn expect(&self, method: &str, params: Value) -> Result<Value> {
        match self.call(method, params).await? {
            CallResult::Result(Value::Null) => bail!("{method}: null result"),
            CallResult::Result(value) => Ok(value),
            CallResult::Error { code, message } => bail!("{method}: error {code}: {message}"),
        }
    }

    /// Calls one method; `None` on a null result or a JSON-RPC error.
    pub async fn optional(&self, method: &str, params: Value) -> Result<Option<Value>> {
        match self.call(method, params).await? {
            CallResult::Result(Value::Null) | CallResult::Error { .. } => Ok(None),
            CallResult::Result(value) => Ok(Some(value)),
        }
    }

    pub async fn block_number(&self) -> Result<u64> {
        let value = self.expect("eth_blockNumber", Value::Array(vec![])).await?;
        parse_quantity(&value).context("eth_blockNumber")
    }

    /// GETs a URL on any http:// host and returns the body as text (metrics scrapes).
    pub async fn get_text(&self, url: &str) -> Result<String> {
        let uri: Uri = url
            .parse()
            .with_context(|| format!("invalid URL {url:?}"))?;
        let request = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .body(Full::new(Bytes::new()))?;
        let exchange = async {
            let response = self.client.request(request).await?;
            let status = response.status().as_u16();
            let body = response.into_body().collect().await?.to_bytes();
            if status != 200 {
                bail!("GET {url}: HTTP {status}");
            }
            Ok(String::from_utf8_lossy(&body).into_owned())
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| anyhow!("GET {url} timed out"))?
    }
}

/// Parses a hex quantity such as `"0x1b4"`.
pub fn parse_quantity(value: &Value) -> Result<u64> {
    let text = value
        .as_str()
        .ok_or_else(|| anyhow!("expected a hex string, got {value}"))?;
    parse_hex_u64(text)
}

pub fn parse_hex_u64(text: &str) -> Result<u64> {
    let digits = text
        .strip_prefix("0x")
        .ok_or_else(|| anyhow!("expected 0x-prefixed hex, got {text:?}"))?;
    if digits.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(digits, 16).with_context(|| format!("invalid hex quantity {text:?}"))
}

pub fn hex_quantity(n: u64) -> String {
    format!("0x{n:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities_parse_and_format() {
        assert_eq!(parse_hex_u64("0x0").unwrap(), 0);
        assert_eq!(parse_hex_u64("0x").unwrap(), 0);
        assert_eq!(parse_hex_u64("0x1b4").unwrap(), 436);
        assert!(parse_hex_u64("1b4").is_err());
        assert!(parse_hex_u64("0xzz").is_err());
        assert!(parse_quantity(&Value::Bool(false)).is_err());
        assert_eq!(hex_quantity(436), "0x1b4");
    }

    #[test]
    fn only_plain_http_urls_are_accepted() {
        assert!(RpcClient::new("http://127.0.0.1:8545", Duration::from_secs(1)).is_ok());
        assert!(RpcClient::new("https://127.0.0.1:8545", Duration::from_secs(1)).is_err());
        assert!(RpcClient::new("not a url", Duration::from_secs(1)).is_err());
    }
}
