//! The duplex JSON-RPC connection behind WebSocket and IPC clients.
//!
//! One loop owns the connection's writes. It reads requests, serves `eth_subscribe` and
//! `eth_unsubscribe` in place (so a subscription's ID reaches the client before any of
//! its notifications), and hands every other request to a dispatcher whose responses it
//! writes as they complete, in any order: a slow call never holds up the others, nor the
//! notifications. At most [`MAX_IN_FLIGHT_PER_CONNECTION`] requests are pending at once;
//! past that the connection is not read until one completes.
//!
//! Notifications arrive on two channels. `newHeads` has one of its own, drained before
//! anything else is written, so a burst of pending-transaction or log notifications can
//! neither delay a new head nor fill the channel a new head needs. Notifications already
//! queued are written in one go and flushed once, up to [`MAX_NOTIFICATIONS_PER_FLUSH`]
//! at a time, with any new head queued meanwhile written before the next of the others.

use std::future::Future;

use futures::{StreamExt, stream::FuturesUnordered};
use serde::de::IgnoredAny;
use tokio::sync::mpsc;

use crate::{
    response::{ResponseBytes, RpcOutput},
    rpc::{
        MAX_BATCH_SIZE, RpcApiContext, RpcRequestWrapper, batch_proof_keys_error,
        handle_ws_wrapper, ws_error_response,
    },
    subscription_manager::{
        NotificationSinks, OTHER_SUBSCRIBER_CHANNEL_CAPACITY, SUBSCRIBER_CHANNEL_CAPACITY,
        SubscriptionManagerProtocol,
    },
    utils::{RpcErrorMetadata, RpcRequest},
};

/// Most requests one connection may have pending at once.
pub const MAX_IN_FLIGHT_PER_CONNECTION: usize = 32;

/// Most notification entries written between two flushes while other notifications are
/// queued behind them, so a long queue does not keep the connection's responses waiting.
const MAX_NOTIFICATIONS_PER_FLUSH: usize = 64;

/// How a connection receives and sends JSON-RPC messages.
pub(crate) trait MessageTransport {
    /// The next message, read as a request or a batch (see [`parse_message`]), or the
    /// error response to send for it; `None` once the connection is closed or unusable.
    /// Must be cancel-safe: a message must not be lost if the future is dropped.
    fn recv(&mut self) -> impl Future<Output = Option<Result<RpcRequestWrapper, String>>> + Send;

    /// Writes one message. `false` if the connection can no longer be written to.
    fn send(&mut self, message: String) -> impl Future<Output = bool> + Send;

    /// Writes one response, by default as a message of text built at its exact length.
    fn send_response(&mut self, response: ResponseBytes) -> impl Future<Output = bool> + Send
    where
        Self: Send,
    {
        async move {
            match response.into_string() {
                Some(message) => self.send(message).await,
                // A response that is not text is not sent, and the connection goes on.
                None => true,
            }
        }
    }

    /// Writes a notification entry, which holds one notification per line. What it writes
    /// may wait in a buffer until the next [`Self::flush`].
    fn feed_notifications(&mut self, entry: String) -> impl Future<Output = bool> + Send
    where
        Self: Send,
    {
        async move {
            if !entry.contains('\n') {
                return self.send(entry).await;
            }
            for notification in entry.split('\n') {
                if !self.send(notification.to_string()).await {
                    return false;
                }
            }
            true
        }
    }

    /// Writes out what [`Self::feed_notifications`] left in a buffer. `false` if the
    /// connection can no longer be written to.
    fn flush(&mut self) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
}

/// The channels a connection's subscriptions deliver their notifications to.
#[derive(Clone)]
pub(crate) struct ConnectionSinks {
    heads: mpsc::Sender<String>,
    others: mpsc::Sender<String>,
}

impl NotificationSinks for ConnectionSinks {
    fn new_heads(&self) -> &mpsc::Sender<String> {
        &self.heads
    }

    fn others(&self) -> &mpsc::Sender<String> {
        &self.others
    }
}

