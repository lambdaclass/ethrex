use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
    time::{Duration, Instant},
};

use ethrex_blockchain::Blockchain;
use ethrex_common::H256;
use ethrex_common::types::{MempoolTransaction, Transaction};
use ethrex_storage::error::StoreError;
use rand::{seq::SliceRandom, thread_rng};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, Response, send_interval},
};
use tracing::{debug, error, trace};

use crate::{
    peer_table::{PeerTable, PeerTableServerProtocol as _},
    rlpx::{
        Message,
        connection::server::PeerConnection,
        eth::{
            eth72::transactions::NewPooledTransactionHashes72,
            transactions::{BroadcastTxView, NewPooledTransactionHashes, Transactions},
        },
        p2p::Capability,
        tx_admission::{MAX_DETACHED_BYTES_PER_PEER, estimated_tx_bytes},
    },
};

// Maximum estimated weight of a single full-body `Transactions` gossip message per peer.
// Kept strictly within half of the receiver's `MAX_DETACHED_BYTES_PER_PEER` (512 KiB) so
// even two back-to-back broadcast ticks are accepted by ethrex peers; any ordinary
// transactions beyond this budget (or any single oversized transaction) fall back to hash
// announcements (`NewPooledTransactionHashes{,72}`) instead of risking silent drops.
const MAX_FULL_TX_BROADCAST_BYTES: usize = MAX_DETACHED_BYTES_PER_PEER / 2;

// Soft limit for the number of transaction hashes sent in a single NewPooledTransactionHashes message as per [the spec](https://github.com/ethereum/devp2p/blob/master/caps/eth.md#newpooledtransactionhashes-0x080)
const NEW_POOLED_TRANSACTION_HASHES_SOFT_LIMIT: usize = 4096;

// Amount of seconds after which we prune broadcast records (We should fine tune this)
const PRUNE_WAIT_TIME_SECS: u64 = 600; // 10 minutes

// Amount of seconds between each prune
const PRUNE_INTERVAL_SECS: u64 = 360; // 6 minutes

// Amount of milliseconds between each broadcast
pub const BROADCAST_INTERVAL_MS: u64 = 1000; // 1 second

#[protocol]
pub trait TxBroadcasterProtocol: Send + Sync {
    fn broadcast_txs(&self) -> Result<(), ActorError>;
    fn add_txs(&self, tx_hashes: Vec<H256>, peer_id: H256) -> Result<(), ActorError>;
    fn add_txs_for_connection(
        &self,
        tx_hashes: Vec<H256>,
        peer_id: H256,
        connection_id: u64,
    ) -> Result<(), ActorError>;
    fn mark_known_txs(
        &self,
        tx_hashes: Vec<H256>,
        peer_id: H256,
        connection_id: u64,
    ) -> Result<(), ActorError>;
    /// Marks the transactions `deliverer` delivered in its session `deliverer_connection_id`,
    /// before the pool admits them, on the deliverer and on `announcers` (each with the delivered
    /// transactions it announced). The delivery `delivery_id` holds these marks until
    /// `finish_pending_delivery`.
    fn mark_pending_delivery(
        &self,
        delivery_id: u64,
        deliverer: H256,
        deliverer_connection_id: u64,
        delivered: Vec<H256>,
        announcers: Vec<(H256, Vec<H256>)>,
    ) -> Result<(), ActorError>;
    /// Ends the delivery `delivery_id` once its admission is over, `unadmitted` being the
    /// delivered transactions the pool does not hold. Sent for every delivery, whatever the pool
    /// kept, so that the broadcaster lets go of it.
    fn finish_pending_delivery(
        &self,
        delivery_id: u64,
        unadmitted: Vec<H256>,
    ) -> Result<(), ActorError>;
    fn forget_txs(&self, tx_hashes: Vec<H256>, peer_id: H256) -> Result<(), ActorError>;
    /// Whether `peer_id` is marked as knowing `tx_hash`, which keeps the broadcaster from
    /// sending the transaction to it.
    fn knows_tx(&self, peer_id: H256, tx_hash: H256) -> Response<bool>;
    /// How many deliveries still hold marks, between `mark_pending_delivery` and
    /// `finish_pending_delivery`.
    fn pending_delivery_count(&self) -> Response<usize>;
    fn forget_txs_for_connection(
        &self,
        tx_hashes: Vec<H256>,
        peer_id: H256,
        connection_id: u64,
    ) -> Result<(), ActorError>;
    fn prune_txs(&self) -> Result<(), ActorError>;
    fn register_peer(&self, peer_id: H256, connection_id: u64) -> Result<(), ActorError>;
    fn remove_peer(&self, peer_id: H256) -> Result<(), ActorError>;
    fn remove_peer_for_connection(
        &self,
        peer_id: H256,
        connection_id: u64,
    ) -> Result<(), ActorError>;
}

#[derive(Debug, Clone, Default)]
struct PeerMask {
    bits: Vec<u64>,
}

impl PeerMask {
    #[inline]
    // Ensure that the internal bit vector can hold the given index
    // If not, resize the vector.
    fn ensure(&mut self, idx: u32) {
        let word = (idx as usize) / 64;
        if self.bits.len() <= word {
            self.bits.resize(word + 1, 0);
        }
    }

    #[inline]
    fn is_set(&self, idx: u32) -> bool {
        let word = (idx as usize) / 64;
        if word >= self.bits.len() {
            return false;
        }
        let bit = (idx as usize) % 64;
        (self.bits[word] >> bit) & 1 == 1
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.bits.iter().all(|word| *word == 0)
    }

    #[inline]
    fn set(&mut self, idx: u32) {
        self.ensure(idx);
        let word = (idx as usize) / 64;
        let bit = (idx as usize) % 64;
        self.bits[word] |= 1u64 << bit;
    }

    #[inline]
    // Clear bit `idx`. Used when a peer's index is freed so a future peer that reuses the
    // index does not inherit a stale "already-sent" bit (which would suppress a real broadcast).
    fn clear(&mut self, idx: u32) {
        let word = (idx as usize) / 64;
        if word < self.bits.len() {
            let bit = (idx as usize) % 64;
            self.bits[word] &= !(1u64 << bit);
        }
    }
}

#[derive(Debug, Clone)]
struct BroadcastRecord {
    peers: PeerMask,
    last_sent: Instant,
}

impl Default for BroadcastRecord {
    fn default() -> Self {
        Self {
            peers: PeerMask::default(),
            last_sent: Instant::now(),
        }
    }
}

/// The mark of `peer` on `tx`, set for a delivery in the peer's session `connection_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DeliveryMark {
    tx: H256,
    peer: H256,
    connection_id: u64,
}

/// The pending deliveries holding a [`DeliveryMark`].
#[derive(Debug, Clone, Copy)]
struct DeliveryMarkHolders {
    count: u32,
    // Whether a holder that already finished saw the pool admit the transaction, which makes
    // the mark stay.
    admitted: bool,
}

#[derive(Debug, Clone)]
pub struct TxBroadcaster {
    peer_table: PeerTable,
    blockchain: Arc<Blockchain>,
    // tx_hash -> broadcast record (which peers know it and when it was last sent)
    known_txs: HashMap<H256, BroadcastRecord>,
    // Assign each peer_id (H256) a u32 index used by PeerMask entries
    peer_indexer: HashMap<H256, u32>,
    // Latest connection id that recorded marks for each peer_id; scoped `forget_txs`
    // checks this so late cleanup from a closed session cannot erase a reconnected session's
    // broadcast marks.
    peer_connection_ids: HashMap<H256, u64>,
    // Next index to assign to a new peer
    next_peer_idx: u32,
    // Indices freed by disconnected peers, reused before allocating new ones. Without this,
    // next_peer_idx (and therefore every PeerMask's width) grows unbounded with peer churn.
    free_indices: Vec<u32>,
    // The marks each delivery being admitted holds, by delivery id (see
    // `do_mark_pending_delivery`).
    pending_deliveries: HashMap<u64, Vec<DeliveryMark>>,
    // The holders of each mark that pending deliveries hold.
    delivery_marks: HashMap<DeliveryMark, DeliveryMarkHolders>,
    tx_broadcasting_time_interval: u64,
}

/// Per-tick precomputed view of a mempool transaction so hash, type, and ordinary canonical
/// length are computed once per tick rather than O(peers) times.
#[derive(Debug, Clone, Copy)]
struct BroadcastTxEntry<'a> {
    view: BroadcastTxView<'a>,
    estimated_bytes: usize,
    is_privileged: bool,
}

