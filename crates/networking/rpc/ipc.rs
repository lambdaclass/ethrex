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
    io::{self, IoSlice},
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
};

use bytes::BytesMut;
use serde::de::IgnoredAny;
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info, warn};

use crate::{
    connection::{MessageTransport, run_connection},
    response::{ResponseBytes, null_id_error_bytes},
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

    async fn send(&mut self, message: String) -> bool {
        let mut slices = [IoSlice::new(message.as_bytes()), IoSlice::new(b"\n")];
        write_all_vectored(&mut self.writer, &mut slices)
            .await
            .is_ok()
    }

    /// Writes the response's parts and the line's end as they are, with as few writes as
    /// the socket takes: a large result is neither copied next to its envelope nor
    /// checked again to be text.
    async fn send_response(&mut self, response: ResponseBytes) -> bool {
        let [first, second, third] = response.parts();
        let mut slices = [
            IoSlice::new(first),
            IoSlice::new(second),
            IoSlice::new(third),
            IoSlice::new(b"\n"),
        ];
        write_all_vectored(&mut self.writer, &mut slices)
            .await
            .is_ok()
    }

    fn send_notifications(
        &mut self,
        entry: String,
    ) -> impl std::future::Future<Output = bool> + Send {
        // One notification per line is already the IPC framing.
        self.send(entry)
    }
}

/// Writes every byte of `slices`, in order, however few of them each write takes.
async fn write_all_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut slices: &mut [IoSlice<'_>],
) -> io::Result<()> {
    // Leading empty slices go first, so an empty write is never taken for a closed socket.
    IoSlice::advance_slices(&mut slices, 0);
    while !slices.is_empty() {
        let written = writer.write_vectored(slices).await?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        IoSlice::advance_slices(&mut slices, written);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{default_context_with_storage, setup_store};
    use tokio::io::{AsyncBufReadExt, BufReader};

    /// A writer that takes at most `max` bytes per write, vectored or not.
    struct Trickle {
        written: Vec<u8>,
        max: usize,
    }

    impl AsyncWrite for Trickle {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            let this = self.get_mut();
            let taken = buf.len().min(this.max);
            this.written.extend_from_slice(&buf[..taken]);
            std::task::Poll::Ready(Ok(taken))
        }

        fn poll_write_vectored(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> std::task::Poll<io::Result<usize>> {
            let this = self.get_mut();
            let mut left = this.max;
            let mut taken = 0;
            for buf in bufs {
                let part = buf.len().min(left);
                this.written.extend_from_slice(&buf[..part]);
                taken += part;
                left -= part;
                if left == 0 {
                    break;
                }
            }
            std::task::Poll::Ready(Ok(taken))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Every byte SHALL be written once and in order, however few each write takes, with
    /// empty parts anywhere; a socket that takes nothing SHALL fail the write.
    #[tokio::test]
    async fn vectored_writes_finish_after_partial_writes() {
        let parts: [&[u8]; 6] = [b"", b"{\"id\":1,", b"", b"[1,2,3]", b"}", b"\n"];
        let expected: Vec<u8> = parts.concat();
        for max in [1, 2, 3, 5, 8, 13, expected.len(), 1 << 20] {
            let mut writer = Trickle {
                written: Vec::new(),
                max,
            };
            let mut slices = parts.map(IoSlice::new);
            write_all_vectored(&mut writer, &mut slices).await.unwrap();
            assert_eq!(writer.written, expected, "{max} bytes per write");
        }
        let mut nothing_written = Trickle {
            written: Vec::new(),
            max: 0,
        };
        let mut slices = parts.map(IoSlice::new);
        let error = write_all_vectored(&mut nothing_written, &mut slices)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        let mut empty: [IoSlice<'_>; 2] = [IoSlice::new(b""), IoSlice::new(b"")];
        write_all_vectored(&mut nothing_written, &mut empty)
            .await
            .unwrap();
    }

    /// A large result SHALL reach an IPC client as the single-buffer writer writes it,
    /// on one line.
    #[tokio::test]
    async fn large_results_reach_ipc_clients_whole() {
        let storage = setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 1, 60).await;
        let context = default_context_with_storage(storage).await.into_detached();
        let request = r#"{"jsonrpc":"2.0","id":"big","method":"eth_getBlockByNumber","params":["latest",true]}"#;
        let expected = crate::rpc::serve_public_request(
            &serde_json::from_str(request).unwrap(),
            context.clone(),
        )
        .await;
        assert!(matches!(expected, ResponseBytes::Spliced { .. }));
        let expected = expected.into_vec();
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(serve_ipc_connection(server, context));
        let (reader, mut writer) = client.into_split();
        writer
            .write_all(format!("{request}{request}").as_bytes())
            .await
            .unwrap();
        let mut lines = BufReader::new(reader).lines();
        for _ in 0..2 {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(line.as_bytes(), expected.as_slice());
        }
    }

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
