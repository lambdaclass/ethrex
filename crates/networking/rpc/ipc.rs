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

use bytes::{Buf, BytesMut};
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
    connection::{
        MessageTransport, check_message, invalid_request_response, parse_error_response,
        run_connection,
    },
    response::{ResponseBytes, null_id_error_bytes},
    rpc::{RpcApiContext, RpcRequestWrapper, dispatch_public_request, spawn_public},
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
    dev: u64,
    ino: u64,
    cleaned_up: bool,
}

impl IpcListener {
    /// Binds the socket at `path`, replacing a stale socket file there.
    pub fn bind(path: &Path) -> Result<Self, IpcBindError> {
        use std::os::unix::fs::MetadataExt;
        let fail = |source| IpcBindError {
            path: path.to_path_buf(),
            source,
        };
        remove_stale_socket(path).map_err(fail)?;
        let listener = UnixListener::bind(path).map_err(fail)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(fail)?;
        let meta = std::fs::symlink_metadata(path).map_err(fail)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
            cleaned_up: false,
        })
    }

    /// Removes the socket pathname at most once and ONLY if it still identifies the exact
    /// `(dev, ino)` inode created by [`Self::bind`], so shutdown or early `Drop` can never delete
    /// a replacement socket or unrelated file placed at the same path.
    fn remove_owned_socket(&mut self) -> io::Result<()> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if self.cleaned_up {
            return Ok(());
        }
        self.cleaned_up = true;
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        if !meta.file_type().is_socket() || meta.dev() != self.dev || meta.ino() != self.ino {
            return Ok(());
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Serves connections until `shutdown` completes, then closes them and removes the
    /// socket file.
    pub async fn serve<F>(mut self, context: RpcApiContext, shutdown: F) -> io::Result<()>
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
        if let Err(err) = self.remove_owned_socket() {
            warn!(
                "Failed to remove the IPC socket at {}: {err}",
                self.path.display()
            );
        }
        Ok(())
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        let _ = self.remove_owned_socket();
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
        incomplete: false,
    };
    let shared_context = std::sync::Arc::new(context.clone());
    let route_context = std::sync::Arc::clone(&shared_context);
    let route = move |request: RpcRequest| {
        let context = std::sync::Arc::clone(&route_context);
        async move { dispatch_public_request(&request, &context).await }
    };
    run_connection(&mut transport, &context, &route, |wrapper| {
        spawn_public(wrapper, std::sync::Arc::clone(&shared_context))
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
    /// Whether the message at the start of the buffer was found still being written: until
    /// it is whole, it is only scanned for its end, which costs less than reading it as a
    /// request every time more of it arrives.
    incomplete: bool,
}

/// What the buffer holds at its start.
enum Framed {
    /// A whole request or batch, this many bytes long.
    Request(RpcRequestWrapper, usize),
    /// A whole JSON value that is not a request or a batch of them, this many bytes long.
    NotRequest(usize),
    /// Only whitespace.
    Empty,
    /// The start of a value still being written.
    Incomplete,
    /// Bytes that are not JSON.
    Invalid,
}

impl IpcTransport {
    /// Reads the message at the start of the buffer. A message already whole is read as a
    /// request straight from the buffer, in one pass, and scanned again as plain JSON only
    /// if it is not one, to tell what it is. A message still being written is scanned for
    /// its end each time more of it arrives, and read as a request once, when whole.
    fn frame(&mut self) -> Framed {
        if !self.incomplete {
            let mut requests =
                serde_json::Deserializer::from_slice(&self.buffer).into_iter::<RpcRequestWrapper>();
            match requests.next() {
                None => return Framed::Empty,
                Some(Ok(wrapper)) => return Framed::Request(wrapper, requests.byte_offset()),
                Some(Err(err)) if err.is_eof() => {
                    self.incomplete = true;
                    return Framed::Incomplete;
                }
                // The error alone cannot tell a value that is not a request from bytes that
                // are not JSON, or from a value not yet whole: it stops at the first problem,
                // and a value of the wrong type can come before a syntax error or the end.
                Some(Err(_)) => {}
            }
        }
        let mut values =
            serde_json::Deserializer::from_slice(&self.buffer).into_iter::<IgnoredAny>();
        match values.next() {
            None => {
                self.incomplete = false;
                Framed::Empty
            }
            Some(Ok(_)) => {
                let length = values.byte_offset();
                if std::mem::take(&mut self.incomplete)
                    && let Ok(wrapper) = serde_json::from_slice(&self.buffer[..length])
                {
                    Framed::Request(wrapper, length)
                } else {
                    Framed::NotRequest(length)
                }
            }
            Some(Err(err)) if err.is_eof() => {
                self.incomplete = true;
                Framed::Incomplete
            }
            Some(Err(_)) => Framed::Invalid,
        }
    }

    /// Takes the whole message of `length` bytes at the start of the buffer off it. `false`
    /// if it is not UTF-8.
    fn take_message(&mut self, length: usize) -> bool {
        let utf8 = std::str::from_utf8(&self.buffer[..length]).is_ok();
        self.buffer.advance(length);
        utf8
    }

    /// Answers a message that cannot be read as JSON, after which the connection is
    /// closed: there is no telling where the next message would start.
    async fn reject(&mut self, error: RpcErr) {
        let mut response = null_id_error_bytes(error);
        response.push(b'\n');
        let _ = self.writer.write_all(&response).await;
    }

    async fn reject_not_utf8(&mut self) {
        self.reject(RpcErr::InvalidRequest(
            "message is not valid UTF-8".to_string(),
        ))
        .await;
    }
}

impl MessageTransport for IpcTransport {
    async fn recv(&mut self) -> Option<Result<RpcRequestWrapper, String>> {
        loop {
            match self.frame() {
                Framed::Request(_, length) | Framed::NotRequest(length)
                    if length > IPC_MAX_MESSAGE_SIZE =>
                {
                    self.reject(too_large()).await;
                    return None;
                }
                Framed::Request(wrapper, length) => {
                    if !self.take_message(length) {
                        self.reject_not_utf8().await;
                        return None;
                    }
                    return Some(check_message(wrapper));
                }
                Framed::NotRequest(length) => {
                    if !self.take_message(length) {
                        self.reject_not_utf8().await;
                        return None;
                    }
                    return Some(Err(invalid_request_response()));
                }
                Framed::Empty => self.buffer.clear(),
                Framed::Incomplete if self.buffer.len() > IPC_MAX_MESSAGE_SIZE => {
                    self.reject(too_large()).await;
                    return None;
                }
                Framed::Incomplete => {}
                Framed::Invalid => {
                    let mut response = parse_error_response();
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
        let written = if let ResponseBytes::Chunks(_) = &response {
            // A batch holding large results, in as many parts as it has chunks.
            let mut slices: Vec<IoSlice<'_>> = response
                .parts()
                .map(IoSlice::new)
                .chain(std::iter::once(IoSlice::new(b"\n")))
                .collect();
            write_all_vectored(&mut self.writer, &mut slices).await
        } else {
            // Three parts at most, the line's end after them.
            let mut slices = [IoSlice::new(b"\n"); 4];
            for (slice, part) in slices.iter_mut().zip(response.parts()) {
                *slice = IoSlice::new(part);
            }
            write_all_vectored(&mut self.writer, &mut slices).await
        };
        written.is_ok()
    }

    fn feed_notifications(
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
        let expected =
            crate::rpc::serve_public_request(&serde_json::from_str(request).unwrap(), &context)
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

    /// A batch holding more large results than one vectored write takes slices SHALL
    /// reach an IPC client as the JSON array of its responses, on one line.
    #[tokio::test]
    async fn large_result_batches_reach_ipc_clients_whole() {
        let storage = setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 1, 60).await;
        let context = default_context_with_storage(storage).await.into_detached();
        let request = r#"{"jsonrpc":"2.0","id":"big","method":"eth_getBlockByNumber","params":["latest",true]}"#;
        let single =
            crate::rpc::serve_public_request(&serde_json::from_str(request).unwrap(), &context)
                .await
                .into_vec();
        // Two slices per result and one after the last, past the 1024 a write takes.
        let count = 600;
        let batch = format!("[{}]", vec![request; count].join(","));
        let expected = format!(
            "[{}]",
            vec![String::from_utf8(single).unwrap(); count].join(",")
        );
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(serve_ipc_connection(server, context));
        let (reader, mut writer) = client.into_split();
        writer.write_all(batch.as_bytes()).await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(30), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(line.len(), expected.len());
        assert!(line == expected);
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

    /// A client of an IPC connection, reading one JSON value per line.
    struct LineClient {
        lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
        writer: OwnedWriteHalf,
    }

    impl LineClient {
        async fn connect() -> Self {
            let context = default_context_with_storage(setup_store().await)
                .await
                .into_detached();
            let (client, server) = UnixStream::pair().unwrap();
            tokio::spawn(serve_ipc_connection(server, context));
            let (reader, writer) = client.into_split();
            Self {
                lines: BufReader::new(reader).lines(),
                writer,
            }
        }

        /// The next line, or `None` once the server closed the connection.
        async fn next(&mut self) -> Option<serde_json::Value> {
            let line =
                tokio::time::timeout(std::time::Duration::from_secs(10), self.lines.next_line())
                    .await
                    .expect("timed out waiting for a line")
                    .unwrap()?;
            Some(serde_json::from_str(&line).unwrap())
        }

        /// The next `count` lines, which must all come.
        async fn take(&mut self, count: usize) -> Vec<serde_json::Value> {
            let mut lines = Vec::with_capacity(count);
            for _ in 0..count {
                lines.push(self.next().await.expect("connection closed early"));
            }
            lines
        }
    }

    fn chain_id_request(id: u64) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"eth_chainId","params":[]}}"#)
    }

    /// The error code of the responses in `responses` with a null id, sorted.
    fn null_id_error_codes(responses: &[serde_json::Value]) -> Vec<i64> {
        let mut codes: Vec<i64> = responses
            .iter()
            .filter(|response| response.is_object() && response["id"].is_null())
            .map(|response| response["error"]["code"].as_i64().unwrap())
            .collect();
        codes.sort_unstable();
        codes
    }

    /// Requests, batches and JSON values that are neither, written back to back in one go
    /// with no separator, SHALL each get their own answer: a response per request or batch,
    /// `-32600` for a value that is not a request, an empty or oversize batch, the limit
    /// error for a batch over the `eth_getProof` key cap, `-32602` under its own id for a
    /// batch's one call over that cap on its own, and the connection stays open.
    #[tokio::test]
    async fn back_to_back_messages_are_told_apart_and_answered() {
        let mut client = LineClient::connect().await;
        let oversize_batch = format!(
            "[{}]",
            vec![chain_id_request(9); crate::rpc::MAX_BATCH_SIZE + 1].join(",")
        );
        // Two calls within the key cap on their own, over it together. A call over the cap
        // on its own is not counted: its parser answers it with -32602 under its id.
        let proof_call = |id: u64, count: usize| {
            let keys = vec![format!("\"0x{}\"", "00".repeat(32)); count].join(",");
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"eth_getProof","params":["0x{}",[{keys}],"latest"]}}"#,
                "00".repeat(20)
            )
        };
        let proof_batch = format!("[{},{}]", proof_call(3, 1024), proof_call(6, 1));
        let oversize_proof_batch = format!("[{}]", proof_call(10, 1025));
        let messages = [
            chain_id_request(1),
            r#"{"not":"a request"}"#.to_string(),
            "[]".to_string(),
            r#""text""#.to_string(),
            format!("[{}]", chain_id_request(2)),
            oversize_batch,
            proof_batch,
            oversize_proof_batch,
            " \n\t".to_string(),
            chain_id_request(4),
        ];
        client
            .writer
            .write_all(messages.concat().as_bytes())
            .await
            .unwrap();
        let responses = client.take(9).await;
        let by_id = |id: u64| {
            responses
                .iter()
                .find(|response| response["id"] == id)
                .unwrap_or_else(|| panic!("no response with id {id}: {responses:?}"))
        };
        assert!(by_id(1)["result"].is_string(), "{responses:?}");
        assert!(by_id(4)["result"].is_string(), "{responses:?}");
        let batch_with_first_id = |id: u64| {
            responses
                .iter()
                .find(|response| response.is_array() && response[0]["id"] == id)
                .unwrap_or_else(|| panic!("no batch answered with id {id}: {responses:?}"))
        };
        let batch = batch_with_first_id(2);
        assert_eq!(batch.as_array().map(Vec::len), Some(1), "{batch}");
        let oversize_proof = batch_with_first_id(10);
        assert_eq!(
            oversize_proof.as_array().map(Vec::len),
            Some(1),
            "{oversize_proof}"
        );
        assert_eq!(
            oversize_proof[0]["error"]["code"], -32602,
            "{oversize_proof}"
        );
        let limit_code =
            crate::utils::RpcErrorMetadata::from(RpcErr::LimitExceeded(String::new())).code;
        let mut expected = vec![-32600, -32600, -32600, -32600, i64::from(limit_code)];
        expected.sort_unstable();
        assert_eq!(null_id_error_codes(&responses), expected, "{responses:?}");

        // Still open.
        client
            .writer
            .write_all(chain_id_request(5).as_bytes())
            .await
            .unwrap();
        assert_eq!(client.next().await.unwrap()["id"], 5);
    }

    /// Messages that arrive a few bytes at a time SHALL be answered once whole, including a
    /// value that is not a request and whose start already shows it is not one.
    #[tokio::test]
    async fn trickled_messages_are_answered_once_whole() {
        let mut client = LineClient::connect().await;
        let bytes = format!("{}[1, 2]\n{}", chain_id_request(7), chain_id_request(8));
        for chunk in bytes.as_bytes().chunks(5) {
            client.writer.write_all(chunk).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let responses = client.take(3).await;
        for id in [7, 8] {
            assert!(
                responses
                    .iter()
                    .any(|response| response["id"] == id && response["result"].is_string()),
                "{responses:?}"
            );
        }
        assert_eq!(null_id_error_codes(&responses), [-32600], "{responses:?}");
    }

    /// A message that is JSON but not UTF-8, whether the bytes are in a field a request
    /// reads or in one it ignores, SHALL be refused and its connection closed.
    #[tokio::test]
    async fn messages_that_are_not_utf8_are_refused() {
        let ignored_field: &[u8] =
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_chainId\",\"params\":[],\"x\":\"\xff\"}";
        let method: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_\xffchainId\"}";
        for message in [ignored_field, method] {
            let mut client = LineClient::connect().await;
            client.writer.write_all(message).await.unwrap();
            let response = client.next().await.expect("an answer before closing");
            assert_eq!(response["error"]["code"], -32600, "{response}");
            assert!(response["id"].is_null());
            assert!(client.next().await.is_none(), "connection closed");
        }
    }

    /// Malformed JSON after a well-formed request SHALL get a parse error, and close the
    /// connection, once the request before it was read.
    #[tokio::test]
    async fn malformed_json_after_a_request_closes_the_connection() {
        let mut client = LineClient::connect().await;
        client
            .writer
            .write_all(format!(r#"{}{{"jsonrpc":]"#, chain_id_request(1)).as_bytes())
            .await
            .unwrap();
        let mut codes = Vec::new();
        while let Some(response) = client.next().await {
            if response["id"].is_null() {
                codes.push(response["error"]["code"].as_i64().unwrap());
            }
        }
        assert_eq!(codes, [-32700]);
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
