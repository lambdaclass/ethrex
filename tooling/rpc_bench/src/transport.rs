//! Load-path connections: HTTP/1.1, HTTP/2 over cleartext (prior knowledge) and Unix
//! domain sockets (IPC).
//!
//! Each worker of the open-loop runner owns one [`Caller`], which carries at most one
//! request at a time. HTTP/1.1 and IPC callers each own a connection; HTTP/2 callers
//! share a few multiplexed connections, so `connections x streams` requests can be in
//! flight at once.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::{http1, http2};
use hyper::{Method, Request, Uri, header};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Http1,
    Http2,
    Ipc,
}

/// Where and how to send load.
#[derive(Debug)]
pub struct Endpoint {
    pub kind: TransportKind,
    uri: Uri,
    authority: String,
    path: String,
    ipc_path: Option<PathBuf>,
}

impl Endpoint {
    pub fn new(kind: TransportKind, url: &str, ipc_path: Option<PathBuf>) -> Result<Self> {
        let uri: Uri = url
            .parse()
            .with_context(|| format!("invalid URL {url:?}"))?;
        if kind != TransportKind::Ipc && uri.scheme_str() != Some("http") {
            bail!("--url must be http://host:port for HTTP transports, got {url}");
        }
        if kind == TransportKind::Ipc && ipc_path.is_none() {
            bail!("--transport ipc needs --ipc <socket path>");
        }
        let authority = uri
            .authority()
            .map(|a| a.as_str().to_string())
            .unwrap_or_default();
        let path = uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        Ok(Self {
            kind,
            uri,
            authority,
            path,
            ipc_path,
        })
    }

    pub fn describe(&self) -> String {
        match (&self.kind, &self.ipc_path) {
            (TransportKind::Ipc, Some(path)) => format!("ipc://{}", path.display()),
            _ => self.uri.to_string(),
        }
    }

    async fn tcp(&self) -> Result<TcpStream> {
        let stream = TcpStream::connect(&self.authority)
            .await
            .with_context(|| format!("connecting to {}", self.authority))?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    pub async fn connect_http1(&self) -> Result<http1::SendRequest<Full<Bytes>>> {
        let io = TokioIo::new(self.tcp().await?);
        let (sender, connection) = http1::handshake(io).await?;
        tokio::spawn(async move {
            // The connection ends when the caller drops its sender or the peer closes.
            let _ = connection.await;
        });
        Ok(sender)
    }

    pub async fn connect_http2(&self) -> Result<http2::SendRequest<Full<Bytes>>> {
        let io = TokioIo::new(self.tcp().await?);
        let (sender, connection) = http2::Builder::new(TokioExecutor::new())
            .adaptive_window(true)
            .handshake(io)
            .await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(sender)
    }

    async fn connect_ipc(&self) -> Result<IpcConnection> {
        let path = self
            .ipc_path
            .as_ref()
            .ok_or_else(|| anyhow!("no IPC socket path"))?;
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .with_context(|| format!("connecting to {}", path.display()))?;
        Ok(IpcConnection {
            stream,
            buffer: BytesMut::with_capacity(64 * 1024),
        })
    }

    fn http1_request(&self, body: Bytes) -> Result<Request<Full<Bytes>>> {
        Ok(Request::builder()
            .method(Method::POST)
            .uri(self.path.as_str())
            .header(header::HOST, self.authority.as_str())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(body))?)
    }

    fn http2_request(&self, body: Bytes) -> Result<Request<Full<Bytes>>> {
        Ok(Request::builder()
            .method(Method::POST)
            .uri(self.uri.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(body))?)
    }
}

/// One response as seen by the load generator.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: Bytes,
}

enum Connection {
    Http1(http1::SendRequest<Full<Bytes>>),
    Http2(http2::SendRequest<Full<Bytes>>),
    Ipc(IpcConnection),
}

/// A worker's handle on the server: sends one request at a time and reconnects after a
/// failure.
pub struct Caller {
    endpoint: Arc<Endpoint>,
    connection: Option<Connection>,
}

impl Caller {
    pub fn new(endpoint: Arc<Endpoint>) -> Self {
        Self {
            endpoint,
            connection: None,
        }
    }

    /// A caller multiplexed on an existing HTTP/2 connection.
    pub fn shared_http2(endpoint: Arc<Endpoint>, sender: http2::SendRequest<Full<Bytes>>) -> Self {
        Self {
            endpoint,
            connection: Some(Connection::Http2(sender)),
        }
    }

    /// Opens the connection now, so set-up time is not charged to the first request.
    pub async fn connect(&mut self) -> Result<()> {
        if self.connection.is_none() {
            self.connection = Some(match self.endpoint.kind {
                TransportKind::Http1 => Connection::Http1(self.endpoint.connect_http1().await?),
                TransportKind::Http2 => Connection::Http2(self.endpoint.connect_http2().await?),
                TransportKind::Ipc => Connection::Ipc(self.endpoint.connect_ipc().await?),
            });
        }
        Ok(())
    }

    /// Drops the connection; the next call reconnects. Used after timeouts, when the
    /// connection may still carry a late response.
    pub fn reset(&mut self) {
        self.connection = None;
    }