/// Serves a connection until the client closes it. `route` serves single requests of the
/// messages served in place (batches with a subscription method); `dispatch` serves every
/// other message and resolves to its response.
pub(crate) async fn run_connection<T, R, RF, O, E, D, DF>(
    transport: &mut T,
    context: &RpcApiContext,
    route: &R,
    mut dispatch: D,
) where
    T: MessageTransport + Send,
    R: Fn(RpcRequest) -> RF,
    RF: Future<Output = Result<O, E>>,
    O: Into<RpcOutput>,
    E: Into<RpcErrorMetadata>,
    D: FnMut(RpcRequestWrapper) -> DF,
    DF: Future<Output = ResponseBytes>,
{
    let (heads, mut heads_rx) = mpsc::channel::<String>(SUBSCRIBER_CHANNEL_CAPACITY);
    let (others, mut others_rx) = mpsc::channel::<String>(OTHER_SUBSCRIBER_CHANNEL_CAPACITY);
    let sinks = ConnectionSinks { heads, others };
    // The IDs of this connection's subscriptions, of every type: the manager
    // tells the types apart by ID.
    let mut subscription_ids: Vec<String> = Vec::new();
    let mut in_flight = FuturesUnordered::new();

    loop {
        // New heads first, whatever else is waiting.
        if !write_notifications(transport, &mut heads_rx, None, None, None).await {
            break;
        }
        tokio::select! {
            Some(head) = heads_rx.recv() => {
                if !write_notifications(transport, &mut heads_rx, Some(head), None, None).await {
                    break;
                }
            }
            Some(response) = in_flight.next(), if !in_flight.is_empty() => {
                if !transport.send_response(response).await {
                    break;
                }
            }
            message = transport.recv(), if in_flight.len() < MAX_IN_FLIGHT_PER_CONNECTION => {
                let Some(message) = message else { break };
                match message {
                    Err(error_response) => {
                        if !transport.send(error_response).await {
                            break;
                        }
                    }
                    Ok(wrapper) if has_subscription_method(&wrapper) => {
                        let response = handle_ws_wrapper(
                            wrapper,
                            context,
                            &sinks,
                            &mut subscription_ids,
                            route,
                        )
                        .await;
                        if let Some(response) = response
                            && !transport.send(response).await
                        {
                            break;
                        }
                    }
                    Ok(wrapper) => in_flight.push(dispatch(wrapper)),
                }
            }
            Some(other) = others_rx.recv() => {
                let written = write_notifications(
                    transport,
                    &mut heads_rx,
                    None,
                    Some(other),
                    Some(&mut others_rx),
                )
                .await;
                if !written {
                    break;
                }
            }
        }
    }

    if let Some(ws) = &context.ws {
        for id in subscription_ids {
            let _ = ws.subscription_manager.unsubscribe(id).await;
        }
    }
}

/// Writes notification entries, then flushes once: `head` and the new heads queued behind
/// it, then `other` and, when `others` is given, the entries queued behind it, up to
/// [`MAX_NOTIFICATIONS_PER_FLUSH`] in all. New heads are looked for again before each
/// entry, so a head queued meanwhile is the next one written. `false` if the connection
/// can no longer be written to.
async fn write_notifications<T: MessageTransport + Send>(
    transport: &mut T,
    heads: &mut mpsc::Receiver<String>,
    mut head: Option<String>,
    mut other: Option<String>,
    mut others: Option<&mut mpsc::Receiver<String>>,
) -> bool {
    let mut written = 0;
    loop {
        let entry = if let Some(entry) = head.take().or_else(|| heads.try_recv().ok()) {
            entry
        } else if let Some(entry) = other.take() {
            entry
        } else if written < MAX_NOTIFICATIONS_PER_FLUSH
            && let Some(entry) = others.as_mut().and_then(|others| others.try_recv().ok())
        {
            entry
        } else {
            break;
        };
        if !transport.feed_notifications(entry).await {
            return false;
        }
        written += 1;
    }
    written == 0 || transport.flush().await
}

/// Parses a message into a request or a batch, or returns the error response to send:
/// `-32700` for malformed JSON, `-32600` for JSON that is not a request, and the errors
/// of [`check_message`].
pub(crate) fn parse_message(message: &str) -> Result<RpcRequestWrapper, String> {
    let wrapper: RpcRequestWrapper = match serde_json::from_str(message) {
        Ok(wrapper) => wrapper,
        // Tell -32700 Parse error (malformed JSON) from -32600 Invalid Request (valid JSON,
        // but not a JSON-RPC request) by checking the syntax, without allocating. The
        // parse error alone cannot: it stops at the first problem, and a value of the wrong
        // type can come before a syntax error.
        Err(_) if serde_json::from_str::<IgnoredAny>(message).is_err() => {
            return Err(parse_error_response());
        }
        Err(_) => return Err(invalid_request_response()),
    };
    check_message(wrapper)
}

/// The response to a message that is not JSON.
pub(crate) fn parse_error_response() -> String {
    ws_error_response(None, -32700, "Parse error")
}

/// The response to a message that is JSON but not a request or a batch of them.
pub(crate) fn invalid_request_response() -> String {
    ws_error_response(None, -32600, "Invalid Request")
}