/// Sends transaction-hash announcements for borrowed `views` in chunks of
/// [`NEW_POOLED_TRANSACTION_HASHES_SOFT_LIMIT`], skipping empty chunks (e.g. when every blob
/// tx in a chunk had an evicted or pre-72 elided bundle) and moving each built `Message`
/// directly into `connection.outgoing_message`.
///
/// Returns the exact transaction hashes accepted by the peer's actor mailbox so callers only
/// mark hashes that were actually enqueued for delivery.
async fn send_tx_hash_views<'a>(
    views: &[BroadcastTxView<'a>],
    negotiated_eth: Option<Capability>,
    connection: &mut PeerConnection,
    peer_id: H256,
    blockchain: &Arc<Blockchain>,
) -> Result<Vec<H256>, TxBroadcasterError> {
    let Some(eth) = negotiated_eth else {
        return Ok(Vec::new());
    };
    if views.is_empty() {
        return Ok(Vec::new());
    }
    // The announcement gained its `cell_mask` field in eth/72 (EIP-8070); sending
    // that shape on an older session makes the peer's decoder see an over-long list.
    let use_eth72_announcement = eth.version >= 72;
    let mut enqueued_hashes = Vec::with_capacity(views.len());
    for chunk in views.chunks(NEW_POOLED_TRANSACTION_HASHES_SOFT_LIMIT) {
        let (hashes_message, chunk_hashes) = if use_eth72_announcement {
            let announcement =
                NewPooledTransactionHashes72::from_tx_views(chunk.iter().copied(), blockchain)?;
            if announcement.transaction_hashes.is_empty() {
                continue;
            }
            let hashes = announcement.transaction_hashes.clone();
            (Message::NewPooledTransactionHashes72(announcement), hashes)
        } else {
            let announcement =
                NewPooledTransactionHashes::from_tx_views(chunk.iter().copied(), blockchain)?;
            if announcement.transaction_hashes.is_empty() {
                continue;
            }
            let hashes = announcement.transaction_hashes.clone();
            (Message::NewPooledTransactionHashes(announcement), hashes)
        };
        match connection.outgoing_message(hashes_message).await {
            Ok(()) => enqueued_hashes.extend(chunk_hashes),
            Err(err) => {
                debug!(peer_id = %format!("{:#x}", peer_id), err = ?err, "Failed to send transaction hashes");
                break;
            }
        }
    }
    Ok(enqueued_hashes)
}

/// Sends transaction-hash announcements for a borrowed slice of mempool transactions without
/// cloning any `Transaction` or `BlobsBundle`, returning the exact hashes enqueued on the
/// peer connection.
pub async fn send_tx_hashes(
    txs: &[MempoolTransaction],
    negotiated_eth: Option<Capability>,
    connection: &mut PeerConnection,
    peer_id: H256,
    blockchain: &Arc<Blockchain>,
) -> Result<Vec<H256>, TxBroadcasterError> {
    if txs.is_empty() || negotiated_eth.is_none() {
        return Ok(Vec::new());
    }
    let views: Vec<BroadcastTxView<'_>> = txs
        .iter()
        .map(|tx| BroadcastTxView::from_tx(tx.transaction()))
        .collect();
    send_tx_hash_views(&views, negotiated_eth, connection, peer_id, blockchain).await
}

#[actor(protocol = TxBroadcasterProtocol)]
impl TxBroadcaster {
    pub fn spawn(
        kademlia: PeerTable,
        blockchain: Arc<Blockchain>,
        tx_broadcasting_time_interval: u64,
    ) -> Result<ActorRef<TxBroadcaster>, TxBroadcasterError> {
        debug!("Starting transaction broadcaster");

        let state = TxBroadcaster {
            peer_table: kademlia,
            blockchain,
            known_txs: HashMap::new(),
            peer_indexer: HashMap::new(),
            peer_connection_ids: HashMap::new(),
            next_peer_idx: 0,
            free_indices: Vec::new(),
            pending_deliveries: HashMap::new(),
            delivery_marks: HashMap::new(),
            tx_broadcasting_time_interval,
        };

        Ok(state.start())
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        send_interval(
            Duration::from_millis(self.tx_broadcasting_time_interval),
            ctx.clone(),
            tx_broadcaster_protocol::BroadcastTxs,
        );

        send_interval(
            Duration::from_secs(PRUNE_INTERVAL_SECS),
            ctx.clone(),
            tx_broadcaster_protocol::PruneTxs,
        );
    }

    #[send_handler]
    async fn handle_broadcast_txs(
        &mut self,
        _msg: tx_broadcaster_protocol::BroadcastTxs,
        _ctx: &Context<Self>,
    ) {
        trace!(received = "BroadcastTxs");

        let _ = self.do_broadcast_txs().await.inspect_err(|err| {
            error!(err = ?err, "Failed to broadcast transactions");
        });
    }

    #[send_handler]
    async fn handle_add_txs(&mut self, msg: tx_broadcaster_protocol::AddTxs, _ctx: &Context<Self>) {
        debug!(received = "AddTxs", tx_count = msg.tx_hashes.len());
        self.do_add_txs(msg.tx_hashes, msg.peer_id);
    }

    #[send_handler]
    async fn handle_add_txs_for_connection(
        &mut self,
        msg: tx_broadcaster_protocol::AddTxsForConnection,
        _ctx: &Context<Self>,
    ) {
        debug!(
            received = "AddTxsForConnection",
            tx_count = msg.tx_hashes.len(),
            connection_id = msg.connection_id
        );
        self.do_add_txs_for_connection(msg.tx_hashes, msg.peer_id, msg.connection_id);
    }

    #[send_handler]
    async fn handle_mark_known_txs(
        &mut self,
        msg: tx_broadcaster_protocol::MarkKnownTxs,
        _ctx: &Context<Self>,
    ) {
        self.do_mark_known_txs(msg.tx_hashes, msg.peer_id, msg.connection_id);
    }

    #[send_handler]
    async fn handle_mark_pending_delivery(
        &mut self,
        msg: tx_broadcaster_protocol::MarkPendingDelivery,
        _ctx: &Context<Self>,
    ) {
        self.do_mark_pending_delivery(
            msg.delivery_id,
            msg.deliverer,
            msg.deliverer_connection_id,
            msg.delivered,
            msg.announcers,
        );
    }

    #[send_handler]
    async fn handle_finish_pending_delivery(
        &mut self,
        msg: tx_broadcaster_protocol::FinishPendingDelivery,
        _ctx: &Context<Self>,
    ) {
        self.do_finish_pending_delivery(msg.delivery_id, msg.unadmitted);
    }

    #[request_handler]
    async fn handle_pending_delivery_count(
        &mut self,
        _msg: tx_broadcaster_protocol::PendingDeliveryCount,
        _ctx: &Context<Self>,
    ) -> usize {
        self.pending_deliveries.len()
    }

    #[request_handler]
    async fn handle_knows_tx(
        &mut self,
        msg: tx_broadcaster_protocol::KnowsTx,
        _ctx: &Context<Self>,
    ) -> bool {
        self.peer_indexer
            .get(&msg.peer_id)
            .is_some_and(|&peer_idx| {
                self.known_txs
                    .get(&msg.tx_hash)
                    .is_some_and(|record| record.peers.is_set(peer_idx))
            })
    }

    #[send_handler]
    async fn handle_forget_txs(
        &mut self,
        msg: tx_broadcaster_protocol::ForgetTxs,
        _ctx: &Context<Self>,
    ) {
        self.do_forget_txs(msg.tx_hashes, msg.peer_id);
    }

    #[send_handler]
    async fn handle_forget_txs_for_connection(
        &mut self,
        msg: tx_broadcaster_protocol::ForgetTxsForConnection,
        _ctx: &Context<Self>,
    ) {
        self.do_forget_txs_for_connection(msg.tx_hashes, msg.peer_id, msg.connection_id);
    }

    #[send_handler]
    async fn handle_prune_txs(
        &mut self,
        _msg: tx_broadcaster_protocol::PruneTxs,
        _ctx: &Context<Self>,
    ) {
        debug!(received = "PruneTxs");
        let now = Instant::now();
        let before = self.known_txs.len();
        let prune_window = Duration::from_secs(PRUNE_WAIT_TIME_SECS);

        self.known_txs
            .retain(|_, record| now.duration_since(record.last_sent) < prune_window);
        debug!(
            before = before,
            after = self.known_txs.len(),
            "Pruned old broadcasted transactions"
        );

        // Piggyback the alternates-map sweep on this same tick.
        let _ = self.blockchain.mempool.prune_alternates(prune_window);
    }

