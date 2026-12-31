//! Serving the RPC routers over TCP.
//!
//! Every accepted socket gets `TCP_NODELAY`, so a small JSON-RPC response leaves as soon
//! as it is written instead of waiting on Nagle's algorithm for the client's delayed ACK.
//! Each connection speaks HTTP/1.1 or cleartext HTTP/2 (prior knowledge), told apart by
//! its first bytes, and WebSocket upgrades keep working over HTTP/1.1. A connection must
//! send each request's headers in time, which also closes an HTTP/1.1 keep-alive
//! connection left idle that long; an HTTP/2 connection is pinged and closed when the
//! peer stops answering.
//!
//! The Engine API listener is served the same way, on a runtime of its own (see
//! `serve_authrpc_isolated` in `rpc.rs`), so a burst on the public endpoints cannot delay
//! accepting, reading or answering `engine_newPayload` and `engine_forkchoiceUpdated`.

use std::{future::Future, io, time::Duration};

use axum::{Router, body::Body, extract::Request};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::ServiceExt;
use tracing::{debug, error, trace};

/// Time a client has to send a request's headers. hyper starts it when the connection
/// waits for the next request, so it also closes an HTTP/1.1 keep-alive connection left
/// idle this long. Longer than the idle timeout load balancers and HTTP client pools
/// commonly use, so they close a connection before the node does.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Interval between the pings that check an idle HTTP/2 peer is still there.
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Time an HTTP/2 peer has to answer a ping before its connection is closed.
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Connection settings of an RPC listener.
#[derive(Debug, Clone, Copy)]
pub struct HttpServerConfig {
    /// See [`DEFAULT_HEADER_READ_TIMEOUT`].
    pub header_read_timeout: Duration,
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
        }
    }
}

/// Serves `router` on `listener` until `shutdown` completes, then stops accepting,
/// lets every open connection finish the request it is serving, and returns once they
/// have all closed.
pub async fn serve<F>(
    listener: TcpListener,
    router: Router,
    config: HttpServerConfig,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send,
{
    let connections = TaskTracker::new();
    let closing = CancellationToken::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            stream = accept(&listener) => stream,
            () = &mut shutdown => break,
        };
        let router = router.clone();
        let closing = closing.clone();
        connections.spawn(serve_connection(stream, router, config, closing));
    }
    drop(listener);
    closing.cancel();
    connections.close();
    connections.wait().await;
    Ok(())
}

/// Maximum grace window waited for already-aborted connection tasks to yield after
/// `JoinSet::abort_all()` is issued when `drain_timeout` expires.
const ABORT_REAP_GRACE: Duration = Duration::from_millis(250);

