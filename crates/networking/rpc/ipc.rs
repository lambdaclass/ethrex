//! JSON-RPC over a Unix domain socket (`--ipcpath`).
//!
//! A client writes JSON-RPC requests (objects or batches) one after the other, with or
//! without newlines between them, and reads one response per line, notifications
//! included: the socket serves `eth_subscribe` like a WebSocket does. It serves the same
//! namespaces as the public HTTP endpoint (`--http.api`).
//!
//! The socket file is created with mode `0600`, so only the node's user can connect. A
//! socket file left behind by a node that is gone is replaced; one a live node is serving
//! on, or any other kind of file, is not touched and the bind fails.

use std::{
    io,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
};

use bytes::BytesMut;
use serde::de::IgnoredAny;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info, warn};

use crate::{
    connection::{MessageTransport, run_connection},
    response::null_id_error_bytes,
    rpc::{RpcApiContext, dispatch_public_request, spawn_routed},
    utils::{RpcErr, RpcRequest},
};

/// Largest message an IPC client may send, the same as the default request body limit
/// of the public HTTP endpoint.
pub const IPC_MAX_MESSAGE_SIZE: usize = 2 * 1024 * 1024;

/// A failure to bind the IPC socket.
#[derive(Debug, thiserror::Error)]
#[error("failed to bind the IPC socket at {}: {source}", path.display())]
pub struct IpcBindError {
    pub path: PathBuf,
    #[source]
    pub source: io::Error,
}

/// The IPC socket, bound and ready to serve.
pub struct IpcListener {
    listener: UnixListener,
    path: PathBuf,
}

impl IpcListener {
    /// Binds the socket at `path`, replacing a stale socket file there.
    pub fn bind(path: &Path) -> Result<Self, IpcBindError> {
        let fail = |source| IpcBindError {
            path: path.to_path_buf(),
            source,
        };
        remove_stale_socket(path).map_err(fail)?;
        let listener = UnixListener::bind(path).map_err(fail)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(fail)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Serves connections until `shutdown` completes, then closes them and removes the
    /// socket file.
    pub async fn serve<F>(self, context: RpcApiContext, shutdown: F) -> io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        info!("IPC server listening on {}", self.path.display());
        let connections = TaskTracker::new();
        let closing = CancellationToken::new();
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            let stream = tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(err) => {
                        error!("Failed to accept an IPC connection: {err}");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        continue;
                    }
                },
                () = &mut shutdown => break,
            };
            let context = context.clone();
            let closing = closing.clone();
            connections.spawn(async move {
                tokio::select! {
                    () = serve_ipc_connection(stream, context) => {}
                    () = closing.cancelled() => {}
                }
            });
        }
        closing.cancel();
        connections.close();
        connections.wait().await;
        if let Err(err) = std::fs::remove_file(&self.path) {
            warn!(
                "Failed to remove the IPC socket at {}: {err}",
                self.path.display()
            );
        }
        Ok(())
    }
}

/// Removes the socket file a previous run left at `path`. Fails if a node still serves
/// on it or if the path is something other than a socket.
fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the path exists and is not a socket",
        ));
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another process is serving on this socket",
        ));
    }
    debug!("Removing the stale IPC socket at {}", path.display());
    std::fs::remove_file(path)
}

/// Serves one IPC connection as a public JSON-RPC connection.
pub(crate) async fn serve_ipc_connection(stream: UnixStream, context: RpcApiContext) {
    let (reader, writer) = stream.into_split();
    let mut transport = IpcTransport {
        reader,
        writer,
        buffer: BytesMut::with_capacity(8 * 1024),
    };
    let route_context = context.clone();
    let route = move |request: RpcRequest| {
        let context = route_context.clone();
        async move { dispatch_public_request(&request, context).await }
    };
    run_connection(&mut transport, &context, &route, |wrapper| {
        spawn_routed(wrapper, route.clone())
    })
    .await;
}

fn too_large() -> RpcErr {
    RpcErr::InvalidRequest(format!(
        "message exceeds the {IPC_MAX_MESSAGE_SIZE} byte limit"
    ))
}

/// The two halves of an IPC connection and the bytes read but not yet handed out.
struct IpcTransport {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    buffer: BytesMut,
}

/// What the buffer holds at its start.
enum Framed {
    /// A whole JSON value, this many bytes long.
    Message(usize),
    /// Only whitespace.
    Empty,
    /// The start of a value still being written.
    Incomplete,
    /// Bytes that are not JSON.
    Invalid,
}