    #[send_handler]
    async fn handle_register_peer(
        &mut self,
        msg: tx_broadcaster_protocol::RegisterPeer,
        _ctx: &Context<Self>,
    ) {
        self.do_register_peer(msg.peer_id, msg.connection_id);
    }

    #[send_handler]
    async fn handle_remove_peer(
        &mut self,
        msg: tx_broadcaster_protocol::RemovePeer,
        _ctx: &Context<Self>,
    ) {
        self.do_remove_peer(msg.peer_id);
    }

    #[send_handler]
    async fn handle_remove_peer_for_connection(
        &mut self,
        msg: tx_broadcaster_protocol::RemovePeerForConnection,
        _ctx: &Context<Self>,
    ) {
        self.do_remove_peer_for_connection(msg.peer_id, msg.connection_id);
    }

    // Clear a peer's bits from every known_txs record without releasing its index.
    fn clear_peer_bits(&mut self, peer_id: H256) {
        if let Some(&idx) = self.peer_indexer.get(&peer_id) {
            for record in self.known_txs.values_mut() {
                record.peers.clear(idx);
            }
        }
    }

    // Register (or advance to) a live session for `peer_id`. Session IDs are strictly
    // monotonically assigned by `PeerTableServer`, so any `connection_id <= current` is
    // either a duplicate registration or a stale queued cast from an older session and must
    // leave the live session's marks untouched.
    fn do_register_peer(&mut self, peer_id: H256, connection_id: u64) {
        if self
            .peer_connection_ids
            .get(&peer_id)
            .is_some_and(|&current| connection_id <= current)
        {
            return;
        }
        self.clear_peer_bits(peer_id);
        self.peer_connection_ids.insert(peer_id, connection_id);
    }

    // Remove a disconnected peer: drop its index mapping, clear its bit from every known_txs
    // record (so a future peer reusing the index isn't treated as already-notified), and return
    // the index to the free-list — bounding peer_indexer and every PeerMask's width to live peers.
    fn do_remove_peer(&mut self, peer_id: H256) {
        self.peer_connection_ids.remove(&peer_id);
        if let Some(idx) = self.peer_indexer.remove(&peer_id) {
            for record in self.known_txs.values_mut() {
                record.peers.clear(idx);
            }
            self.free_indices.push(idx);
        }
    }

    // Connection-scoped peer removal: ignores teardown from an older session if a reconnect
    // has already registered under a newer `connection_id`, preventing an interleaved old
    // teardown from wiping the live reconnect's marks and session id.
    fn do_remove_peer_for_connection(&mut self, peer_id: H256, connection_id: u64) {
        if self.peer_connection_ids.get(&peer_id) != Some(&connection_id) {
            return;
        }
        self.do_remove_peer(peer_id);
    }

    // Get or assign a unique index to the peer_id
    #[inline]
    fn peer_index(&mut self, peer_id: H256) -> u32 {
        if let Some(&idx) = self.peer_indexer.get(&peer_id) {
            idx
        } else {
            // We are assigning indexes sequentially, so next_peer_idx is always the next available one.
            // self.peer_indexer.len() could be used instead of next_peer_idx but avoided here if we ever
            // remove entries from peer_indexer in the future.
            // Reuse a freed index if available, otherwise allocate the next one.
            let idx = self.free_indices.pop().unwrap_or_else(|| {
                let idx = self.next_peer_idx;
                // In practice we won't exceed u32::MAX (~4.29 Billion) peers.
                self.next_peer_idx += 1;
                idx
            });
            self.peer_indexer.insert(peer_id, idx);
            idx
        }
    }

    fn do_add_txs(&mut self, txs: Vec<H256>, peer_id: H256) {
        debug!(total = self.known_txs.len(), adding = txs.len(), peer_id = %format!("{:#x}", peer_id), "Adding transactions to known list");

        if txs.is_empty() {
            return;
        }

        let now = Instant::now();
        let peer_idx = self.peer_index(peer_id);
        for tx in txs {
            let record = self.known_txs.entry(tx).or_default();
            record.peers.set(peer_idx);
            record.last_sent = now;
        }
    }

    // Track `connection_id` as the session of `peer_id` that marks land on, and say whether
    // they land: a newer session replaces the registered one and clears its marks, an older one
    // is stale and marks nothing.
    fn adopt_session(&mut self, peer_id: H256, connection_id: u64) -> bool {
        match self.peer_connection_ids.get(&peer_id) {
            Some(&current) if connection_id < current => return false,
            Some(&current) if connection_id > current => {
                self.clear_peer_bits(peer_id);
                self.peer_connection_ids.insert(peer_id, connection_id);
            }
            None => {
                self.peer_connection_ids.insert(peer_id, connection_id);
            }
            Some(_) => {}
        }
        true
    }

    fn do_add_txs_for_connection(&mut self, txs: Vec<H256>, peer_id: H256, connection_id: u64) {
        if self.adopt_session(peer_id, connection_id) {
            self.do_add_txs(txs, peer_id);
        }
    }

    // Mark `peer_id` as knowing the transactions of `txs` it announced, so they are never sent
    // back to it. Only those with a record or in the pool are marked; no record is created for
    // any other hash. A transaction outside the pool is never broadcast, and recording it would
    // let a peer fill `known_txs` with hashes it made up. Only the live session `connection_id`
    // is marked. Unlike `do_add_txs`, a peer the broadcaster does not track (one that already
    // disconnected) never gets an index, which no teardown would free, and records keep their
    // prune time, so a transaction announced again and again does not keep its record alive.
    fn do_mark_known_txs(&mut self, txs: Vec<H256>, peer_id: H256, connection_id: u64) {
        if self.peer_connection_ids.get(&peer_id) != Some(&connection_id) {
            return;
        }
        let known = self.recorded_or_pooled(txs);
        if known.is_empty() {
            return;
        }
        let peer_idx = self.peer_index(peer_id);
        for tx in known {
            self.known_txs.entry(tx).or_default().peers.set(peer_idx);
        }
    }

    // The transactions of `txs` with a record or in the pool, the only ones a peer that did not
    // deliver them is marked on (see `do_mark_known_txs`).
    fn recorded_or_pooled(&self, txs: Vec<H256>) -> Vec<H256> {
        let (mut known, unrecorded): (Vec<H256>, Vec<H256>) = txs
            .into_iter()
            .partition(|tx| self.known_txs.contains_key(tx));
        if !unrecorded.is_empty() {
            match self.blockchain.mempool.pooled_txs(&unrecorded) {
                Ok(pooled) => known.extend(pooled),
                Err(err) => {
                    debug!(err = ?err, "Failed to read the pool for announced transactions")
                }
            }
        }
        known
    }

    // Mark the transactions a peer delivered before the pool admits any of them, so that no
    // broadcast tick sends them back to a peer that knows them: the deliverer, as
    // `do_add_txs_for_connection` marks it, and the peers that announced them, each with the
    // delivered transactions it announced, as `do_mark_known_txs` marks them on their live
    // session. The deliverer is never marked as an announcer, which could mark a newer session
    // than the one that delivered.
    //
    // The delivery `delivery_id` holds each mark it sets, and each one another pending delivery
    // set and still holds, until `do_finish_pending_delivery`. A mark that was set any other way
    // (an announcement, a send, a delivery the pool admitted) is not held, and no delivery
    // clears it.
    fn do_mark_pending_delivery(
        &mut self,
        delivery_id: u64,
        deliverer: H256,
        deliverer_connection_id: u64,
        delivered: Vec<H256>,
        announcers: Vec<(H256, Vec<H256>)>,
    ) {
        let mut held = Vec::new();
        if self.adopt_session(deliverer, deliverer_connection_id) && !delivered.is_empty() {
            let now = Instant::now();
            let peer_idx = self.peer_index(deliverer);
            for tx in delivered {
                let record = self.known_txs.entry(tx).or_default();
                record.last_sent = now;
                let mark = DeliveryMark {
                    tx,
                    peer: deliverer,
                    connection_id: deliverer_connection_id,
                };
                if hold_delivery_mark(record, &mut self.delivery_marks, mark, peer_idx) {
                    held.push(mark);
                }
            }
        }
        for (peer, txs) in announcers {
            if peer == deliverer {
                continue;
            }
            let Some(&live) = self.peer_connection_ids.get(&peer) else {
                continue;
            };
            let txs = self.recorded_or_pooled(txs);
            if txs.is_empty() {
                continue;
            }
            let peer_idx = self.peer_index(peer);
            for tx in txs {
                let record = self.known_txs.entry(tx).or_default();
                let mark = DeliveryMark {
                    tx,
                    peer,
                    connection_id: live,
                };
                if hold_delivery_mark(record, &mut self.delivery_marks, mark, peer_idx) {
                    held.push(mark);
                }
            }
        }
        if !held.is_empty() {
            self.pending_deliveries.insert(delivery_id, held);
        }
    }