/// Like [`serve`], but tracks every accepted connection in a [`tokio::task::JoinSet`] so that
/// after `shutdown` completes, any connection still open past `drain_timeout` is explicitly
/// aborted and reaped within a bounded grace window (guaranteeing bounded shutdown completion
/// even if a connection is inside a synchronous blocking call).
pub async fn serve_with_drain_timeout<F>(
    listener: TcpListener,
    router: Router,
    config: HttpServerConfig,
    shutdown: F,
    drain_timeout: Duration,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send,
{
    let mut connections = tokio::task::JoinSet::new();
    let closing = CancellationToken::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        while connections.try_join_next().is_some() {}
        let stream = tokio::select! {
            stream = accept(&listener) => stream,
            () = &mut shutdown => break,
        };
        let router = router.clone();
        let closing = closing.clone();
        connections.spawn(serve_connection(stream, router, config, closing));
    }
    drop(listener);
    closing.cancel();
    let deadline = tokio::time::Instant::now() + drain_timeout;
    let grace = ABORT_REAP_GRACE.min(drain_timeout / 4);
    let graceful_deadline = deadline.checked_sub(grace).unwrap_or(deadline);
    let drained = tokio::time::timeout_at(graceful_deadline, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        connections.abort_all();
        let _ = tokio::time::timeout_at(deadline, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
    }
    Ok(())
}

/// Accepts the next connection with `TCP_NODELAY` set. Errors accepting one are logged
/// and the next one is waited for: a peer that reset before being accepted is no reason
/// to stop serving, and running out of file descriptors is waited out.
pub(crate) async fn accept(listener: &TcpListener) -> TcpStream {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                if let Err(err) = stream.set_nodelay(true) {
                    debug!("Failed to set TCP_NODELAY on an RPC connection: {err}");
                }
                return stream;
            }
            Err(err) if is_connection_error(&err) => {}
            Err(err) => {
                error!("Failed to accept an RPC connection: {err}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

fn is_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

async fn serve_connection(
    stream: TcpStream,
    router: Router,
    config: HttpServerConfig,
    closing: CancellationToken,
) {
    let service = TowerToHyperService::new(
        router.map_request(|request: Request<Incoming>| request.map(Body::new)),
    );
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(config.header_read_timeout)
        .keep_alive(true);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
        // Lets a WebSocket be opened over HTTP/2 too (RFC 8441).
        .enable_connect_protocol();
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    let mut connection = std::pin::pin!(connection);
    let result = tokio::select! {
        result = connection.as_mut() => result,
        () = closing.cancelled() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(err) = result {
        trace!("RPC connection closed with an error: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use std::io::{Read, Write};

    fn router() -> Router {
        Router::new().route("/", post(|| async { "ok" }))
    }

    async fn spawn_server(
        config: HttpServerConfig,
    ) -> (
        std::net::SocketAddr,
        CancellationToken,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve(
            listener,
            router(),
            config,
            stop.clone().cancelled_owned(),
        ));
        (addr, stop, server)
    }

    const REQUEST: &[u8] = b"POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 0\r\n\r\n";

    #[tokio::test]
    async fn accepted_connections_have_nodelay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        assert!(accept(&listener).await.nodelay().unwrap());
    }

    /// A keep-alive connection left idle past the header read timeout is closed.
    #[tokio::test]
    async fn idle_keep_alive_connections_are_closed() {
        let config = HttpServerConfig {
            header_read_timeout: Duration::from_millis(300),
        };
        let (addr, stop, server) = spawn_server(config).await;
        let closed = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.write_all(REQUEST).unwrap();
            let mut buf = [0u8; 1024];
            let read = stream.read(&mut buf).unwrap();
            assert!(buf[..read].starts_with(b"HTTP/1.1 200"));
            // Idle: the next read only returns once the server closes the connection.
            std::thread::sleep(Duration::from_millis(800));
            matches!(stream.read(&mut buf), Ok(0))
        })
        .await
        .unwrap();
        assert!(closed, "the idle connection must be closed");
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    /// A client that never finishes its request's headers is cut off.
    #[tokio::test]
    async fn slow_headers_are_cut_off() {
        let config = HttpServerConfig {
            header_read_timeout: Duration::from_millis(300),
        };
        let (addr, stop, server) = spawn_server(config).await;
        let closed = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.write_all(b"POST / HTTP/1.1\r\nhost: loc").unwrap();
            let mut buf = [0u8; 1024];
            // The server may answer 408 before closing; either way it closes.
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap();
        assert!(
            closed,
            "a request whose headers never complete must be cut off"
        );
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    /// Shutting down lets the request being served finish.
    #[tokio::test]
    async fn shutdown_waits_for_requests_in_flight() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        // Stopped before the request has arrived, the server would close an idle connection.
        let arrived = std::sync::Arc::new(tokio::sync::Notify::new());
        let in_handler = arrived.clone();
        let slow = Router::new().route(
            "/",
            post(move || async move {
                in_handler.notify_one();
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }),
        );
        let server = tokio::spawn(serve(
            listener,
            slow,
            HttpServerConfig::default(),
            stop.clone().cancelled_owned(),
        ));
        let request = tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("http://{addr}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(60), arrived.notified())
            .await
            .expect("the request arrives");
        stop.cancel();
        assert_eq!(request.await.unwrap(), "done");
        server.await.unwrap().unwrap();
    }
}
