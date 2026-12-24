//! Actor-based subscription manager for WebSocket `eth_subscribe` connections.
//!
//! The `SubscriptionManager` is a GenServer actor that owns all subscription
//! state. It receives `NewHead` messages from block producers / fork choice
//! handlers, and `NewPendingTransaction` messages from the mempool feed (see
//! [`spawn_pending_transactions_feed`]), and fans out notifications to the
//! connected WebSocket clients subscribed to each through per-connection `mpsc`
//! channels. `syncing` subscribers get the current sync status once after
//! subscribing, then each switch between syncing and synced (see
//! [`spawn_syncing_feed`]). All types share [`MAX_TOTAL_SUBSCRIPTIONS`].
//!
//! Using an actor removes the need for a `broadcast` channel and eliminates
//! the "lagged subscriber" problem: when a connection drops, its sender is
//! removed during the next fan-out of its subscription type (for `syncing`,
//! before the feed's next recompute) rather than silently accumulating unread
//! messages.
//!
//! Each notification's result is serialized once and spliced into every
//! subscriber's envelope. `logs` subscriptions are served by a task of their
//! own: finding a head's logs reads its receipts and body from the store, and
//! that must not hold up `newHeads` or `newPendingTransactions`.

pub use crate::eth::client::{SyncProgress, SyncStatus};
pub use crate::eth::logs::TopicFilter;
use crate::{
    eth::{
        client::{SYNCED_HEAD_TOLERANCE, SYNCING_HEAD_TOLERANCE, sync_status},
        filter::pending_transaction_json,
        logs::{collect_receipt_logs, matches_topics},
    },
    rpc::RpcApiContext,
    types::{block::RpcHeader, receipt::RpcLog},
    utils::RpcErr,
};
use ethrex_common::{
    H160, H256,
    types::{BlockHeader, BlockNumber, MempoolTransaction},
};
use ethrex_storage::{Store, error::StoreError};
use rand::RngCore;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{ActorRef, ActorStart as _, Context, Response},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::{
    broadcast,
    mpsc::{self, Sender},
    oneshot,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Maximum number of buffered notifications per subscriber.
/// If a subscriber's channel is full (slow WebSocket client), the notification
/// is dropped rather than blocking the actor. Matches Geth's approach of
/// dropping slow clients (Geth uses 20,000; we use a smaller buffer since
/// each notification is already serialized JSON).
pub const SUBSCRIBER_CHANNEL_CAPACITY: usize = 512;

/// Notifications a WebSocket or IPC connection buffers for its subscriptions other than
/// `newHeads` before dropping more. Larger than [`SUBSCRIBER_CHANNEL_CAPACITY`]: the
/// connection's `newPendingTransactions` subscriptions, hashes and full transactions
/// alike, and its `logs` and `syncing` ones all share the channel, and a burst of
/// transactions gossiped at once queues one entry per transaction for each of them.
pub const OTHER_SUBSCRIBER_CHANNEL_CAPACITY: usize = 4096;

/// Maximum number of active subscriptions allowed per WebSocket connection.
pub const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 128;

/// Maximum number of active subscriptions across all connections.
///
/// Bounds the worst-case memory of the actor: each subscriber owns a
/// [`SUBSCRIBER_CHANNEL_CAPACITY`]-slot `mpsc` channel, so the per-connection
/// cap alone (`128`) does not bound total state when many connections are
/// open. `subscribe` returns `None` once this is reached and the calling
/// `eth_subscribe` request fails with an internal error.
pub const MAX_TOTAL_SUBSCRIPTIONS: usize = 10_000;

/// Longest reorg or head jump whose logs are notified; past it, only the new head's are.
pub const MAX_LOGS_ROUTE_BLOCKS: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct LogSubscriptionFilter {
    pub addresses: HashSet<H160>,
    pub topics: Vec<TopicFilter>,
    /// Lowest and highest block whose logs are delivered; `None` for no bound.
    pub from_block: Option<BlockNumber>,
    pub to_block: Option<BlockNumber>,
}

impl LogSubscriptionFilter {
    fn covers(&self, block: BlockNumber) -> bool {
        self.from_block.is_none_or(|from| block >= from)
            && self.to_block.is_none_or(|to| block <= to)
    }

    fn matches(&self, block: BlockNumber, address: &H160, topics: &[H256]) -> bool {
        self.covers(block)
            && (self.addresses.is_empty() || self.addresses.contains(address))
            && matches_topics(topics, &self.topics)
    }
}

/// Where a connection's subscriptions deliver their notifications: `newHeads` to
/// a channel of its own, so other notifications can neither delay nor crowd them
/// out, and every other type to a second one. A single `Sender` serves as both.
pub trait NotificationSinks {
    /// The channel for `newHeads` notifications.
    fn new_heads(&self) -> &Sender<String>;
    /// The channel for every other notification.
    fn others(&self) -> &Sender<String>;
}

impl NotificationSinks for Sender<String> {
    fn new_heads(&self) -> &Sender<String> {
        self
    }

    fn others(&self) -> &Sender<String> {
        self
    }
}

/// Actor that manages all active WebSocket subscriptions.
///
/// Each subscription is identified by a hex-encoded string ID and backed by a
/// bounded `Sender<String>` that delivers serialised notification JSON to the
/// corresponding WebSocket write-loop.
pub struct SubscriptionManager {
    /// `newHeads` subscribers.
    subscribers: HashMap<String, Sender<String>>,
    /// `syncing` subscribers, each with whether it was last told the node is
    /// synced (`None` until its initial status is delivered).
    syncing_subscribers: HashMap<String, (Sender<String>, Option<bool>)>,
    /// `newPendingTransactions` subscribers that get transaction hashes.
    pending_tx_subscribers: HashMap<String, Sender<String>>,
    /// `newPendingTransactions` subscribers that get full transactions.
    full_pending_tx_subscribers: HashMap<String, Sender<String>>,
    /// How many `newPendingTransactions` subscribers there are, read by the mempool
    /// feed so it forwards nothing while there are none.
    pending_tx_subscriber_count: Arc<AtomicUsize>,
    /// `logs` subscribers, by ID, each with the flag its unsubscribe raises. The task
    /// behind `logs` holds their filters.
    log_subscribers: HashMap<String, (Sender<String>, Arc<AtomicBool>)>,
    /// Subscriptions that each have a task of their own, with the token that stops it.
    task_subscribers: HashMap<String, (Sender<String>, CancellationToken)>,
    /// Commands for the task that serves `logs` subscriptions.
    logs: mpsc::UnboundedSender<LogsCommand>,
}

/// Messages understood by the [`SubscriptionManager`].
#[protocol]
pub trait SubscriptionManagerProtocol: Send + Sync {
    /// Broadcast a new block header to `newHeads` subscribers and its logs to `logs` subscribers.
    ///
    /// The actor handles serialization and hash injection. Callers just
    /// pass the raw `BlockHeader`. Dead subscribers are removed automatically
    /// when their channel is closed.
    fn new_head(&self, header: BlockHeader) -> Result<(), ActorError>;

    /// Broadcast a transaction added to the mempool to all
    /// `newPendingTransactions` subscribers.
    fn new_pending_transaction(
        &self,
        hash: H256,
        transaction: MempoolTransaction,
    ) -> Result<(), ActorError>;

    /// Send `status` to the `syncing` subscribers last told otherwise, and to the
    /// ones still owed their initial status. A subscriber whose channel is full
    /// is retried with the next status.
    fn new_sync_status(&self, status: SyncStatus) -> Result<(), ActorError>;

    /// Whether any `syncing` subscriber is registered. First drops the ones
    /// whose connection closed, since the fan-out skips a subscriber already
    /// told the current status and so would not notice.
    fn has_syncing_subscribers(&self) -> Response<bool>;

    /// Register a new subscriber.
    ///
    /// Returns `Some(id)` with the subscription ID that the client should use
    /// in subsequent `eth_unsubscribe` calls, or `None` if the global cap
    /// [`MAX_TOTAL_SUBSCRIPTIONS`] has been reached.
    fn subscribe(&self, sender: Sender<String>) -> Response<Option<String>>;

    /// Register a new `syncing` subscriber. Returns its ID like [`Self::subscribe`],
    /// under the same global cap. Its initial status is sent with the next
    /// [`Self::new_sync_status`].
    fn subscribe_syncing(&self, sender: Sender<String>) -> Response<Option<String>>;

    /// Register a new `newPendingTransactions` subscriber, sent full transactions
    /// instead of hashes with `full_txs`. Returns its ID like [`Self::subscribe`],
    /// under the same global cap.
    fn subscribe_pending_transactions(
        &self,
        sender: Sender<String>,
        full_txs: bool,
    ) -> Response<Option<String>>;

    /// Register a new `logs` subscriber that gets the logs matching `filter`.
    /// Returns its ID like [`Self::subscribe`], under the same global cap.
    fn subscribe_logs(
        &self,
        sender: Sender<String>,
        filter: LogSubscriptionFilter,
    ) -> Response<Option<String>>;

    /// Register a subscriber that the caller serves with a task of its own. Returns its ID
    /// like [`Self::subscribe`], under the same global cap, and a token that is cancelled
    /// when it unsubscribes.
    fn subscribe_task(
        &self,
        sender: Sender<String>,
    ) -> Response<Option<(String, CancellationToken)>>;

    /// Remove a subscriber by ID.
    ///
    /// Returns `true` if the subscription existed and was removed, `false`
    /// otherwise.
    fn unsubscribe(&self, id: String) -> Response<bool>;

    /// A receiver that resolves once the task serving `logs` subscriptions has handled
    /// every head and subscription change sent to it before this call. The actor hands it
    /// back without waiting for that task, so `newHeads` is never held up.
    fn sync_logs(&self) -> Response<oneshot::Receiver<()>>;

    /// The live count of `newPendingTransactions` subscribers.
    fn pending_transaction_subscribers(&self) -> Response<Arc<AtomicUsize>>;
}

// The pending-transaction subscriber count is shared on purpose: the mempool feed reads
// it on every transaction to skip the actor entirely while nobody is subscribed.
#[actor(protocol = SubscriptionManagerProtocol, allow_shared_state)]
impl SubscriptionManager {
    /// Spawn the actor and return a handle.
    pub fn spawn(store: Store) -> ActorRef<SubscriptionManager> {
        let (logs, commands) = mpsc::unbounded_channel();
        tokio::spawn(serve_log_subscriptions(store, commands));
        SubscriptionManager {
            subscribers: HashMap::new(),
            syncing_subscribers: HashMap::new(),
            pending_tx_subscribers: HashMap::new(),
            full_pending_tx_subscribers: HashMap::new(),
            pending_tx_subscriber_count: Arc::default(),
            log_subscribers: HashMap::new(),
            task_subscribers: HashMap::new(),
            logs,
        }
        .spawn()
    }

    #[send_handler]
    async fn handle_new_head(
        &mut self,
        msg: subscription_manager_protocol::NewHead,
        _ctx: &Context<Self>,
    ) {
        let header = msg.header;
        if !self.subscribers.is_empty() {
            self.notify_new_head(&header);
        }
        self.log_subscribers
            .retain(|_, (sender, _)| !sender.is_closed());
        let _ = self.logs.send(LogsCommand::NewHead(Box::new(header)));
    }

    #[send_handler]
    async fn handle_new_pending_transaction(
        &mut self,
        msg: subscription_manager_protocol::NewPendingTransaction,
        _ctx: &Context<Self>,
    ) {
        for (subscribers, full_txs) in [
            (&mut self.pending_tx_subscribers, false),
            (&mut self.full_pending_tx_subscribers, true),
        ] {
            if subscribers.is_empty() {
                continue;
            }
            match pending_transaction_json(msg.hash, &msg.transaction, full_txs) {
                Ok(result) => fan_out(subscribers, &result, "newPendingTransactions"),
                Err(e) => warn!("Failed to serialize transaction for newPendingTransactions: {e}"),
            }
        }
        self.count_pending_tx_subscribers();
    }

    #[send_handler]
    async fn handle_new_sync_status(
        &mut self,
        msg: subscription_manager_protocol::NewSyncStatus,
        _ctx: &Context<Self>,
    ) {
        let synced = matches!(msg.status, SyncStatus::Synced);
        let result = match serde_json::to_string(&msg.status.to_subscription_value()) {
            Ok(result) => result,
            Err(e) => {
                warn!("Failed to serialize the sync status for syncing subscribers: {e}");
                return;
            }
        };
        let mut dead_ids: Vec<String> = Vec::new();
        for (sub_id, (sender, last_synced)) in self.syncing_subscribers.iter_mut() {
            if *last_synced == Some(synced) {
                continue;
            }
            match sender.try_send(subscription_notification(sub_id, &result)) {
                Ok(()) => *last_synced = Some(synced),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    dead_ids.push(sub_id.clone());
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    warn!(sub_id = %sub_id, "Subscriber channel full, deferring the sync status");
                }
            }
        }
        for id in dead_ids {
            debug!(sub_id = %id, "Removing closed syncing subscriber");
            self.syncing_subscribers.remove(&id);
        }
    }

    #[request_handler]
    async fn handle_has_syncing_subscribers(
        &mut self,
        _msg: subscription_manager_protocol::HasSyncingSubscribers,
        _ctx: &Context<Self>,
    ) -> bool {
        // A subscriber already told the current status is skipped by the fan-out, so
        // drop closed ones here, before each recompute.
        self.syncing_subscribers
            .retain(|_, (sender, _)| !sender.is_closed());
        !self.syncing_subscribers.is_empty()
    }

    #[request_handler]
    async fn handle_subscribe(
        &mut self,
        msg: subscription_manager_protocol::Subscribe,
        _ctx: &Context<Self>,
    ) -> Option<String> {
        if !self.below_cap() {
            return None;
        }
        let id = generate_subscription_id();
        self.subscribers.insert(id.clone(), msg.sender);
        Some(id)
    }

    #[request_handler]
    async fn handle_subscribe_syncing(
        &mut self,
        msg: subscription_manager_protocol::SubscribeSyncing,
        _ctx: &Context<Self>,
    ) -> Option<String> {
        if !self.below_cap() {
            return None;
        }
        let id = generate_subscription_id();
        self.syncing_subscribers
            .insert(id.clone(), (msg.sender, None));
        Some(id)
    }

    #[request_handler]
    async fn handle_subscribe_pending_transactions(
        &mut self,
        msg: subscription_manager_protocol::SubscribePendingTransactions,
        _ctx: &Context<Self>,
    ) -> Option<String> {
        if !self.below_cap() {
            return None;
        }
        let id = generate_subscription_id();
        let subscribers = if msg.full_txs {
            &mut self.full_pending_tx_subscribers
        } else {
            &mut self.pending_tx_subscribers
        };
        subscribers.insert(id.clone(), msg.sender);
        self.count_pending_tx_subscribers();
        Some(id)
    }

    #[request_handler]
    async fn handle_subscribe_logs(
        &mut self,
        msg: subscription_manager_protocol::SubscribeLogs,
        _ctx: &Context<Self>,
    ) -> Option<String> {
        if !self.below_cap() {
            return None;
        }
        let id = generate_subscription_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.log_subscribers
            .insert(id.clone(), (msg.sender.clone(), cancelled.clone()));
        let _ = self.logs.send(LogsCommand::Subscribe(
            id.clone(),
            LogSubscriber {
                sender: msg.sender,
                filter: msg.filter,
                cancelled,
            },
        ));
        Some(id)
    }

    #[request_handler]
    async fn handle_subscribe_task(
        &mut self,
        msg: subscription_manager_protocol::SubscribeTask,
        _ctx: &Context<Self>,
    ) -> Option<(String, CancellationToken)> {
        if !self.below_cap() {
            return None;
        }
        let id = generate_subscription_id();
        let stop = CancellationToken::new();
        self.task_subscribers
            .insert(id.clone(), (msg.sender, stop.clone()));
        Some((id, stop))
    }

    #[request_handler]
    async fn handle_unsubscribe(
        &mut self,
        msg: subscription_manager_protocol::Unsubscribe,
        _ctx: &Context<Self>,
    ) -> bool {
        let removed = self.subscribers.remove(&msg.id).is_some()
            || self.syncing_subscribers.remove(&msg.id).is_some()
            || self.pending_tx_subscribers.remove(&msg.id).is_some()
            || self.full_pending_tx_subscribers.remove(&msg.id).is_some();
        if removed {
            self.count_pending_tx_subscribers();
            return true;
        }
        if let Some((_, stop)) = self.task_subscribers.remove(&msg.id) {
            stop.cancel();
            return true;
        }
        if let Some((_, cancelled)) = self.log_subscribers.remove(&msg.id) {
            // The logs task may be working on a head right now, and reads the command
            // below only after it: the flag stops that head from reaching the subscriber.
            cancelled.store(true, Ordering::Release);
            let _ = self.logs.send(LogsCommand::Unsubscribe(msg.id));
            return true;
        }
        false
    }

    #[request_handler]
    async fn handle_sync_logs(
        &mut self,
        _msg: subscription_manager_protocol::SyncLogs,
        _ctx: &Context<Self>,
    ) -> oneshot::Receiver<()> {
        let (done, receiver) = oneshot::channel();
        let _ = self.logs.send(LogsCommand::Flush(done));
        receiver
    }

    #[request_handler]
    async fn handle_pending_transaction_subscribers(
        &mut self,
        _msg: subscription_manager_protocol::PendingTransactionSubscribers,
        _ctx: &Context<Self>,
    ) -> Arc<AtomicUsize> {
        self.pending_tx_subscriber_count.clone()
    }
}