    // End the delivery `delivery_id`, releasing the marks it holds. A mark is cleared once its
    // last holder releases it, and only if no holder saw the pool admit its transaction and the
    // session it was set in is still the peer's live one: a reconnect's marks are its own.
    // Records left with no peer are dropped, so `known_txs` keeps only what the pool admitted.
    fn do_finish_pending_delivery(&mut self, delivery_id: u64, unadmitted: Vec<H256>) {
        let Some(held) = self.pending_deliveries.remove(&delivery_id) else {
            return;
        };
        let unadmitted: HashSet<H256> = unadmitted.into_iter().collect();
        for mark in held {
            let Entry::Occupied(mut holders) = self.delivery_marks.entry(mark) else {
                continue;
            };
            let remaining = holders.get_mut();
            remaining.admitted |= !unadmitted.contains(&mark.tx);
            remaining.count = remaining.count.saturating_sub(1);
            if remaining.count > 0 {
                continue;
            }
            if holders.remove().admitted
                || self.peer_connection_ids.get(&mark.peer) != Some(&mark.connection_id)
            {
                continue;
            }
            let Some(&peer_idx) = self.peer_indexer.get(&mark.peer) else {
                continue;
            };
            if let Entry::Occupied(mut record) = self.known_txs.entry(mark.tx) {
                record.get_mut().peers.clear(peer_idx);
                if record.get().peers.is_empty() {
                    record.remove();
                }
            }
        }
    }

    // Undo `do_add_txs` for transactions a peer sent that the mempool did not keep: clear the
    // peer's bit and drop records no peer is marked on, so `known_txs` only retains what was
    // admitted instead of every hash a peer sends.
    fn do_forget_txs(&mut self, txs: Vec<H256>, peer_id: H256) {
        let Some(&peer_idx) = self.peer_indexer.get(&peer_id) else {
            return;
        };
        for tx in txs {
            if let Entry::Occupied(mut record) = self.known_txs.entry(tx) {
                record.get_mut().peers.clear(peer_idx);
                if record.get().peers.is_empty() {
                    record.remove();
                }
            }
        }
    }

    // Session-scoped `do_forget_txs`: ignores cleanup if the peer already disconnected or
    // reconnected under a different connection id, so late background cleanup from a closed
    // session cannot erase broadcast marks made by a live reconnect.
    fn do_forget_txs_for_connection(&mut self, txs: Vec<H256>, peer_id: H256, connection_id: u64) {
        if self.peer_connection_ids.get(&peer_id) != Some(&connection_id) {
            return;
        }
        self.do_forget_txs(txs, peer_id);
    }

    /// Partitions full-body eligible transactions for a single peer into:
    /// - transactions that fit within [`MAX_FULL_TX_BROADCAST_BYTES`] (to send via
    ///   `Message::Transactions`),
    /// - their hashes (to mark upon mailbox acceptance),
    /// - overflow ordinary transactions (to announce via `NewPooledTransactionHashes{,72}`
    ///   so receivers never drop an over-budget detached batch).
    fn partition_full_body_for_peer<'a>(
        &self,
        full_txs: &[&'a BroadcastTxEntry<'a>],
        peer_idx: u32,
    ) -> (Vec<Transaction>, Vec<H256>, Vec<&'a BroadcastTxEntry<'a>>) {
        let mut txs_to_send = Vec::new();
        let mut hashes_to_mark = Vec::new();
        let mut full_bytes_used = 0usize;
        let mut overflow_announce_txs = Vec::new();
        for &entry in full_txs {
            if !self
                .known_txs
                .get(&entry.view.hash)
                .is_some_and(|record| record.peers.is_set(peer_idx))
            {
                if full_bytes_used.saturating_add(entry.estimated_bytes)
                    <= MAX_FULL_TX_BROADCAST_BYTES
                {
                    full_bytes_used = full_bytes_used.saturating_add(entry.estimated_bytes);
                    hashes_to_mark.push(entry.view.hash);
                    txs_to_send.push(entry.view.tx.clone());
                } else {
                    overflow_announce_txs.push(entry);
                }
            }
        }
        (txs_to_send, hashes_to_mark, overflow_announce_txs)
    }

    /// The transactions of `txs` to announce by hash to the peer at `peer_idx`: the
    /// non-privileged ones it is not known to have.
    fn views_to_announce<'a>(
        &self,
        txs: &[&BroadcastTxEntry<'a>],
        peer_idx: u32,
    ) -> Vec<BroadcastTxView<'a>> {
        txs.iter()
            .filter(|entry| {
                !entry.is_privileged
                    && !self
                        .known_txs
                        .get(&entry.view.hash)
                        .is_some_and(|record| record.peers.is_set(peer_idx))
            })
            .map(|entry| entry.view)
            .collect()
    }

    async fn do_broadcast_txs(&mut self) -> Result<(), TxBroadcasterError> {
        let txs_to_broadcast = self
            .blockchain
            .mempool
            .get_txs_for_broadcast()
            .map_err(|_| TxBroadcasterError::Broadcast)?;
        if txs_to_broadcast.is_empty() {
            return Ok(());
        }
        let mut peers = self.peer_table.get_connected_peers().await?;
        let peer_sqrt = (peers.len() as f64).sqrt();

        // Precompute immutable per-tx metadata (hash, type, ordinary canonical length) once
        // for the whole tick instead of recomputing and deep-cloning per peer.
        let entries: Vec<BroadcastTxEntry<'_>> = txs_to_broadcast
            .iter()
            .map(|mempool_tx| {
                let tx = mempool_tx.transaction();
                BroadcastTxEntry {
                    view: BroadcastTxView::from_tx(tx),
                    estimated_bytes: estimated_tx_bytes(tx),
                    is_privileged: tx.is_privileged(),
                }
            })
            .collect();

        // Full-body eligible transactions (non-blob, non-frame, non-privileged), borrowed
        // until per-peer filtering selects which transactions each peer actually needs.
        let full_txs: Vec<&BroadcastTxEntry<'_>> = entries
            .iter()
            .filter(|entry| {
                // Blob (EIP-4844) and frame (EIP-8141) transactions have large
                // bodies, so they are announced by hash only (never full-body
                // broadcast), mirroring the EIP-4844 propagation policy.
                !matches!(entry.view.tx, Transaction::EIP4844Transaction(_))
                    && !matches!(entry.view.tx, Transaction::FrameTransaction(_))
                    && !entry.is_privileged
            })
            .collect();

        // Transactions announced by hash only (not full-body): blob (EIP-4844)
        // and frame (EIP-8141) transactions.
        let announce_only_txs: Vec<&BroadcastTxEntry<'_>> = entries
            .iter()
            .filter(|entry| {
                (matches!(entry.view.tx, Transaction::EIP4844Transaction(_))
                    || matches!(entry.view.tx, Transaction::FrameTransaction(_)))
                    && !entry.is_privileged
            })
            .collect();

        let all_announce_txs: Vec<&BroadcastTxEntry<'_>> = entries
            .iter()
            .filter(|entry| !entry.is_privileged)
            .collect();

        peers.shuffle(&mut thread_rng());
        let full_peer_count = (peer_sqrt.ceil() as usize).min(peers.len());
        let mut peer_iter = peers.into_iter();

        for (peer_id, mut connection, negotiated_eth, connection_id) in
            peer_iter.by_ref().take(full_peer_count)
        {
            if let Some(cid) = connection_id {
                self.do_register_peer(peer_id, cid);
            }
            let peer_idx = self.peer_index(peer_id);
            let (txs_to_send, hashes_to_mark, overflow_announce_txs) =
                self.partition_full_body_for_peer(&full_txs, peer_idx);
            if !txs_to_send.is_empty() {
                // If a peer is selected to receive the full transactions, we don't send the
                // announce-only transactions (blob/frame) or over-budget ordinary overflow in
                // `Transactions`, since they are announced by hash below.
                let txs_message = Message::Transactions(Transactions {
                    transactions: txs_to_send,
                });
                match connection.outgoing_message(txs_message).await {
                    Ok(()) => match connection_id {
                        Some(cid) => {
                            self.do_add_txs_for_connection(hashes_to_mark, peer_id, cid);
                        }
                        None => self.do_add_txs(hashes_to_mark, peer_id),
                    },
                    Err(err) => {
                        debug!(peer_id = %format!("{:#x}", peer_id), err = ?err, "Failed to send transactions");
                        continue;
                    }
                }
            }
            if overflow_announce_txs.is_empty() {
                self.send_tx_hashes_internal(
                    &announce_only_txs,
                    negotiated_eth,
                    &mut connection,
                    peer_id,
                    connection_id,
                )
                .await?;
            } else {
                let mut combined_announce =
                    Vec::with_capacity(announce_only_txs.len() + overflow_announce_txs.len());
                combined_announce.extend_from_slice(&announce_only_txs);
                combined_announce.extend_from_slice(&overflow_announce_txs);
                self.send_tx_hashes_internal(
                    &combined_announce,
                    negotiated_eth,
                    &mut connection,
                    peer_id,
                    connection_id,
                )
                .await?;
            }
        }
        for (peer_id, mut connection, negotiated_eth, connection_id) in peer_iter {
            // If a peer is not selected to receive the full transactions, we only send the
            // hashes of all transactions (including blob transactions).
            self.send_tx_hashes_internal(
                &all_announce_txs,
                negotiated_eth,
                &mut connection,
                peer_id,
                connection_id,
            )
            .await?;
        }
        let broadcasted_hashes: Vec<H256> = entries.iter().map(|entry| entry.view.hash).collect();
        self.blockchain
            .mempool
            .remove_broadcasted_txs(&broadcasted_hashes)?;
        Ok(())
    }

    async fn send_tx_hashes_internal(
        &mut self,
        txs: &[&BroadcastTxEntry<'_>],
        negotiated_eth: Option<Capability>,
        connection: &mut PeerConnection,
        peer_id: H256,
        connection_id: Option<u64>,
    ) -> Result<(), TxBroadcasterError> {
        if txs.is_empty() || negotiated_eth.is_none() {
            return Ok(());
        }
        if let Some(cid) = connection_id {
            self.do_register_peer(peer_id, cid);
        }
        let peer_idx = self.peer_index(peer_id);
        let views_to_send = self.views_to_announce(txs, peer_idx);
        if views_to_send.is_empty() {
            return Ok(());
        }
        let enqueued = send_tx_hash_views(
            &views_to_send,
            negotiated_eth,
            connection,
            peer_id,
            &self.blockchain,
        )
        .await?;
        if !enqueued.is_empty() {
            match connection_id {
                Some(cid) => self.do_add_txs_for_connection(enqueued, peer_id, cid),
                None => self.do_add_txs(enqueued, peer_id),
            }
        }
        Ok(())
    }
}