    pub async fn call(&mut self, body: Bytes) -> Result<Reply> {
        self.connect().await?;
        let result = match self.connection.as_mut() {
            Some(Connection::Http1(sender)) => {
                sender.ready().await?;
                let request = self.endpoint.http1_request(body)?;
                let response = sender.send_request(request).await?;
                let status = response.status().as_u16();
                let body = response.into_body().collect().await?.to_bytes();
                Ok(Reply { status, body })
            }
            Some(Connection::Http2(sender)) => {
                sender.ready().await?;
                let request = self.endpoint.http2_request(body)?;
                let response = sender.send_request(request).await?;
                let status = response.status().as_u16();
                let body = response.into_body().collect().await?.to_bytes();
                Ok(Reply { status, body })
            }
            Some(Connection::Ipc(connection)) => connection.call(&body).await,
            None => Err(anyhow!("not connected")),
        };
        if result.is_err() {
            self.reset();
        }
        result
    }
}

/// A Unix-socket JSON-RPC connection: requests are written as JSON text and each
/// response is one complete JSON value read back from the stream.
struct IpcConnection {
    stream: tokio::net::UnixStream,
    buffer: BytesMut,
}

impl IpcConnection {
    async fn call(&mut self, body: &[u8]) -> Result<Reply> {
        self.stream.write_all(body).await?;
        self.stream.write_all(b"\n").await?;
        let mut framer = JsonFramer::default();
        loop {
            if let Some(end) = framer.scan(&self.buffer)? {
                let frame = self.buffer.split_to(end).freeze();
                return Ok(Reply {
                    status: 200,
                    body: frame,
                });
            }
            let read = self.stream.read_buf(&mut self.buffer).await?;
            if read == 0 {
                bail!("IPC peer closed the connection");
            }
        }
    }
}

/// Finds where one complete top-level JSON object or array ends in a growing buffer.
///
/// It tracks nesting depth, strings and escapes, so braces inside string values do not
/// end a frame early. Leading whitespace (the newline after a previous response) is part
/// of the frame and is ignored by JSON parsers.
#[derive(Debug, Default)]
pub struct JsonFramer {
    depth: usize,
    in_string: bool,
    escaped: bool,
    started: bool,
    scanned: usize,
}

impl JsonFramer {
    /// Scans bytes not yet seen and returns the frame length once a value is complete.
    pub fn scan(&mut self, buffer: &[u8]) -> Result<Option<usize>> {
        while self.scanned < buffer.len() {
            let byte = buffer[self.scanned];
            self.scanned += 1;
            if !self.started {
                match byte {
                    b' ' | b'\t' | b'\r' | b'\n' => continue,
                    b'{' | b'[' => {
                        self.started = true;
                        self.depth = 1;
                        continue;
                    }
                    other => bail!(
                        "IPC response does not start with an object or array (byte {other:#04x})"
                    ),
                }
            }
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => self.in_string = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        return Ok(Some(self.scanned));
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_all(chunks: &[&[u8]]) -> Option<usize> {
        let mut framer = JsonFramer::default();
        let mut buffer = Vec::new();
        for chunk in chunks {
            buffer.extend_from_slice(chunk);
            if let Some(end) = framer.scan(&buffer).unwrap() {
                return Some(end);
            }
        }
        None
    }

    #[test]
    fn frames_a_value_split_across_reads() {
        let text = br#"{"jsonrpc":"2.0","id":1,"result":{"a":[1,2,{"b":"}"}]}}"#;
        let (left, right) = text.split_at(17);
        assert_eq!(frame_all(&[left, right]), Some(text.len()));
    }

    #[test]
    fn braces_and_escaped_quotes_inside_strings_do_not_end_a_frame() {
        let text = br#"{"result":"a \"}\" b ]","x":"\\"}"#;
        assert_eq!(frame_all(&[text]), Some(text.len()));
    }

    #[test]
    fn stops_at_the_first_complete_value() {
        let text = b"\n[{\"id\":1},{\"id\":2}]\n{\"id\":3}";
        assert_eq!(frame_all(&[text]), Some(20));
    }

    #[test]
    fn incomplete_values_wait_for_more_bytes() {
        assert_eq!(frame_all(&[br#"{"result":[1,2"#]), None);
    }

    #[test]
    fn rejects_non_container_values() {
        let mut framer = JsonFramer::default();
        assert!(framer.scan(b"  42").is_err());
    }

    #[test]
    fn endpoint_validation() {
        assert!(Endpoint::new(TransportKind::Http1, "http://127.0.0.1:8545", None).is_ok());
        assert!(Endpoint::new(TransportKind::Http2, "ws://127.0.0.1:8546", None).is_err());
        assert!(Endpoint::new(TransportKind::Ipc, "http://127.0.0.1:8545", None).is_err());
        let ipc = Endpoint::new(
            TransportKind::Ipc,
            "http://127.0.0.1:8545",
            Some(PathBuf::from("/tmp/node.ipc")),
        )
        .unwrap();
        assert_eq!(ipc.describe(), "ipc:///tmp/node.ipc");
    }
}