impl SubscriptionManager {
    fn count_pending_tx_subscribers(&self) {
        self.pending_tx_subscriber_count.store(
            self.pending_tx_subscribers.len() + self.full_pending_tx_subscribers.len(),
            Ordering::Release,
        );
    }

    /// Whether one more subscription fits under [`MAX_TOTAL_SUBSCRIPTIONS`].
    fn below_cap(&mut self) -> bool {
        // The `logs` task drops closed subscribers on its side; drop them here too so
        // they do not count against the cap.
        self.log_subscribers
            .retain(|_, (sender, _)| !sender.is_closed());
        self.task_subscribers
            .retain(|_, (sender, _)| !sender.is_closed());
        if self.subscribers.len()
            + self.syncing_subscribers.len()
            + self.pending_tx_subscribers.len()
            + self.full_pending_tx_subscribers.len()
            + self.log_subscribers.len()
            + self.task_subscribers.len()
            >= MAX_TOTAL_SUBSCRIPTIONS
        {
            warn!(
                cap = MAX_TOTAL_SUBSCRIPTIONS,
                "Global subscription cap reached, refusing new subscriber"
            );
            return false;
        }
        true
    }

    fn notify_new_head(&mut self, header: &BlockHeader) {
        // The header with its hash, serialized once for every subscriber.
        let result = match serde_json::to_string(&RpcHeader {
            hash: header.hash(),
            header: header.clone(),
        }) {
            Ok(result) => result,
            Err(e) => {
                warn!("Failed to serialize block header for newHeads: {e}");
                return;
            }
        };
        fan_out(&mut self.subscribers, &result, "newHeads");
    }
}