/// Sets `mark` on `record` (`peer_idx` being the index of the marked peer) for a pending
/// delivery, and says whether the delivery holds it: when the mark was not set yet, or when other
/// pending deliveries hold it. A mark set some other way stays as it is.
fn hold_delivery_mark(
    record: &mut BroadcastRecord,
    delivery_marks: &mut HashMap<DeliveryMark, DeliveryMarkHolders>,
    mark: DeliveryMark,
    peer_idx: u32,
) -> bool {
    if let Some(holders) = delivery_marks.get_mut(&mark) {
        holders.count = holders.count.saturating_add(1);
    } else if record.peers.is_set(peer_idx) {
        return false;
    } else {
        delivery_marks.insert(
            mark,
            DeliveryMarkHolders {
                count: 1,
                admitted: false,
            },
        );
    }
    record.peers.set(peer_idx);
    true
}

#[derive(Debug, thiserror::Error)]
pub enum TxBroadcasterError {
    #[error("Failed to broadcast transactions")]
    Broadcast,
    #[error(transparent)]
    StoreError(#[from] StoreError),
    #[error(transparent)]
    PeerTableError(#[from] ActorError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_table::PeerTableServer;
    use ethrex_storage::{EngineType, Store};

    fn broadcaster() -> TxBroadcaster {
        let store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
        TxBroadcaster {
            peer_table: PeerTableServer::spawn(H256::zero(), 10, store.clone()),
            blockchain: Arc::new(Blockchain::default_with_store(store)),
            known_txs: HashMap::new(),
            peer_indexer: HashMap::new(),
            peer_connection_ids: HashMap::new(),
            next_peer_idx: 0,
            free_indices: Vec::new(),
            pending_deliveries: HashMap::new(),
            delivery_marks: HashMap::new(),
            tx_broadcasting_time_interval: BROADCAST_INTERVAL_MS,
        }
    }

    #[tokio::test]
    async fn forgotten_txs_keep_only_other_peers_marks() {
        let mut broadcaster = broadcaster();
        let (sender, other) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let (admitted, rejected, rejected_known_to_other) = (
            H256::from_low_u64_be(10),
            H256::from_low_u64_be(11),
            H256::from_low_u64_be(12),
        );
        broadcaster.do_add_txs(vec![admitted, rejected, rejected_known_to_other], sender);
        broadcaster.do_add_txs(vec![rejected_known_to_other], other);

        broadcaster.do_forget_txs(vec![rejected, rejected_known_to_other], sender);

        let sender_idx = broadcaster.peer_index(sender);
        let other_idx = broadcaster.peer_index(other);
        assert!(broadcaster.known_txs[&admitted].peers.is_set(sender_idx));
        assert!(!broadcaster.known_txs.contains_key(&rejected));
        let shared = &broadcaster.known_txs[&rejected_known_to_other];
        assert!(!shared.peers.is_set(sender_idx));
        assert!(shared.peers.is_set(other_idx));
    }

    #[tokio::test]
    async fn forget_txs_for_connection_ignores_stale_session_after_reconnect() {
        let mut broadcaster = broadcaster();
        let peer = H256::from_low_u64_be(0x42);
        let tx = H256::from_low_u64_be(0x99);

        // Session 1 marks `tx`, disconnects, and Session 2 reconnects and marks `tx`.
        broadcaster.do_add_txs_for_connection(vec![tx], peer, 1);
        broadcaster.do_remove_peer(peer);
        broadcaster.do_add_txs_for_connection(vec![tx], peer, 2);

        // Late cleanup from Session 1 must NOT erase Session 2's mark.
        broadcaster.do_forget_txs_for_connection(vec![tx], peer, 1);
        let peer_idx = broadcaster.peer_index(peer);
        assert!(broadcaster.known_txs[&tx].peers.is_set(peer_idx));

        // Cleanup from Session 2 DOES clear it.
        broadcaster.do_forget_txs_for_connection(vec![tx], peer, 2);
        assert!(!broadcaster.known_txs.contains_key(&tx));
    }

    #[tokio::test]
    async fn borrowed_announcements_match_owned_for_mixed_and_elided_and_missing_blobs() {
        use ethrex_common::types::{
            BYTES_PER_BLOB, BlobsBundle, EIP1559Transaction, EIP4844Transaction,
        };
        use ethrex_crypto::NativeCrypto;

        let store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
        let blockchain = Arc::new(Blockchain::default_with_store(store));
        let sender = ethrex_common::Address::from_low_u64_be(1);

        let regular = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 0,
            gas_limit: 21_000,
            ..Default::default()
        });
        let full_blob = Transaction::EIP4844Transaction(EIP4844Transaction {
            nonce: 1,
            blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
            ..Default::default()
        });
        let elided_blob = Transaction::EIP4844Transaction(EIP4844Transaction {
            nonce: 2,
            blob_versioned_hashes: vec![H256::from_low_u64_be(2)],
            ..Default::default()
        });
        let missing_bundle_blob = Transaction::EIP4844Transaction(EIP4844Transaction {
            nonce: 3,
            blob_versioned_hashes: vec![H256::from_low_u64_be(3)],
            ..Default::default()
        });

        let full_hash = full_blob.hash(&NativeCrypto);
        let elided_hash = elided_blob.hash(&NativeCrypto);
        let full_bundle = BlobsBundle {
            blobs: vec![[0x11; BYTES_PER_BLOB]],
            commitments: vec![[0x22; 48]],
            proofs: vec![[0x33; 48]; 128],
            version: 1,
        };
        let elided_bundle = BlobsBundle {
            blobs: vec![],
            commitments: vec![[0x44; 48]],
            proofs: vec![[0x55; 48]; 128],
            version: 1,
        };
        blockchain
            .mempool
            .add_blob_transaction(
                full_hash,
                sender,
                MempoolTransaction::new(full_blob.clone(), sender),
                full_bundle,
                None,
                None,
            )
            .expect("add full blob");
        blockchain
            .mempool
            .add_blob_transaction(
                elided_hash,
                sender,
                MempoolTransaction::new(elided_blob.clone(), sender),
                elided_bundle,
                None,
                None,
            )
            .expect("add elided blob");

        let txs = vec![regular, full_blob, elided_blob, missing_bundle_blob];
        let views: Vec<BroadcastTxView<'_>> = txs.iter().map(BroadcastTxView::from_tx).collect();

        let owned_71 = NewPooledTransactionHashes::new(txs.clone(), &blockchain).expect("owned 71");
        let borrowed_71 =
            NewPooledTransactionHashes::from_tx_views(views.iter().copied(), &blockchain)
                .expect("borrowed 71");
        assert_eq!(owned_71, borrowed_71);
        // Pre-72 skips elided and missing-bundle blobs, keeping regular + full_blob.
        assert_eq!(borrowed_71.transaction_hashes.len(), 2);

        let owned_72 =
            NewPooledTransactionHashes72::new(txs.clone(), &blockchain).expect("owned 72");
        let borrowed_72 =
            NewPooledTransactionHashes72::from_tx_views(views.iter().copied(), &blockchain)
                .expect("borrowed 72");
        assert_eq!(owned_72, borrowed_72);
        // Eth/72 keeps regular + full_blob + elided_blob (skips missing_bundle_blob),
        // and cell_mask is u128::MAX & 0 = 0.
        assert_eq!(borrowed_72.transaction_hashes.len(), 3);
        assert_eq!(borrowed_72.cell_mask, Some(0));

        // Regular-only eth/72 chunk has nil (None) cell_mask.
        let reg_only_72 =
            NewPooledTransactionHashes72::from_tx_views(std::iter::once(views[0]), &blockchain)
                .expect("reg only 72");
        assert_eq!(reg_only_72.cell_mask, None);
    }