impl IpcTransport {
    fn frame(&self) -> Framed {
        let mut values =
            serde_json::Deserializer::from_slice(&self.buffer).into_iter::<IgnoredAny>();
        match values.next() {
            None => Framed::Empty,
            Some(Ok(_)) => Framed::Message(values.byte_offset()),
            Some(Err(err)) if err.is_eof() => Framed::Incomplete,
            Some(Err(_)) => Framed::Invalid,
        }
    }

    /// Answers a message that cannot be read as JSON, after which the connection is
    /// closed: there is no telling where the next message would start.
    async fn reject(&mut self, error: RpcErr) {
        let mut response = null_id_error_bytes(error);
        response.push(b'\n');
        let _ = self.writer.write_all(&response).await;
    }
}

impl MessageTransport for IpcTransport {
    async fn recv(&mut self) -> Option<String> {
        loop {
            match self.frame() {
                Framed::Message(length) if length > IPC_MAX_MESSAGE_SIZE => {
                    self.reject(too_large()).await;
                    return None;
                }
                Framed::Message(length) => {
                    let message = self.buffer.split_to(length);
                    return match String::from_utf8(message.to_vec()) {
                        Ok(message) => Some(message),
                        Err(_) => {
                            self.reject(RpcErr::InvalidRequest(
                                "message is not valid UTF-8".to_string(),
                            ))
                            .await;
                            None
                        }
                    };
                }
                Framed::Empty => self.buffer.clear(),
                Framed::Incomplete if self.buffer.len() > IPC_MAX_MESSAGE_SIZE => {
                    self.reject(too_large()).await;
                    return None;
                }
                Framed::Incomplete => {}
                Framed::Invalid => {
                    let mut response = crate::rpc::ws_error_response(None, -32700, "Parse error");
                    response.push('\n');
                    let _ = self.writer.write_all(response.as_bytes()).await;
                    return None;
                }
            }
            // Reading into the buffer is cancel-safe: bytes read stay in it.
            match self.reader.read_buf(&mut self.buffer).await {
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    async fn send(&mut self, mut message: String) -> bool {
        message.push('\n');
        self.writer.write_all(message.as_bytes()).await.is_ok()
    }

    fn send_notifications(
        &mut self,
        entry: String,
    ) -> impl std::future::Future<Output = bool> + Send {
        // One notification per line is already the IPC framing.
        self.send(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{default_context_with_storage, setup_store};
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn a_stale_socket_is_replaced_and_anything_else_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.ipc");

        // A socket nobody serves on any more.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        remove_stale_socket(&path).unwrap();
        assert!(!path.exists());

        // A socket a live process serves on.
        let live = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let err = remove_stale_socket(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(path.exists());
        drop(live);
        std::fs::remove_file(&path).unwrap();

        // Not a socket at all.
        std::fs::write(&path, b"keep me").unwrap();
        let err = remove_stale_socket(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
    }

    /// A message over the size limit gets an error and its connection is closed.
    #[tokio::test]
    async fn oversize_messages_are_refused() {
        let context = default_context_with_storage(setup_store().await)
            .await
            .into_detached();
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(serve_ipc_connection(server, context));
        let (reader, mut writer) = client.into_split();
        let oversize = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":["{}"]}}"#,
            "a".repeat(IPC_MAX_MESSAGE_SIZE)
        );
        // The server stops reading once it refuses the message, so the rest of the
        // write may fail.
        let _ = writer.write_all(oversize.as_bytes()).await;
        let mut lines = BufReader::new(reader).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["error"]["code"], -32600, "{response}");
        assert!(response["id"].is_null());
        assert!(
            lines.next_line().await.unwrap().is_none(),
            "connection closed"
        );
    }

    /// Malformed JSON gets a parse error and the connection is closed.
    #[tokio::test]
    async fn malformed_json_is_answered_and_closes_the_connection() {
        let context = default_context_with_storage(setup_store().await)
            .await
            .into_detached();
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(serve_ipc_connection(server, context));
        let (reader, mut writer) = client.into_split();
        writer.write_all(b"{]\n").await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let response: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["error"]["code"], -32700, "{response}");
        assert!(
            lines.next_line().await.unwrap().is_none(),
            "connection closed"
        );
    }
}