/// A command for the task serving `logs` subscriptions.
enum LogsCommand {
    NewHead(Box<BlockHeader>),
    Subscribe(String, LogSubscriber),
    Unsubscribe(String),
    /// Answered once every command before it is handled.
    Flush(oneshot::Sender<()>),
}

/// A `logs` subscriber, as the task serving them holds it.
struct LogSubscriber {
    sender: Sender<String>,
    filter: LogSubscriptionFilter,
    /// Raised when it unsubscribes, ahead of the command that removes it here.
    cancelled: Arc<AtomicBool>,
}

impl LogSubscriber {
    fn unsubscribed(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Serves `logs` subscriptions until the manager stops: each new head's logs (and those
/// of the blocks it added or removed since the previous one) go to the subscribers whose
/// filter they match.
async fn serve_log_subscriptions(store: Store, mut commands: mpsc::UnboundedReceiver<LogsCommand>) {
    let mut notifier = LogsNotifier {
        store,
        log_subscribers: HashMap::new(),
        last_head: None,
    };
    while let Some(command) = commands.recv().await {
        match command {
            LogsCommand::NewHead(header) => notifier.new_head(&header).await,
            LogsCommand::Subscribe(id, subscriber) => {
                notifier.log_subscribers.insert(id, subscriber);
            }
            LogsCommand::Unsubscribe(id) => {
                notifier.log_subscribers.remove(&id);
            }
            LogsCommand::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

struct LogsNotifier {
    store: Store,
    log_subscribers: HashMap<String, LogSubscriber>,
    last_head: Option<(BlockNumber, H256)>,
}

impl LogsNotifier {
    async fn new_head(&mut self, header: &BlockHeader) {
        self.log_subscribers
            .retain(|_, subscriber| !subscriber.unsubscribed() && !subscriber.sender.is_closed());
        // A head whose logs could not be read is retried from the same previous head.
        if self.log_subscribers.is_empty() || self.notify_logs(self.last_head, header).await {
            self.last_head = Some((header.number, header.hash()));
        }
    }

    /// Returns `false`, having sent nothing, when a block's logs could not be read.
    async fn notify_logs(
        &mut self,
        previous_head: Option<(BlockNumber, H256)>,
        head: &BlockHeader,
    ) -> bool {
        let (removed, added) = match self.logs_route(previous_head, head) {
            Ok(route) => route,
            Err(e) => {
                warn!("Failed to find the blocks for logs notifications: {e}");
                return false;
            }
        };
        let blocks = removed
            .iter()
            .map(|header| (header, true))
            .chain(added.iter().map(|header| (header, false)));
        let mut block_logs = Vec::new();
        for (header, removed) in blocks {
            match self.matching_block_logs(header).await {
                Ok(logs) if !logs.is_empty() => block_logs.push((logs, removed)),
                Ok(_) => {}
                Err(e) => {
                    warn!(
                        block = header.number,
                        "Failed to read logs for logs subscribers: {e:?}"
                    );
                    return false;
                }
            }
        }
        for (logs, removed) in block_logs {
            fan_out_logs(&mut self.log_subscribers, logs, removed);
        }
        true
    }

    async fn matching_block_logs(&self, header: &BlockHeader) -> Result<Vec<RpcLog>, RpcErr> {
        let covered = self.log_subscribers.values().any(|subscriber| {
            !subscriber.unsubscribed() && subscriber.filter.covers(header.number)
        });
        if !covered || header.logs_bloom.is_zero() {
            return Ok(Vec::new());
        }
        let hash = header.hash();
        let receipts = self.store.get_receipts_for_block(&hash).await?;
        let matched = receipts
            .iter()
            .flat_map(|receipt| &receipt.logs)
            .any(|log| {
                self.log_subscribers.values().any(|subscriber| {
                    !subscriber.unsubscribed()
                        && subscriber
                            .filter
                            .matches(header.number, &log.address, &log.topics)
                })
            });
        if !matched {
            return Ok(Vec::new());
        }
        let body = self
            .store
            .get_block_body_by_hash(hash)
            .await?
            .ok_or_else(|| RpcErr::Internal("block body not found".to_string()))?;
        let mut logs = Vec::new();
        collect_receipt_logs(header, &body, &receipts, &HashSet::new(), &[], &mut logs)?;
        Ok(logs)
    }

    /// Blocks `head` removes and adds since `previous_head`, oldest first.
    fn logs_route(
        &self,
        previous_head: Option<(BlockNumber, H256)>,
        head: &BlockHeader,
    ) -> Result<(Vec<BlockHeader>, Vec<BlockHeader>), StoreError> {
        let Some((previous_number, previous_hash)) = previous_head else {
            return Ok((Vec::new(), vec![head.clone()]));
        };
        // Past the limit only a head above the previous one is new.
        let past_limit = || {
            warn!(
                previous = previous_number,
                head = head.number,
                "Logs route past its limit, notifying only the new head's logs"
            );
            let added = if head.number >= previous_number {
                vec![head.clone()]
            } else {
                Vec::new()
            };
            Ok((Vec::new(), added))
        };
        if head.hash() == previous_hash {
            return Ok((Vec::new(), Vec::new()));
        }
        if head.parent_hash == previous_hash {
            return Ok((Vec::new(), vec![head.clone()]));
        }
        if head.number.abs_diff(previous_number) > MAX_LOGS_ROUTE_BLOCKS as u64 {
            return past_limit();
        }
        let Some(mut old) = self.store.get_block_header_by_hash(previous_hash)? else {
            return past_limit();
        };
        let mut new = head.clone();
        let (mut removed, mut added) = (Vec::new(), Vec::new());
        while new.hash() != old.hash() {
            if removed.len() + added.len() == MAX_LOGS_ROUTE_BLOCKS {
                return past_limit();
            }
            let (chain, tip) = if new.number >= old.number {
                (&mut added, &mut new)
            } else {
                (&mut removed, &mut old)
            };
            let Some(parent) = self.store.get_block_header_by_hash(tip.parent_hash)? else {
                return past_limit();
            };
            chain.push(std::mem::replace(tip, parent));
        }
        removed.reverse();
        added.reverse();
        Ok((removed, added))
    }
}

/// One queue entry per block per subscriber, so a busy block fits the channel.
fn fan_out_logs(
    subscribers: &mut HashMap<String, LogSubscriber>,
    logs: Vec<RpcLog>,
    removed: bool,
) {
    let mut serialized: Vec<Option<String>> = vec![None; logs.len()];
    let mut dead_ids: Vec<String> = Vec::new();

    for (sub_id, subscriber) in subscribers.iter() {
        let LogSubscriber { sender, filter, .. } = subscriber;
        if sender.is_closed() {
            dead_ids.push(sub_id.clone());
            continue;
        }
        let mut batch = String::new();
        for (log, json) in logs.iter().zip(serialized.iter_mut()) {
            if !filter.matches(log.block_number, &log.log.address, &log.log.topics) {
                continue;
            }
            if json.is_none() {
                let mut log = log.clone();
                log.removed = removed;
                match serde_json::to_string(&log) {
                    Ok(value) => *json = Some(value),
                    Err(e) => {
                        warn!("Failed to serialize log for logs subscribers: {e}");
                        continue;
                    }
                }
            }
            let Some(json) = json else { continue };
            if !batch.is_empty() {
                batch.push('\n');
            }
            batch.push_str(&subscription_notification(sub_id, json));
        }
        if batch.is_empty() {
            continue;
        }
        // Checked last, after the block's logs were read: an unsubscribe does not wait
        // for this task.
        if subscriber.unsubscribed() {
            dead_ids.push(sub_id.clone());
            continue;
        }
        match sender.try_send(batch) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                dead_ids.push(sub_id.clone());
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                warn!(sub_id = %sub_id, "Subscriber channel full, dropping notification");
            }
        }
    }

    for id in dead_ids {
        debug!(sub_id = %id, "Removing closed logs subscriber");
        subscribers.remove(&id);
    }
}

/// Sends `result`, already serialized, to every subscriber in `subscribers`, dropping the
/// ones whose connection closed. `kind` names the subscription type in logs.
fn fan_out(subscribers: &mut HashMap<String, Sender<String>>, result: &str, kind: &str) {
    let mut dead_ids: Vec<String> = Vec::new();

    for (sub_id, sender) in subscribers.iter() {
        let notification = subscription_notification(sub_id, result);
        match sender.try_send(notification) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                dead_ids.push(sub_id.clone());
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                warn!(sub_id = %sub_id, "Subscriber channel full, dropping notification");
            }
        }
    }

    for id in dead_ids {
        debug!(sub_id = %id, "Removing closed {kind} subscriber");
        subscribers.remove(&id);
    }
}

/// Forwards every transaction the mempool announces to `manager`'s
/// `newPendingTransactions` subscribers, until `cancel_token` is cancelled. While
/// there are none, transactions are dropped here rather than sent to the manager.
pub fn spawn_pending_transactions_feed(
    mut new_transactions: broadcast::Receiver<(H256, MempoolTransaction)>,
    manager: ActorRef<SubscriptionManager>,
    cancel_token: CancellationToken,
) {
    tokio::spawn(async move {
        let Ok(subscribers) = manager.pending_transaction_subscribers().await else {
            return;
        };
        loop {
            tokio::select! {
                received = new_transactions.recv() => match received {
                    Ok(_) if subscribers.load(Ordering::Acquire) == 0 => {}
                    Ok((hash, transaction)) => {
                        if manager.new_pending_transaction(hash, transaction).is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "newPendingTransactions feed fell behind the mempool");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = cancel_token.cancelled() => break,
            }
        }
    });
}

/// Recomputes the sync status for `syncing` subscribers whenever the store
/// signals that one of its inputs changed, skipping it while there are none.
/// Signals that arrive during a recompute collapse into one more, so a state
/// that lasts only between two of them may go unreported. Two inputs change
/// without a signal of their own: the forkchoice target's number once its header
/// is stored, and the head's state becoming available. The next forkchoice update
/// follows within about a slot, so a switch can be reported that late. A failed
/// read is retried on the next signal. A no-op without a sync manager.
pub fn spawn_syncing_feed(
    context: &RpcApiContext,
    manager: ActorRef<SubscriptionManager>,
    cancel_token: CancellationToken,
) {
    let Some(syncer) = context.syncer.clone() else {
        return;
    };
    let storage = context.storage.clone();
    let blockchain = context.blockchain.clone();
    let mut changes = storage.sync_status_changes();
    tokio::spawn(async move {
        let mut synced = false;
        let mut failing = false;
        loop {
            tokio::select! {
                changed = changes.changed() => if changed.is_err() {
                    break;
                },
                _ = cancel_token.cancelled() => break,
            }
            match manager.has_syncing_subscribers().await {
                Ok(true) => {}
                Ok(false) => {
                    // Unsubscribing does not signal, so this reset waits for the
                    // first signal after the last subscriber left. One who subscribes
                    // before then gets the previous band and failure flag, which are
                    // still current: no signal has arrived since they were set.
                    synced = false;
                    failing = false;
                    continue;
                }
                Err(_) => break,
            }
            let tolerance = if synced {
                SYNCING_HEAD_TOLERANCE
            } else {
                SYNCED_HEAD_TOLERANCE
            };
            match sync_status(&storage, &blockchain, &syncer, tolerance).await {
                Ok(status) => {
                    failing = false;
                    synced = matches!(status, SyncStatus::Synced);
                    if manager.new_sync_status(status).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    if !failing {
                        warn!(
                            "Failed to read the sync status for syncing subscribers, retrying on the next change: {e:?}"
                        );
                    }
                    failing = true;
                }
            }
        }
    });
}

/// The standard Ethereum subscription notification for subscription `sub_id`, with
/// `result` (already serialized JSON) spliced in as it is.
pub(crate) fn subscription_notification(sub_id: &str, result: &str) -> String {
    const HEAD: &str = r#"{"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":"#;
    const MIDDLE: &str = r#","result":"#;
    let mut notification =
        String::with_capacity(HEAD.len() + sub_id.len() + MIDDLE.len() + result.len() + 4);
    notification.push_str(HEAD);
    // IDs are `0x`-prefixed hex, which needs no escaping, but are escaped regardless
    // so an ID could never break the envelope.
    if sub_id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        notification.push('"');
        notification.push_str(sub_id);
        notification.push('"');
    } else {
        notification.push_str(&serde_json::to_string(sub_id).unwrap_or_default());
    }
    notification.push_str(MIDDLE);
    notification.push_str(result);
    notification.push_str("}}");
    notification
}

/// Generate a random hex subscription ID (16 bytes / 128 bits).
fn generate_subscription_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("0x{}", hex::encode(bytes))
}