/// `wrapper` if it can be served, or the error response to send instead: `-32600` for an
/// empty or oversize batch, and the limit error for a batch over the `eth_getProof` key
/// cap.
pub(crate) fn check_message(wrapper: RpcRequestWrapper) -> Result<RpcRequestWrapper, String> {
    if let RpcRequestWrapper::Multiple(requests) = &wrapper {
        // Per JSON-RPC 2.0 spec, an empty batch is an invalid request. An oversize
        // one was only parsed up to `MAX_BATCH_SIZE + 1` requests, so it must be
        // rejected rather than served partially.
        if requests.is_empty() || requests.len() > MAX_BATCH_SIZE {
            return Err(invalid_request_response());
        }
        if let Some(err) = batch_proof_keys_error(requests) {
            let error = RpcErrorMetadata::from(err);
            return Err(ws_error_response(None, error.code, &error.message));
        }
    }
    Ok(wrapper)
}

fn is_subscription_method(method: &str) -> bool {
    matches!(method, "eth_subscribe" | "eth_unsubscribe")
}

fn has_subscription_method(wrapper: &RpcRequestWrapper) -> bool {
    match wrapper {
        RpcRequestWrapper::Single(request) => is_subscription_method(&request.method),
        RpcRequestWrapper::Multiple(requests) => requests
            .iter()
            .any(|request| is_subscription_method(&request.method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rpc::{WebSocketConfig, serve_routed},
        subscription_manager::SubscriptionManager,
        test_utils::{default_context_with_storage, setup_store},
        utils::RpcErr,
    };
    use ethrex_common::{
        Address, H256,
        types::{BlockHeader, MempoolTransaction, Transaction},
    };
    use serde_json::Value;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::{Notify, Semaphore};

    /// A connection whose writes wait for permits, so a test can hold the "socket" full.
    struct ScriptedTransport {
        incoming: mpsc::UnboundedReceiver<String>,
        outgoing: mpsc::UnboundedSender<String>,
        writable: Arc<Semaphore>,
    }

    impl MessageTransport for ScriptedTransport {
        async fn recv(&mut self) -> Option<Result<RpcRequestWrapper, String>> {
            let message = self.incoming.recv().await?;
            Some(parse_message(&message))
        }

        async fn send(&mut self, message: String) -> bool {
            match self.writable.acquire().await {
                Ok(permit) => permit.forget(),
                Err(_) => return false,
            }
            self.outgoing.send(message).is_ok()
        }
    }

    struct Client {
        requests: mpsc::UnboundedSender<String>,
        messages: mpsc::UnboundedReceiver<String>,
        writable: Arc<Semaphore>,
    }

    impl Client {
        fn send(&self, message: &str) {
            self.requests.send(message.to_string()).unwrap();
        }

        async fn next(&mut self) -> Value {
            let message = tokio::time::timeout(Duration::from_secs(10), self.messages.recv())
                .await
                .expect("timed out waiting for a message")
                .unwrap();
            serde_json::from_str(&message).unwrap()
        }
    }

    /// Serves a scripted connection with `route` for everything but subscriptions.
    async fn connect<F, Fut>(
        writable: usize,
        route: F,
    ) -> (
        Client,
        spawned_concurrency::tasks::ActorRef<SubscriptionManager>,
    )
    where
        F: Fn(RpcRequest) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, RpcErr>> + Send + 'static,
    {
        // The connection task outlives the test body, so the context is detached.
        let mut context = default_context_with_storage(setup_store().await)
            .await
            .into_detached();
        let manager = SubscriptionManager::spawn(context.storage.clone());
        context.ws = Some(WebSocketConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            subscription_manager: manager.clone(),
        });
        let (requests, incoming) = mpsc::unbounded_channel();
        let (outgoing, messages) = mpsc::unbounded_channel();
        let writable = Arc::new(Semaphore::new(writable));
        let mut transport = ScriptedTransport {
            incoming,
            outgoing,
            writable: writable.clone(),
        };
        tokio::spawn(async move {
            run_connection(&mut transport, &context, &route, |wrapper| {
                let route = route.clone();
                async move { serve_routed(wrapper, &route).await }
            })
            .await;
        });
        (
            Client {
                requests,
                messages,
                writable,
            },
            manager,
        )
    }

    fn subscribe(kind: &str, id: u64) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"eth_subscribe","params":["{kind}"]}}"#)
    }

    /// A burst of pending transactions announced while the connection's writes are stalled
    /// SHALL reach the client whole once writes resume: every hash to the hashes
    /// subscription and every transaction to the full one, each in the order announced,
    /// although the two subscriptions between them queue several times what the `newHeads`
    /// channel holds.
    #[tokio::test]
    async fn a_pending_transaction_burst_reaches_the_client_whole() {
        const BURST: u64 = 2_000;
        assert!(2 * BURST as usize <= OTHER_SUBSCRIBER_CHANNEL_CAPACITY);
        assert!(2 * BURST as usize > 2 * SUBSCRIBER_CHANNEL_CAPACITY);
        let route = |request: RpcRequest| async move { Ok(Value::String(request.method)) };
        // Room for the two subscription responses only.
        let (mut client, manager) = connect(2, route).await;
        client.send(&subscribe("newPendingTransactions", 1));
        let hashes = client.next().await["result"].clone();
        client.send(
            r#"{"jsonrpc":"2.0","id":2,"method":"eth_subscribe","params":["newPendingTransactions",true]}"#,
        );
        let full = client.next().await["result"].clone();

        let transaction = MempoolTransaction::new(
            Transaction::LegacyTransaction(Default::default()),
            Address::zero(),
        )
        .unwrap();
        for nonce in 0..BURST {
            manager
                .new_pending_transaction(H256::from_low_u64_be(nonce), transaction.clone())
                .unwrap();
        }
        // A request round trip: the manager has handled everything sent before it.
        manager.pending_transaction_subscribers().await.unwrap();

        client.writable.add_permits(usize::MAX >> 4);
        let (mut next_hash, mut next_full) = (0u64, 0u64);
        for _ in 0..2 * BURST {
            let notification = client.next().await;
            let params = &notification["params"];
            if params["subscription"] == hashes {
                let expected = format!("{:#x}", H256::from_low_u64_be(next_hash));
                assert_eq!(params["result"], expected.as_str(), "{notification}");
                next_hash += 1;
            } else {
                assert_eq!(params["subscription"], full, "{notification}");
                let expected = format!("{:#x}", H256::from_low_u64_be(next_full));
                assert_eq!(
                    params["result"]["hash"],
                    expected.as_str(),
                    "{notification}"
                );
                next_full += 1;
            }
        }
        assert_eq!((next_hash, next_full), (BURST, BURST));
    }

    /// A request still running holds up neither the connection's other responses nor its
    /// `newHeads` notifications.
    #[tokio::test]
    async fn slow_request_does_not_hold_up_new_heads() {
        let release = Arc::new(Notify::new());
        let gate = release.clone();
        let route = move |request: RpcRequest| {
            let gate = gate.clone();
            async move {
                if request.method == "test_slow" {
                    gate.notified().await;
                }
                Ok(Value::String(request.method))
            }
        };
        let (mut client, manager) = connect(usize::MAX >> 4, route).await;
        client.send(&subscribe("newHeads", 1));
        let subscription = client.next().await["result"].clone();
        client.send(r#"{"jsonrpc":"2.0","id":2,"method":"test_slow","params":[]}"#);
        client.send(r#"{"jsonrpc":"2.0","id":3,"method":"test_fast","params":[]}"#);
        assert_eq!(client.next().await["id"], 3);

        let head = BlockHeader {
            number: 7,
            ..Default::default()
        };
        manager.new_head(head.clone()).unwrap();
        let notification = client.next().await;
        assert_eq!(notification["params"]["subscription"], subscription);
        assert_eq!(notification["params"]["result"]["number"], "0x7");

        release.notify_one();
        assert_eq!(client.next().await["id"], 2);
    }

    /// With the connection's writes stalled behind a flood of pending-transaction
    /// notifications, a new head is neither dropped nor queued behind them: it is the
    /// next thing written.
    #[tokio::test]
    async fn new_heads_go_out_ahead_of_a_pending_transaction_flood() {
        let route = |request: RpcRequest| async move { Ok(Value::String(request.method)) };
        // Room for the two subscription responses only.
        let (mut client, manager) = connect(2, route).await;
        client.send(&subscribe("newHeads", 1));
        let heads = client.next().await["result"].clone();
        client.send(&subscribe("newPendingTransactions", 2));
        client.next().await;

        let transaction = MempoolTransaction::new(
            Transaction::LegacyTransaction(Default::default()),
            Address::zero(),
        )
        .unwrap();
        for nonce in 0..(SUBSCRIBER_CHANNEL_CAPACITY as u64 + 100) {
            manager
                .new_pending_transaction(H256::from_low_u64_be(nonce), transaction.clone())
                .unwrap();
        }
        manager.new_head(BlockHeader::default()).unwrap();
        // A request round trip: the manager has handled everything sent before it.
        manager.pending_transaction_subscribers().await.unwrap();

        // The write in progress when the head arrived goes out first, then the head.
        client.writable.add_permits(2);
        client.next().await;
        let notification = client.next().await;
        assert_eq!(
            notification["params"]["subscription"], heads,
            "{notification}"
        );
    }
}