    #[tokio::test]
    async fn send_tx_hashes_internal_marks_only_emitted_and_accepted_hashes() {
        use ethrex_common::types::{EIP1559Transaction, EIP4844Transaction};
        use ethrex_crypto::NativeCrypto;

        let mut bc = broadcaster();
        let peer_id = H256::from_low_u64_be(0x77);

        // Missing-bundle blob tx produces an empty chunk -> must NOT be marked in known_txs
        // even on a live connection!
        let missing_blob = Transaction::EIP4844Transaction(EIP4844Transaction {
            nonce: 9,
            blob_versioned_hashes: vec![H256::from_low_u64_be(9)],
            ..Default::default()
        });
        let missing_hash = missing_blob.hash(&NativeCrypto);
        let entry_missing = BroadcastTxEntry {
            view: BroadcastTxView::from_tx(&missing_blob),
            estimated_bytes: estimated_tx_bytes(&missing_blob),
            is_privileged: false,
        };

        let mut live_conn = PeerConnection::unestablished();
        bc.send_tx_hashes_internal(
            &[&entry_missing],
            Some(Capability::eth(68)),
            &mut live_conn,
            peer_id,
            None,
        )
        .await
        .expect("empty chunk skipped");
        assert!(
            !bc.known_txs.contains_key(&missing_hash),
            "evicted/missing blob bundle must not be falsely marked in known_txs"
        );

        // Wait for HandshakeFailed actor to finish stopping so its mailbox rejects sends.
        let mut closed_conn = PeerConnection::unestablished();
        for _ in 0..50 {
            if closed_conn
                .outgoing_message(Message::Transactions(Transactions::new(vec![])))
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let regular = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 10,
            ..Default::default()
        });
        let regular_hash = regular.hash(&NativeCrypto);
        let entry_regular = BroadcastTxEntry {
            view: BroadcastTxView::from_tx(&regular),
            estimated_bytes: estimated_tx_bytes(&regular),
            is_privileged: false,
        };
        bc.send_tx_hashes_internal(
            &[&entry_regular],
            Some(Capability::eth(68)),
            &mut closed_conn,
            peer_id,
            None,
        )
        .await
        .expect("closed send handled gracefully");
        assert!(
            !bc.known_txs.contains_key(&regular_hash),
            "failed send to disconnected peer must not mark hash in known_txs"
        );
    }

    #[tokio::test]
    async fn stale_remove_peer_for_connection_does_not_erase_reconnect_marks() {
        let mut broadcaster = broadcaster();
        let peer = H256::from_low_u64_be(0x55);
        let tx_old = H256::from_low_u64_be(0xa1);
        let tx_new = H256::from_low_u64_be(0xa2);

        // Session 1 registers and records a broadcast mark.
        broadcaster.do_register_peer(peer, 1);
        broadcaster.do_add_txs_for_connection(vec![tx_old], peer, 1);

        // Peer reconnects as Session 2 and registers BEFORE Session 1's remove arrives.
        // Session 2 starts with clean bits (tx_old cleared) and records tx_new.
        broadcaster.do_register_peer(peer, 2);
        let peer_idx = broadcaster.peer_index(peer);
        assert!(!broadcaster.known_txs[&tx_old].peers.is_set(peer_idx));
        broadcaster.do_add_txs_for_connection(vec![tx_new], peer, 2);
        assert!(broadcaster.known_txs[&tx_new].peers.is_set(peer_idx));

        // Duplicate register for Session 2 (e.g. mailbox register arriving after fanout
        // already saw Session 2 from peer_table) must preserve Session 2's marks.
        broadcaster.do_register_peer(peer, 2);
        assert!(broadcaster.known_txs[&tx_new].peers.is_set(peer_idx));

        // Interleaved stale register, remove, add, and forget from Session 1 must all be
        // ignored and leave Session 2's registration and marks intact.
        broadcaster.do_register_peer(peer, 1);
        broadcaster.do_remove_peer_for_connection(peer, 1);
        broadcaster.do_add_txs_for_connection(vec![tx_old], peer, 1);
        broadcaster.do_forget_txs_for_connection(vec![tx_new], peer, 1);
        assert_eq!(broadcaster.peer_connection_ids.get(&peer), Some(&2));
        assert!(broadcaster.known_txs[&tx_new].peers.is_set(peer_idx));
        assert!(!broadcaster.known_txs[&tx_old].peers.is_set(peer_idx));

        // Teardown of Session 2 cleans up cleanly.
        broadcaster.do_remove_peer_for_connection(peer, 2);
        assert!(!broadcaster.peer_connection_ids.contains_key(&peer));
        assert!(!broadcaster.peer_indexer.contains_key(&peer));
    }

    #[tokio::test]
    async fn full_body_fanout_caps_packet_weight_and_falls_back_to_hash_announcement() {
        use ethrex_common::types::EIP1559Transaction;

        let mut broadcaster = broadcaster();
        let peer = H256::from_low_u64_be(0x88);
        let peer_idx = broadcaster.peer_index(peer);

        // 8 ordinary transactions of 100 KiB each (~800 KiB total > 512 KiB receiver limit).
        let txs: Vec<Transaction> = (0..8u64)
            .map(|nonce| {
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    nonce,
                    data: bytes::Bytes::from(vec![0xcd; 100 * 1024]),
                    ..Default::default()
                })
            })
            .collect();
        let entries: Vec<BroadcastTxEntry<'_>> = txs
            .iter()
            .map(|tx| BroadcastTxEntry {
                view: BroadcastTxView::from_tx(tx),
                estimated_bytes: estimated_tx_bytes(tx),
                is_privileged: false,
            })
            .collect();
        let entry_refs: Vec<&BroadcastTxEntry<'_>> = entries.iter().collect();

        let (full_txs, full_hashes, overflow) =
            broadcaster.partition_full_body_for_peer(&entry_refs, peer_idx);
        let full_weight: usize = full_txs.iter().map(estimated_tx_bytes).sum();
        assert!(
            full_weight <= MAX_FULL_TX_BROADCAST_BYTES,
            "full-body packet weight ({full_weight}) must stay <= {MAX_FULL_TX_BROADCAST_BYTES}"
        );
        assert_eq!(full_txs.len(), 2);
        assert_eq!(full_hashes.len(), 2);
        assert_eq!(
            overflow.len(),
            6,
            "remaining 6 ordinary txs must overflow to hash announcements instead of dropping"
        );
    }

    fn entry(tx: &Transaction) -> BroadcastTxEntry<'_> {
        BroadcastTxEntry {
            view: BroadcastTxView::from_tx(tx),
            estimated_bytes: estimated_tx_bytes(tx),
            is_privileged: false,
        }
    }

    /// Puts a transaction with `nonce` in the broadcaster's pool, skipping validation, and
    /// returns it.
    fn pool_tx(broadcaster: &TxBroadcaster, nonce: u64) -> Transaction {
        use ethrex_common::types::EIP1559Transaction;
        use ethrex_crypto::NativeCrypto;

        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            ..Default::default()
        });
        let sender = ethrex_common::Address::from_low_u64_be(0x5e);
        broadcaster
            .blockchain
            .mempool
            .add_transaction(
                tx.hash(&NativeCrypto),
                sender,
                MempoolTransaction::new(tx.clone(), sender),
                None,
                None,
            )
            .expect("pooled");
        tx
    }

    /// A transaction a peer announced is sent neither in full nor by hash to that peer, and is
    /// still sent to a peer that did not announce it.
    #[tokio::test]
    async fn a_peer_that_announced_a_transaction_is_not_sent_it_back() {
        let mut broadcaster = broadcaster();
        let (announcer, other) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        broadcaster.do_register_peer(announcer, 1);
        broadcaster.do_register_peer(other, 2);
        let tx = pool_tx(&broadcaster, 0);
        let entry = entry(&tx);
        let hash = entry.view.hash;

        broadcaster.do_mark_known_txs(vec![hash], announcer, 1);

        let announcer_idx = broadcaster.peer_index(announcer);
        let (full, _, overflow) =
            broadcaster.partition_full_body_for_peer(&[&entry], announcer_idx);
        assert!(full.is_empty() && overflow.is_empty(), "no Transactions");
        assert!(
            broadcaster
                .views_to_announce(&[&entry], announcer_idx)
                .is_empty(),
            "no NewPooledTransactionHashes"
        );

        let other_idx = broadcaster.peer_index(other);
        let (full, full_hashes, _) = broadcaster.partition_full_body_for_peer(&[&entry], other_idx);
        assert_eq!((full.len(), full_hashes), (1, vec![hash]));
        let announced: Vec<H256> = broadcaster
            .views_to_announce(&[&entry], other_idx)
            .iter()
            .map(|view| view.hash)
            .collect();
        assert_eq!(announced, vec![hash]);
    }

    /// A peer announcing 4,095 hashes of transactions we do not hold, plus one we do, adds a
    /// record only for the one we hold. A transaction with a record but not in the pool yet (one
    /// a peer delivered that is still being admitted) is marked as well.
    #[tokio::test]
    async fn marks_add_no_record_for_a_transaction_outside_the_pool() {
        let mut broadcaster = broadcaster();
        let (announcer, sender) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        broadcaster.do_register_peer(announcer, 1);
        let pooled = pool_tx(&broadcaster, 0).hash(&ethrex_crypto::NativeCrypto);
        let being_admitted = H256::from_low_u64_be(0xadd);
        broadcaster.do_add_txs(vec![being_admitted], sender);

        let mut announced: Vec<H256> = (0..4095u64)
            .map(|n| H256::from_low_u64_be(0x1_0000 + n))
            .collect();
        announced.push(pooled);
        announced.push(being_admitted);
        broadcaster.do_mark_known_txs(announced, announcer, 1);

        let mut recorded: Vec<H256> = broadcaster.known_txs.keys().copied().collect();
        recorded.sort();
        let mut expected = vec![pooled, being_admitted];
        expected.sort();
        assert_eq!(recorded, expected);
        let announcer_idx = broadcaster.peer_index(announcer);
        assert!(broadcaster.known_txs[&pooled].peers.is_set(announcer_idx));
        assert!(
            broadcaster.known_txs[&being_admitted]
                .peers
                .is_set(announcer_idx)
        );

        // Nothing we hold: no record, and the peer gets no index either.
        let stranger = H256::from_low_u64_be(3);
        broadcaster.do_register_peer(stranger, 7);
        broadcaster.do_mark_known_txs(vec![H256::from_low_u64_be(0xfade)], stranger, 7);
        assert_eq!(broadcaster.known_txs.len(), 2);
        assert!(!broadcaster.peer_indexer.contains_key(&stranger));
    }

    /// Marks land only on a peer's live session. A peer the broadcaster does not track gets no
    /// index (which no teardown would free), a closed session marks nothing, and a teardown clears
    /// the marks of the session it ends.
    #[tokio::test]
    async fn marks_need_the_peers_live_session() {
        let mut broadcaster = broadcaster();
        let peer = H256::from_low_u64_be(0x33);
        let [tx_a, tx_b, tx_c] =
            [0, 1, 2].map(|nonce| pool_tx(&broadcaster, nonce).hash(&ethrex_crypto::NativeCrypto));

        broadcaster.do_mark_known_txs(vec![tx_a], peer, 1);
        assert!(broadcaster.known_txs.is_empty());
        assert!(!broadcaster.peer_indexer.contains_key(&peer));
        assert!(!broadcaster.peer_connection_ids.contains_key(&peer));

        broadcaster.do_register_peer(peer, 2);
        broadcaster.do_mark_known_txs(vec![tx_a], peer, 1);
        assert!(broadcaster.known_txs.is_empty(), "an older session");
        broadcaster.do_mark_known_txs(vec![tx_a], peer, 2);
        broadcaster.do_mark_known_txs(vec![tx_b], peer, 2);
        let peer_idx = broadcaster.peer_index(peer);
        assert!(broadcaster.known_txs[&tx_a].peers.is_set(peer_idx));
        assert!(broadcaster.known_txs[&tx_b].peers.is_set(peer_idx));

        broadcaster.do_remove_peer_for_connection(peer, 2);
        assert!(broadcaster.known_txs.values().all(|r| r.peers.is_empty()));
        broadcaster.do_mark_known_txs(vec![tx_c], peer, 2);
        assert!(
            !broadcaster.known_txs.contains_key(&tx_c),
            "a closed session"
        );
        assert!(!broadcaster.peer_indexer.contains_key(&peer));
        assert!(!broadcaster.peer_connection_ids.contains_key(&peer));

        // A reconnect marks again under its own session only.
        broadcaster.do_register_peer(peer, 3);
        broadcaster.do_mark_known_txs(vec![tx_c], peer, 2);
        assert!(!broadcaster.known_txs.contains_key(&tx_c));
        broadcaster.do_mark_known_txs(vec![tx_c], peer, 3);
        let peer_idx = broadcaster.peer_index(peer);
        assert!(broadcaster.known_txs[&tx_c].peers.is_set(peer_idx));
        assert!(!broadcaster.known_txs[&tx_a].peers.is_set(peer_idx));
    }

    /// Marking a transaction the broadcaster already has a record of keeps the record's prune
    /// time, so a peer announcing it again and again does not keep the record alive.
    #[tokio::test]
    async fn marks_keep_the_records_prune_time() {
        let mut broadcaster = broadcaster();
        let (sender, announcer) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let tx = H256::from_low_u64_be(0x99);
        broadcaster.do_add_txs(vec![tx], sender);
        let earlier = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("an instant a minute ago");
        broadcaster
            .known_txs
            .get_mut(&tx)
            .expect("record")
            .last_sent = earlier;

        broadcaster.do_register_peer(announcer, 1);
        broadcaster.do_mark_known_txs(vec![tx], announcer, 1);

        let announcer_idx = broadcaster.peer_index(announcer);
        assert!(broadcaster.known_txs[&tx].peers.is_set(announcer_idx));
        assert_eq!(broadcaster.known_txs[&tx].last_sent, earlier);
    }

    /// Whether `peer` is marked on `tx`.
    fn marked(broadcaster: &TxBroadcaster, peer: H256, tx: H256) -> bool {
        broadcaster
            .peer_indexer
            .get(&peer)
            .is_some_and(|&peer_idx| {
                broadcaster
                    .known_txs
                    .get(&tx)
                    .is_some_and(|record| record.peers.is_set(peer_idx))
            })
    }

    /// Whether the broadcaster holds nothing for deliveries.
    fn holds_no_delivery(broadcaster: &TxBroadcaster) -> bool {
        broadcaster.pending_deliveries.is_empty() && broadcaster.delivery_marks.is_empty()
    }

    /// A delivery that ends after its deliverer and the transaction's announcer reconnected
    /// leaves the marks of their new sessions alone.
    #[tokio::test]
    async fn a_delivery_ending_after_a_reconnect_keeps_the_new_sessions_marks() {
        let mut broadcaster = broadcaster();
        let (deliverer, announcer) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let tx = H256::from_low_u64_be(0x99);
        broadcaster.do_register_peer(deliverer, 1);
        broadcaster.do_register_peer(announcer, 2);
        broadcaster.do_mark_pending_delivery(
            1,
            deliverer,
            1,
            vec![tx],
            vec![(announcer, vec![tx])],
        );
        assert!(marked(&broadcaster, deliverer, tx) && marked(&broadcaster, announcer, tx));

        // Both reconnect. The deliverer delivers `tx` again and the announcer announces it.
        broadcaster.do_remove_peer_for_connection(deliverer, 1);
        broadcaster.do_remove_peer_for_connection(announcer, 2);
        broadcaster.do_register_peer(deliverer, 3);
        broadcaster.do_register_peer(announcer, 4);
        broadcaster.do_mark_pending_delivery(2, deliverer, 3, vec![tx], Vec::new());
        broadcaster.do_mark_known_txs(vec![tx], announcer, 4);

        broadcaster.do_finish_pending_delivery(1, vec![tx]);
        assert!(
            marked(&broadcaster, deliverer, tx),
            "the deliverer's new session"
        );
        assert!(
            marked(&broadcaster, announcer, tx),
            "the announcer's new session"
        );

        // The new delivery clears what it set when the pool turns the transaction away.
        broadcaster.do_finish_pending_delivery(2, vec![tx]);
        assert!(!marked(&broadcaster, deliverer, tx));
        assert!(marked(&broadcaster, announcer, tx));
        assert!(holds_no_delivery(&broadcaster));
    }

    /// Two deliveries of a transaction from the same session, both announced by another peer:
    /// the first to end while the transaction is not in the pool keeps the marks the second
    /// still holds, and the second clears them and drops the record.
    #[tokio::test]
    async fn a_delivery_end_keeps_the_marks_another_pending_delivery_holds() {
        let mut broadcaster = broadcaster();
        let (deliverer, announcer) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let tx = H256::from_low_u64_be(0x99);
        broadcaster.do_register_peer(deliverer, 1);
        broadcaster.do_register_peer(announcer, 2);
        for delivery_id in [1, 2] {
            broadcaster.do_mark_pending_delivery(
                delivery_id,
                deliverer,
                1,
                vec![tx],
                vec![(announcer, vec![tx])],
            );
        }

        broadcaster.do_finish_pending_delivery(1, vec![tx]);
        assert!(marked(&broadcaster, deliverer, tx));
        assert!(marked(&broadcaster, announcer, tx));

        broadcaster.do_finish_pending_delivery(2, vec![tx]);
        assert!(!broadcaster.known_txs.contains_key(&tx));
        assert!(holds_no_delivery(&broadcaster));
    }

    /// Two deliveries of a transaction: the first ends with it in the pool, and the second,
    /// which read the pool before the transaction got there, ends after. The marks stay.
    #[tokio::test]
    async fn a_mark_stays_once_a_delivery_saw_its_transaction_admitted() {
        let mut broadcaster = broadcaster();
        let (deliverer, announcer) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let tx = H256::from_low_u64_be(0x99);
        broadcaster.do_register_peer(deliverer, 1);
        broadcaster.do_register_peer(announcer, 2);
        for delivery_id in [1, 2] {
            broadcaster.do_mark_pending_delivery(
                delivery_id,
                deliverer,
                1,
                vec![tx],
                vec![(announcer, vec![tx])],
            );
        }

        broadcaster.do_finish_pending_delivery(1, Vec::new());
        broadcaster.do_finish_pending_delivery(2, vec![tx]);

        assert!(marked(&broadcaster, deliverer, tx));
        assert!(marked(&broadcaster, announcer, tx));
        assert!(holds_no_delivery(&broadcaster));
    }

    /// Marks set before a delivery (a transaction we sent the deliverer, one the announcer
    /// announced) stay when the pool turns the delivered transaction away. A transaction of the
    /// same delivery no peer was marked on loses the marks the delivery set.
    #[tokio::test]
    async fn a_delivery_end_keeps_the_marks_set_before_it() {
        let mut broadcaster = broadcaster();
        let (deliverer, announcer) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let (known, fresh) = (H256::from_low_u64_be(0x99), H256::from_low_u64_be(0x9a));
        broadcaster.do_register_peer(deliverer, 1);
        broadcaster.do_register_peer(announcer, 2);
        broadcaster.do_add_txs_for_connection(vec![known], deliverer, 1);
        broadcaster.do_mark_known_txs(vec![known], announcer, 2);

        broadcaster.do_mark_pending_delivery(
            1,
            deliverer,
            1,
            vec![known, fresh],
            vec![(announcer, vec![known, fresh])],
        );
        broadcaster.do_finish_pending_delivery(1, vec![known, fresh]);

        assert!(marked(&broadcaster, deliverer, known));
        assert!(marked(&broadcaster, announcer, known));
        assert!(!broadcaster.known_txs.contains_key(&fresh));
        assert!(holds_no_delivery(&broadcaster));
    }

    /// The broadcaster lets go of a delivery once it ends, whether the pool admitted its
    /// transactions or not, and an end it does not know of (repeated, or of a delivery that held
    /// nothing) changes nothing.
    #[tokio::test]
    async fn a_delivery_end_leaves_nothing_pending() {
        let mut broadcaster = broadcaster();
        let (deliverer, announcer) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let (kept, rejected) = (H256::from_low_u64_be(0x99), H256::from_low_u64_be(0x9a));
        broadcaster.do_register_peer(deliverer, 1);
        broadcaster.do_register_peer(announcer, 2);
        broadcaster.do_mark_pending_delivery(
            1,
            deliverer,
            1,
            vec![kept],
            vec![(announcer, vec![kept])],
        );
        broadcaster.do_mark_pending_delivery(
            2,
            deliverer,
            1,
            vec![rejected],
            vec![(announcer, vec![rejected])],
        );
        assert_eq!(broadcaster.pending_deliveries.len(), 2);
        assert_eq!(broadcaster.delivery_marks.len(), 4);

        broadcaster.do_finish_pending_delivery(1, Vec::new());
        broadcaster.do_finish_pending_delivery(2, vec![rejected]);

        assert!(holds_no_delivery(&broadcaster));
        assert!(marked(&broadcaster, deliverer, kept) && marked(&broadcaster, announcer, kept));
        assert!(!broadcaster.known_txs.contains_key(&rejected));

        broadcaster.do_finish_pending_delivery(1, vec![kept]);
        broadcaster.do_finish_pending_delivery(7, vec![kept]);
        assert!(marked(&broadcaster, deliverer, kept) && marked(&broadcaster, announcer, kept));
    }

    /// A batch from a session the deliverer has since replaced marks no one, also when the
    /// mempool lists the deliverer among the transaction's announcers: that would mark its newer
    /// session.
    #[tokio::test]
    async fn a_stale_delivery_marks_not_the_deliverers_newer_session() {
        let mut broadcaster = broadcaster();
        let deliverer = H256::from_low_u64_be(1);
        let tx = pool_tx(&broadcaster, 0).hash(&ethrex_crypto::NativeCrypto);
        broadcaster.do_register_peer(deliverer, 2);

        broadcaster.do_mark_pending_delivery(
            1,
            deliverer,
            1,
            vec![tx],
            vec![(deliverer, vec![tx])],
        );

        assert!(!marked(&broadcaster, deliverer, tx));
        assert!(holds_no_delivery(&broadcaster));
    }
}
