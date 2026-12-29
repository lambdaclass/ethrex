use crate::rlpx::connection::server::{send, send_disconnect_message};
use crate::rlpx::eth::status::{StatusMessage69, StatusMessage71};
use crate::rlpx::l2::messages::{BatchSealed, L2Message, NewBlock};
use crate::rlpx::p2p::DisconnectReason;
use crate::rlpx::{connection::server::Established, error::PeerConnectionError, message::Message};
use bytes::Bytes;
use ethereum_types::Address;
use ethereum_types::Signature;
use ethrex_blockchain::Blockchain;
use ethrex_common::H256;
use ethrex_common::types::Block;
use ethrex_common::types::batch::{Batch, MAX_BLOCKS_PER_BATCH};
use ethrex_common::types::validate_block_body;
use ethrex_crypto::{Crypto as _, NativeCrypto};
use ethrex_l2_common::sequencer_state::{SequencerState, TrustedSequencer};
use ethrex_storage::{Store, error::StoreError};
use ethrex_storage_rollup::StoreRollup;
use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use tracing::{debug, error, info, warn};

use super::block_importer::{BlockRejection, L2BlockImporter, store_metadata};
use super::messages::{
    ChainIdentity, batch_hash, batch_signing_preimage, new_block_hash, new_block_signing_preimage,
};
use super::signed_queue::{Admission, SignedQueue};
use super::signer::L2P2pSigner;
use super::{PERIODIC_BATCH_BROADCAST_INTERVAL, PERIODIC_BLOCK_BROADCAST_INTERVAL};

/// Batches carry their blobs, so a peer catching up on them is sent at most this many per
/// broadcast tick, to bound what it can hold in its outbound queue.
const MAX_BATCHES_PER_BROADCAST: usize = 16;

/// Bounds the blocks looked up per broadcast tick, including the ones that can't be sent.
const MAX_BLOCKS_PER_BROADCAST: usize = 512;

/// How long a peer that sends blocks faster than we import them is held back for the next import
/// to finish.
const QUEUE_ROOM_TIMEOUT: Duration = Duration::from_secs(10);

/// How many different signers of dropped messages a connection keeps. A peer only sends what the
/// sequencer that it trusts signed, so there aren't many unless it misbehaves.
const MAX_MISSED_SIGNERS: usize = 16;

#[derive(Debug, Clone)]
pub struct L2ConnectedState {
    pub latest_block_sent: u64,
    // The hash at the broadcast cursor, including blocks skipped for lack
    // of a trusted signature. A new leader may replace them at equal height.
    broadcast_head: Option<BroadcastHead>,
    pub latest_batch_sent: u64,
    pub batch_queue: BatchQueue,
    pub store_rollup: StoreRollup,
    pub signer: Arc<dyn L2P2pSigner>,
    pub chain: ChainIdentity,
    pub next_block_broadcast: Instant,
    pub next_batch_broadcast: Instant,
    pub block_importer: L2BlockImporter,
    /// The last block that the peer counts as sent, as far as we know. It only sends the ones
    /// after it on this connection. See [`Self::advance_peer_sent_head`].
    peer_sent_head: u64,
    /// The block without a body that this connection was opened to get, if there was any: the peer
    /// was told that our head is the one before.
    requested_block: Option<IncompleteBlock>,
    missed: MissedMessages,
    /// How many times each queue had been cleared when this connection was opened. If any has been
    /// since then, what it had is missed too, whichever connection it came from.
    times_cleared: TimesCleared,
}

/// How many times the queues of batches and of blocks were cleared.
type TimesCleared = (u64, u64);

/// The blocks and batches that the peer won't send on this connection and could be accepted: the
/// ones that were dropped, which it counts as sent, and the ones it thinks we have. Only a new
/// connection gets them.
#[derive(Debug, Clone, Default)]
struct MissedMessages(Arc<Mutex<MissedInner>>);

#[derive(Debug, Default)]
struct MissedInner {
    /// Whoever is trusted could have signed some of them: they were dropped because the node was
    /// syncing or sequencing, the peer didn't send them, or [`MAX_MISSED_SIGNERS`] wasn't enough.
    by_anyone: bool,
    /// Who signed the ones dropped because their signer wasn't trusted.
    untrusted_signers: HashSet<Address>,
    /// What the batch queue was waiting for when there was no room in it for some of them, if they
    /// still don't fit.
    without_room: Option<BatchGap>,
}

impl MissedMessages {
    fn by_anyone(&self) {
        self.inner().by_anyone = true;
    }

    fn signed_by(&self, untrusted: Address) {
        let mut inner = self.inner();
        if inner.untrusted_signers.len() < MAX_MISSED_SIGNERS {
            inner.untrusted_signers.insert(untrusted);
        } else if !inner.untrusted_signers.contains(&untrusted) {
            inner.by_anyone = true;
        }
    }

    /// A block signed by `signer` was dropped because the importer rejected it. The reason has to
    /// be the importer's: by now it may take the blocks of the same signer again.
    fn rejected(&self, rejection: BlockRejection, signer: Address) {
        match rejection {
            BlockRejection::Sequencing => self.by_anyone(),
            BlockRejection::UntrustedSigner => self.signed_by(signer),
        }
    }

    /// Takes note that batches were sealed up to `last_batch`, which leaves room in the queue for
    /// the ones that didn't fit before. Returns whether there are any.
    fn sealed_up_to(&self, last_batch: Option<u64>) -> bool {
        let mut inner = self.inner();
        let fit_now = inner
            .without_room
            .take_if(|gap| gap.last_batch != last_batch)
            .is_some();
        inner.by_anyone |= fit_now;
        fit_now
    }

    /// Whether there are any for a node that accepts what `trusted` signs.
    fn any(&self, trusted: Address) -> bool {
        let inner = self.inner();
        inner.by_anyone || inner.untrusted_signers.contains(&trusted)
    }

    fn inner(&self) -> MutexGuard<'_, MissedInner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Clone, Copy)]
struct BroadcastHead {
    hash: H256,
    // None until we catch up to a peer that advertised a higher head.
    epoch: Option<u64>,
}

impl BroadcastHead {
    fn replaced(
        &mut self,
        epoch: u64,
        below_cursor: bool,
        canonical: impl FnOnce() -> Result<Option<H256>, StoreError>,
    ) -> Result<bool, StoreError> {
        if self.epoch == Some(epoch) || (self.epoch.is_none() && below_cursor) {
            return Ok(false);
        }
        if canonical()? != Some(self.hash) {
            return Ok(true);
        }
        self.epoch = Some(epoch);
        Ok(false)
    }
}

impl L2ConnectedState {
    #[allow(clippy::arithmetic_side_effects)]
    pub fn new(ctxt: &P2PBasedContext) -> Self {
        Self {
            latest_block_sent: 0,
            broadcast_head: None,
            batch_queue: ctxt.batch_queue.clone(),
            latest_batch_sent: 0,
            store_rollup: ctxt.store_rollup.clone(),
            signer: ctxt.signer.clone(),
            chain: ctxt.chain,
            next_block_broadcast: Instant::now() + PERIODIC_BLOCK_BROADCAST_INTERVAL,
            next_batch_broadcast: Instant::now() + PERIODIC_BATCH_BROADCAST_INTERVAL,
            block_importer: ctxt.block_importer.clone(),
            peer_sent_head: 0,
            requested_block: None,
            missed: MissedMessages::default(),
            times_cleared: times_cleared(&ctxt.batch_queue, &ctxt.block_importer),
        }
    }

    pub fn sequencer_state(&self) -> &SequencerState {
        self.block_importer.sequencer_state()
    }

    pub fn trusted_sequencer(&self) -> &TrustedSequencer {
        self.block_importer.trusted_sequencer()
    }

    /// Whether this connection missed blocks or batches that the node would accept now: the
    /// leader is trusted again after an L1 outage, a new leader's came before L1 was checked, the
    /// node just started to follow it, maybe after dropping what it had queued to sequence, or a
    /// block that the peer thinks we have has no body.
    pub fn has_missed_messages(&self, is_synced: bool) -> bool {
        let times_cleared = times_cleared(&self.batch_queue, &self.block_importer);
        is_synced
            && !is_sequencing(self)
            && self.trusted_sequencer().address().is_some_and(|trusted| {
                times_cleared != self.times_cleared || self.missed.any(trusted)
            })
    }

    /// Takes note of a message from the peer. It starts after the head it was told we have, sends
    /// the blocks in order, and each batch after its blocks, so it won't send the ones up to here
    /// again, even if this message is dropped.
    ///
    /// It also relays messages of others, which can be ahead of the blocks it still has to send.
    /// They count too, because nothing tells them apart. The most it can cause is that the
    /// connection starts over, once, for a block that was about to come.
    fn advance_peer_sent_head(&mut self, msg: &L2Message) {
        let last_block = match msg {
            L2Message::NewBlock(msg) => msg.block.header.number,
            L2Message::BatchSealed(msg) => msg.batch().last_block,
        };
        self.peer_sent_head = self.peer_sent_head.max(last_block);
    }

    /// Whether only a new connection can get this block. If this one was opened to get it, another
    /// one wouldn't change anything: the peer may not have it either.
    fn has_to_start_over_for(&self, block: IncompleteBlock) -> bool {
        block.number <= self.peer_sent_head && self.requested_block != Some(block)
    }
}

/// The batches waiting for their blocks or for the previous batches.
#[derive(Debug, Clone, Default)]
pub struct BatchQueue {
    queue: Arc<Mutex<SignedQueue<BatchSealed>>>,
    /// Held while sealing queued batches, which every connection does.
    pub(crate) sealing: Arc<tokio::sync::Mutex<()>>,
    /// What the queue was waiting for the last time that a connection started over because it was
    /// full. It outlives the connection, for the next ones not to do the same.
    started_over_for: Arc<Mutex<Option<BatchGap>>>,
}

impl BatchQueue {
    pub fn lock(&self) -> MutexGuard<'_, SignedQueue<BatchSealed>> {
        // Only held for map operations, which leave it consistent even if one panics.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a batch with this number, signed by the trusted sequencer, is queued.
    pub fn is_queued(&self, number: u64, trusted_sequencer: &TrustedSequencer) -> bool {
        self.lock()
            .get(number)
            .is_some_and(|(_, signer)| trusted_sequencer.address() == Some(signer))
    }

    /// Whether a connection has to start over because the queue is full while it waits for `gap`,
    /// which it only does once: if that didn't fill the gap, doing it again wouldn't either.
    fn start_over_for(&self, gap: BatchGap) -> bool {
        self.started_over_for
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(gap)
            != Some(gap)
    }
}

fn times_cleared(batch_queue: &BatchQueue, block_importer: &L2BlockImporter) -> TimesCleared {
    let batches = batch_queue.lock().times_cleared();
    (batches, block_importer.times_cleared())
}

/// What the queued batches wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BatchGap {
    /// A new leader signs the batches again, and the ones queued of the former one are dropped.
    leader: Option<Address>,
    /// The last sealed batch. The queue has room for others each time that it changes.
    last_batch: Option<u64>,
    /// The first block of the next batch that isn't stored with its body, which can be one that the
    /// chain doesn't have yet. `None` if the next batch isn't queued.
    block: Option<IncompleteBlock>,
}

async fn batch_gap(
    storage: &Store,
    l2_state: &L2ConnectedState,
) -> Result<BatchGap, PeerConnectionError> {
    let last_batch = l2_state.store_rollup.get_batch_number().await?;
    let next_blocks = last_batch
        .and_then(|last_batch| last_batch.checked_add(1))
        .and_then(|next_batch| {
            let queue = l2_state.batch_queue.lock();
            let (msg, _) = queue.get(next_batch)?;
            Some(msg.batch().first_block..=msg.batch().last_block)
        });
    let block = match next_blocks {
        Some(blocks) => find_incomplete_block(storage, blocks).await?,
        None => None,
    };
    Ok(BatchGap {
        leader: l2_state.trusted_sequencer().address(),
        last_batch,
        block,
    })
}

#[derive(Debug, Clone)]
pub struct P2PBasedContext {
    pub store_rollup: StoreRollup,
    pub signer: Arc<dyn L2P2pSigner>,
    pub chain: ChainIdentity,
    /// Shared by every connection of the node, which hand it the blocks they receive.
    pub block_importer: L2BlockImporter,
    /// Shared by every connection of the node, so its limits are the node's.
    pub batch_queue: BatchQueue,
}

#[derive(Debug, Clone)]
pub enum L2ConnState {
    Unsupported,
    Disconnected(P2PBasedContext),
    Connected(L2ConnectedState),
}

fn broadcast_message(state: &Established, msg: Message) -> Result<(), PeerConnectionError> {
    match msg {
        l2_msg @ Message::L2(_) => broadcast_l2_message(state, l2_msg),
        msg => {
            error!(
                peer=%state.node,
                message=%msg,
                "Broadcasting for this message is not supported"
            );
            let error_message = format!("Broadcasting for msg: {msg} is not supported");
            Err(PeerConnectionError::BroadcastError(error_message))
        }
    }
}

#[derive(Debug, Clone)]
pub enum L2Cast {
    BlockBroadcast,
    BatchBroadcast,
}

impl L2ConnState {
    pub(crate) fn is_supported(&self) -> bool {
        match self {
            Self::Unsupported => false,
            Self::Disconnected(_) | Self::Connected(_) => true,
        }
    }

    pub(crate) fn connection_state_mut(
        &mut self,
    ) -> Result<&mut L2ConnectedState, PeerConnectionError> {
        match self {
            Self::Unsupported => Err(PeerConnectionError::IncompatibleProtocol),
            Self::Disconnected(_) => Err(PeerConnectionError::L2CapabilityNotNegotiated),
            Self::Connected(conn_state) => Ok(conn_state),
        }
    }
    pub(crate) fn connection_state(&self) -> Result<&L2ConnectedState, PeerConnectionError> {
        match self {
            Self::Unsupported => Err(PeerConnectionError::IncompatibleProtocol),
            Self::Disconnected(_) => Err(PeerConnectionError::L2CapabilityNotNegotiated),
            Self::Connected(conn_state) => Ok(conn_state),
        }
    }

    pub(crate) fn set_established(&mut self) -> Result<(), PeerConnectionError> {
        match self {
            Self::Unsupported => Err(PeerConnectionError::IncompatibleProtocol),
            Self::Disconnected(ctxt) => {
                *self = L2ConnState::Connected(L2ConnectedState::new(ctxt));
                Ok(())
            }
            Self::Connected(_) => Ok(()),
        }
    }

    /// Makes our eth `Status` advertise the last block before the first one without a body, if
    /// there is any, for the peer to send the blocks from there on. See [`Self::set_peer_head`].
    pub(crate) async fn advertise_complete_head(
        &mut self,
        storage: &Store,
        mut status: Message,
    ) -> Result<Message, PeerConnectionError> {
        let Self::Connected(state) = self else {
            return Ok(status);
        };
        let (head, incomplete) = complete_head(storage, &state.store_rollup).await?;
        let Some(head_hash) = storage.get_canonical_block_hash_sync(head)? else {
            return Err(PeerConnectionError::NotFound(format!("Block {head}")));
        };
        let (earliest_block, latest_block, latest_block_hash) = match &mut status {
            Message::Status68(msg) => {
                msg.block_hash = head_hash;
                state.peer_sent_head = head;
                state.requested_block = incomplete;
                return Ok(status);
            }
            Message::Status69(StatusMessage69(data)) | Message::Status71(StatusMessage71(data)) => {
                (
                    &mut data.earliest_block,
                    &mut data.latest_block,
                    &mut data.latest_block_hash,
                )
            }
            Message::Status70(msg) => (
                &mut msg.earliest_block,
                &mut msg.latest_block,
                &mut msg.latest_block_hash,
            ),
            _ => return Ok(status),
        };
        *earliest_block = head.min(*earliest_block);
        *latest_block = head;
        *latest_block_hash = head_hash;
        state.peer_sent_head = head;
        state.requested_block = incomplete;
        Ok(status)
    }

    /// Starts broadcasting blocks from the head the peer advertised in its eth `Status`, instead
    /// of from genesis, so a reconnect doesn't re-send the whole chain.
    ///
    /// Batches still start from the first one: the peer's head says nothing about which batches
    /// it has sealed, and a batch it misses can never be sealed afterwards.
    pub(crate) fn set_peer_head(&mut self, storage: &Store, status: &Message) {
        let Self::Connected(state) = self else {
            return;
        };
        let (number, hash) = match status {
            Message::Status68(msg) => (None, msg.block_hash),
            Message::Status69(msg) => (Some(msg.0.latest_block), msg.0.latest_block_hash),
            Message::Status70(msg) => (Some(msg.latest_block), msg.latest_block_hash),
            Message::Status71(msg) => (Some(msg.0.latest_block), msg.0.latest_block_hash),
            _ => return,
        };
        let epoch = storage.fcu_epoch();
        state.latest_block_sent = peer_head_on_local_chain(storage, number, hash)
            .inspect_err(|err| {
                warn!("Could not look up the peer's head, broadcasting blocks from genesis: {err}")
            })
            .ok()
            .flatten()
            .unwrap_or(0);
        let caught_up = storage
            .get_latest_block_number()
            .is_ok_and(|n| n >= state.latest_block_sent);
        state.broadcast_head = (state.latest_block_sent != 0).then_some(BroadcastHead {
            hash,
            epoch: caught_up.then_some(epoch),
        });
    }
}

/// The number of the peer's head block, if the peer already has every block up to it that we
/// could send: the head is on our canonical chain, or ahead of our own head. `number` is `None`
/// for eth/68 peers, which only advertise the head's hash.
pub fn peer_head_on_local_chain(
    storage: &Store,
    number: Option<u64>,
    hash: H256,
) -> Result<Option<u64>, StoreError> {
    let number = match number {
        Some(number) if number > storage.get_latest_block_number()? => return Ok(Some(number)),
        Some(number) => number,
        None => match storage.get_block_header_by_hash(hash)? {
            Some(header) => header.number,
            None => return Ok(None),
        },
    };
    Ok((storage.get_canonical_block_hash_sync(number)? == Some(hash)).then_some(number))
}

/// The local head, or the first block that the next batch needs and isn't stored with its body, and
/// the number of the one before. The blocks of a batch are checked before it is sealed, so not
/// again here.
async fn complete_head(
    storage: &Store,
    store_rollup: &StoreRollup,
) -> Result<(u64, Option<IncompleteBlock>), PeerConnectionError> {
    let head = storage.get_latest_block_number()?;
    let last_sealed_block = match store_rollup.get_batch_number().await? {
        Some(batch) => store_rollup.get_block_numbers_by_batch(batch).await?,
        None => None,
    }
    .and_then(|blocks| blocks.last().copied());
    let Some(last_sealed_block) = last_sealed_block else {
        return Ok((head, None));
    };
    let last_block = head.min(last_sealed_block.saturating_add(MAX_BLOCKS_PER_BATCH));
    let unsealed_blocks = last_sealed_block.saturating_add(1)..=last_block;
    let incomplete = find_incomplete_block(storage, unsealed_blocks).await?;
    let complete_head = incomplete.map_or(head, |block| block.number.saturating_sub(1));
    Ok((complete_head, incomplete))
}

/// Whether there's room to queue more catch-up messages for this peer. `send` drops a peer whose
/// outbound queue is full, so catching up a peer that is far behind must leave room for the rest
/// of its traffic. Whatever isn't sent now goes out on a later tick.
fn has_outbound_headroom(established: &Established) -> bool {
    established.outbound_tx.capacity() >= established.outbound_tx.max_capacity() / 2
}

pub fn validate_signature(trusted_sequencer: &TrustedSequencer, recovered: Address) -> bool {
    trusted_sequencer
        .address()
        .is_some_and(|expected| expected != Address::zero() && recovered == expected)
}

/// Whether the node is sequencing, or about to. Either way it takes nothing from peers.
fn is_sequencing(l2_state: &L2ConnectedState) -> bool {
    !l2_state.sequencer_state().accepts_peer_work()
}

fn recover_signer(signature: &Signature, digest: H256) -> Option<Address> {
    NativeCrypto
        .recover_signer(&signature.to_fixed_bytes(), &digest.to_fixed_bytes())
        .ok()
}

pub(crate) async fn handle_based_capability_message(
    established: &mut Established,
    msg: L2Message,
) -> Result<(), PeerConnectionError> {
    let is_synced = established.blockchain.is_synced();
    let l2_state = established.l2_state.connection_state_mut()?;
    l2_state.advance_peer_sent_head(&msg);
    let result = match msg {
        L2Message::BatchSealed(ref batch_sealed_msg) => {
            handle_batch_sealed(&established.storage, is_synced, l2_state, batch_sealed_msg).await
        }
        L2Message::NewBlock(ref new_block_msg) => {
            handle_new_block(&established.storage, is_synced, l2_state, new_block_msg).await
        }
    };
    if let Err(PeerConnectionError::L2QueueFull) = result {
        // The peer won't send this message again on this connection. A new one starts over from
        // our head and the first batch.
        debug!(peer=%established.node, "No room for the next L2 message, disconnecting");
        return Err(disconnect_to_start_over(established).await);
    }
    if result? {
        broadcast_message(established, msg.into())?;
    }
    Ok(())
}

/// Closes the connection if it has missed blocks or batches that the node would accept now. The
/// peer won't send them again on this one.
async fn start_over_if_messages_were_missed(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    let is_synced = established.blockchain.is_synced();
    let l2_state = established.l2_state.connection_state()?;
    if !l2_state.has_missed_messages(is_synced) {
        return Ok(());
    }
    info!(
        peer=%established.node,
        "Disconnecting to get the L2 messages that were dropped before"
    );
    Err(disconnect_to_start_over(established).await)
}

/// A new connection starts over from our head and the first batch.
async fn disconnect_to_start_over(established: &mut Established) -> PeerConnectionError {
    let reason = DisconnectReason::DisconnectRequested;
    send_disconnect_message(established, Some(reason)).await;
    PeerConnectionError::DisconnectSent(reason)
}

/// Returns whether `msg` must be re-broadcast. Waits for an import if the queue is full, so the
/// peer can't send blocks faster than they are imported.
pub async fn handle_new_block(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &NewBlock,
) -> Result<bool, PeerConnectionError> {
    let Some(signer) = new_block_signer(storage, is_synced, l2_state, msg).await? else {
        return Ok(false);
    };
    if is_canonical(storage, msg)?
        && let Some(must_broadcast) =
            complete_canonical_block(storage, l2_state, msg, signer).await?
    {
        return Ok(must_broadcast);
    }
    let importer = &l2_state.block_importer;
    let queue_when_it_fits = async {
        loop {
            let room_freed = importer.room_freed();
            let head = storage.get_latest_block_number()?;
            match importer.submit(head, msg.clone(), signer) {
                Ok(Admission::Queued) => return Ok(true),
                Ok(Admission::Refused) => return Ok(false),
                Ok(Admission::NoRoom) => room_freed.await,
                Err(rejection) => {
                    l2_state.missed.rejected(rejection, signer);
                    return Ok(false);
                }
            }
        }
    };
    timeout(QUEUE_ROOM_TIMEOUT, queue_when_it_fits)
        .await
        .unwrap_or(Err(PeerConnectionError::L2QueueFull))
}

fn is_canonical(storage: &Store, msg: &NewBlock) -> Result<bool, StoreError> {
    let canonical_hash = storage.get_canonical_block_hash_sync(msg.block.header.number)?;
    Ok(canonical_hash == Some(msg.block.hash()))
}

/// Stores the body of a canonical block that was stored without it. The importer doesn't take
/// it: it isn't after the head.
///
/// Returns whether `msg` must be re-broadcast, or `None` if the block isn't canonical any more: the
/// importer takes it then, if it comes after the head.
async fn complete_canonical_block(
    storage: &Store,
    l2_state: &L2ConnectedState,
    msg: &NewBlock,
    signer: Address,
) -> Result<Option<bool>, PeerConnectionError> {
    let Some(_peer_work) = l2_state.sequencer_state().begin_peer_work() else {
        l2_state.missed.by_anyone();
        return Ok(Some(false));
    };
    let Some(_publication) = l2_state.trusted_sequencer().begin_publication(signer) else {
        l2_state.missed.signed_by(signer);
        return Ok(Some(false));
    };
    // All of it is stored by the hash of the block, so it changes nothing of the one that can have
    // replaced it meanwhile.
    store_metadata(&l2_state.store_rollup, msg).await?;
    storage.add_block(Block::clone(&msg.block)).await?;
    Ok(is_canonical(storage, msg)?.then_some(true))
}

/// A canonical block that isn't stored with its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IncompleteBlock {
    number: u64,
    /// `None` if the canonical chain doesn't have a block with this number.
    hash: Option<H256>,
}

/// Returns `None` if the canonical block with this number is stored with its body.
fn incomplete_block(storage: &Store, number: u64) -> Result<Option<IncompleteBlock>, StoreError> {
    let hash = storage.get_canonical_block_hash_sync(number)?;
    if let Some(hash) = hash
        && storage.get_block_header_by_hash(hash)?.is_some()
        && storage.has_block_body_sync(hash)?
    {
        return Ok(None);
    }
    Ok(Some(IncompleteBlock { number, hash }))
}

/// The first of these canonical blocks that isn't stored with its body, if there is any.
fn first_incomplete_block(
    storage: &Store,
    numbers: RangeInclusive<u64>,
) -> Result<Option<IncompleteBlock>, StoreError> {
    for number in numbers {
        let incomplete = incomplete_block(storage, number)?;
        if incomplete.is_some() {
            return Ok(incomplete);
        }
    }
    Ok(None)
}

/// Same as [`first_incomplete_block`], off the async runtime: there can be many to look up.
async fn find_incomplete_block(
    storage: &Store,
    numbers: RangeInclusive<u64>,
) -> Result<Option<IncompleteBlock>, PeerConnectionError> {
    let storage = storage.clone();
    let incomplete = tokio::task::spawn_blocking(move || first_incomplete_block(&storage, numbers))
        .await
        .map_err(|e| {
            PeerConnectionError::InternalError(format!("Block lookup task failed: {e}"))
        })??;
    Ok(incomplete)
}

/// Returns whether `msg` must be re-broadcast.
pub async fn handle_batch_sealed(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &BatchSealed,
) -> Result<bool, PeerConnectionError> {
    let signer = batch_sealed_signer(storage, is_synced, l2_state, msg).await?;
    // Frees the room of the batches that can be sealed by now. Unlike blocks, a batch can't wait
    // for more: the blocks it needs may come next on this same connection.
    process_batches_on_queue(storage, l2_state).await?;
    let Some(signer) = signer else {
        return Ok(false);
    };
    let latest_batch = l2_state
        .store_rollup
        .get_batch_number()
        .await?
        .unwrap_or_default();
    let admission = {
        let mut queue = l2_state.batch_queue.lock();
        // The node may have started sequencing since the batch was checked. If it does from here on,
        // the queue is cleared, which tells every connection that it missed what was there.
        if is_sequencing(l2_state) {
            l2_state.missed.by_anyone();
            return Ok(false);
        }
        // The leader may have changed too. With the queue locked, no batch of a new one can make room
        // for this.
        if !validate_signature(l2_state.trusted_sequencer(), signer) {
            l2_state.missed.signed_by(signer);
            return Ok(false);
        }
        queue.insert(latest_batch, msg.clone(), signer)
    };
    match admission {
        Admission::Queued => {}
        Admission::Refused => return Ok(false),
        Admission::NoRoom => {
            let gap = batch_gap(storage, l2_state).await?;
            if l2_state.batch_queue.start_over_for(gap) {
                return Err(PeerConnectionError::L2QueueFull);
            }
            debug!(
                "No room for batch {}, and a new connection wouldn't make any: {gap:?}",
                msg.batch().number
            );
            l2_state.missed.inner().without_room = Some(gap);
            return Ok(false);
        }
    }
    process_batches_on_queue(storage, l2_state).await?;
    Ok(true)
}

pub(crate) async fn handle_l2_broadcast(
    state: &mut Established,
    l2_msg: &Message,
) -> Result<(), PeerConnectionError> {
    if state.l2_state.connection_state().is_err() {
        // Every connection gets the broadcasts, but this peer doesn't know these messages.
        return Ok(());
    }
    match l2_msg {
        msg @ Message::L2(L2Message::BatchSealed(_)) => send(state, msg.clone()).await,
        msg @ Message::L2(L2Message::NewBlock(_)) => send(state, msg.clone()).await,
        _ => Err(PeerConnectionError::BroadcastError(format!(
            "Message {:?} is not a valid L2 message for broadcast",
            l2_msg
        )))?,
    }
}

pub(crate) fn broadcast_l2_message(
    state: &Established,
    l2_msg: Message,
) -> Result<(), PeerConnectionError> {
    match l2_msg {
        msg @ Message::L2(L2Message::BatchSealed(_)) => {
            let task_id = tokio::task::id();
            state
                .connection_broadcast_send
                .send((task_id, msg.into()))
                .inspect_err(|e| {
                    error!(
                        peer=%state.node,
                        error=%e,
                        "Could not broadcast l2 message BatchSealed"
                    );
                })
                .map_err(|_| {
                    PeerConnectionError::BroadcastError(
                        "Could not broadcast l2 message BatchSealed".to_owned(),
                    )
                })?;
            Ok(())
        }
        msg @ Message::L2(L2Message::NewBlock(_)) => {
            let task_id = tokio::task::id();
            state
                .connection_broadcast_send
                .send((task_id, msg.into()))
                .inspect_err(|e| {
                    error!(
                        peer=%state.node,
                        error=%e,
                        "Could not broadcast l2 message NewBlock",
                    );
                })
                .map_err(|_| {
                    PeerConnectionError::BroadcastError(
                        "Could not broadcast l2 message NewBlock".to_owned(),
                    )
                })?;
            Ok(())
        }
        _ => Err(PeerConnectionError::BroadcastError(format!(
            "Message {:?} is not a valid L2 message for broadcast",
            l2_msg
        ))),
    }
}

/// Sends the blocks the peer hasn't been sent yet, unless the connection has to start over.
pub(crate) async fn send_new_block(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    start_over_if_messages_were_missed(established).await?;
    let epoch = established.storage.fcu_epoch();
    let latest_block_number = established.storage.get_latest_block_number()?;
    let state = established.l2_state.connection_state_mut()?;
    let cursor = state.latest_block_sent;
    if let Some(head) = &mut state.broadcast_head
        && head.replaced(epoch, latest_block_number < cursor, || {
            established.storage.get_canonical_block_hash_sync(cursor)
        })?
    {
        // Renegotiate both block and batch cursors with the peer.
        return Err(disconnect_to_start_over(established).await);
    }
    let latest_block_sent = established.l2_state.connection_state()?.latest_block_sent;
    // It starts at the head the peer advertised, which can be any number.
    let Some(next_block) = latest_block_sent.checked_add(1) else {
        return Ok(());
    };
    for block_number in (next_block..=latest_block_number).take(MAX_BLOCKS_PER_BROADCAST) {
        if !has_outbound_headroom(established) {
            break;
        }
        let l2_state = established.l2_state.connection_state()?;
        debug!(
            "Broadcasting new block, current: {block_number}, last broadcasted: {}",
            l2_state.latest_block_sent
        );
        if established.storage.fcu_epoch() != epoch {
            break;
        }
        let (hash, parent, message) =
            anchored_block_message(&established.storage, l2_state, block_number).await?;
        if established.storage.fcu_epoch() != epoch {
            break;
        }
        // Canonical replacement can become visible just before the FCU
        // epoch advances. Never join two branches in that interval.
        if l2_state
            .broadcast_head
            .is_some_and(|head| head.hash != parent)
        {
            return Err(disconnect_to_start_over(established).await);
        }
        match message {
            Outgoing::Send(new_block_msg) => send(established, new_block_msg.into()).await?,
            Outgoing::Skip => {}
            Outgoing::Wait => break,
        }
        let state = established.l2_state.connection_state_mut()?;
        state.latest_block_sent = block_number;
        state.broadcast_head = Some(BroadcastHead {
            hash,
            epoch: Some(epoch),
        });
    }

    Ok(())
}

/// What to do about the next block or batch that hasn't been sent to a peer.
#[derive(Debug)]
pub enum Outgoing<T> {
    Send(T),
    /// There is no signature of it by the trusted sequencer, so the peer would reject it. It was
    /// signed by a previous leader or synced from L1, and stopping at it would also hold back
    /// every later one.
    Skip,
    Wait,
}

pub async fn new_block_message(
    storage: &Store,
    l2_state: &L2ConnectedState,
    block_number: u64,
) -> Result<Outgoing<NewBlock>, PeerConnectionError> {
    Ok(anchored_block_message(storage, l2_state, block_number)
        .await?
        .2)
}

async fn anchored_block_message(
    storage: &Store,
    l2_state: &L2ConnectedState,
    block_number: u64,
) -> Result<(H256, H256, Outgoing<NewBlock>), PeerConnectionError> {
    let new_block_header =
        storage
            .get_block_header(block_number)?
            .ok_or(PeerConnectionError::InternalError(
                "Block header not found after querying for the block number".to_owned(),
            ))?;
    // The rest is read by hash: another block can replace this one meanwhile.
    let block_hash = new_block_header.hash();
    let parent = new_block_header.parent_hash;
    let new_block_body = storage.get_block_body_by_hash(block_hash).await?.ok_or(
        PeerConnectionError::InternalError(
            "Block body not found after querying for the block number".to_owned(),
        ),
    )?;
    let new_block = Block {
        header: new_block_header,
        body: new_block_body,
    };
    let Some(fee_config) = l2_state
        .store_rollup
        .get_fee_config_by_block(block_hash)
        .await?
    else {
        // Synced from L1, which doesn't have it. The signature covers it.
        debug!("No fee config for block {block_number}, not broadcasting it");
        return Ok((block_hash, parent, Outgoing::Skip));
    };

    let cached = l2_state
        .store_rollup
        .get_signature_by_block(block_hash)
        .await?;
    let chain = &l2_state.chain;
    let signature = match trusted_signature(
        l2_state,
        cached,
        new_block_hash(chain, &new_block.header, &fee_config),
        new_block_signing_preimage(chain, &new_block.header, &fee_config),
    )
    .await?
    {
        Outgoing::Send(signature) => signature,
        Outgoing::Skip => {
            debug!("No trusted sequencer signature for block {block_number}, not broadcasting it");
            return Ok((block_hash, parent, Outgoing::Skip));
        }
        Outgoing::Wait => return Ok((block_hash, parent, Outgoing::Wait)),
    };
    if cached != Some(signature) {
        l2_state
            .store_rollup
            .store_signature_by_block(block_hash, signature)
            .await?;
    }

    Ok((
        block_hash,
        parent,
        Outgoing::Send(NewBlock {
            block: new_block.into(),
            signature,
            fee_config,
        }),
    ))
}

/// Never signs unless our signer is the trusted sequencer: peers would reject anything else.
async fn trusted_signature(
    l2_state: &L2ConnectedState,
    cached: Option<Signature>,
    digest: H256,
    preimage: Bytes,
) -> Result<Outgoing<Signature>, PeerConnectionError> {
    let Some(trusted) = l2_state.trusted_sequencer().address() else {
        return Ok(Outgoing::Wait);
    };
    if let Some(signature) = cached
        && recover_signer(&signature, digest) == Some(trusted)
    {
        return Ok(Outgoing::Send(signature));
    }
    if l2_state.signer.address() != trusted {
        return Ok(Outgoing::Skip);
    }
    let signature = l2_state
        .signer
        .sign(preimage)
        .await
        .map_err(|e| PeerConnectionError::InternalError(format!("Failed to sign: {e}")))?;
    if recover_signer(&signature, digest) != Some(trusted) {
        return Err(PeerConnectionError::InternalError(
            "The signer's signature doesn't recover to its address".to_owned(),
        ));
    }
    Ok(Outgoing::Send(signature))
}

/// Returns the trusted sequencer's address if it signed `msg` and the block can be queued.
async fn new_block_signer(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &NewBlock,
) -> Result<Option<Address>, PeerConnectionError> {
    let Some(incomplete) = incomplete_block(storage, msg.block.header.number)? else {
        debug!(
            "Block {} received by peer already stored, ignoring it",
            msg.block.header.number
        );
        return Ok(None);
    };
    if is_sequencing(l2_state) {
        debug!("Not processing new block, we are the sequencer");
        l2_state.missed.by_anyone();
        return Ok(None);
    }
    if !is_synced {
        debug!("Not processing new block, blockchain is not synced");
        l2_state.missed.by_anyone();
        return Ok(None);
    }
    // The importer only takes the blocks after the head, so one that is queued doesn't complete a
    // block that is canonical already.
    if incomplete.hash.is_none() && l2_state.block_importer.is_queued(msg.block.header.number) {
        debug!(
            "Block {} received by peer already queued, ignoring it",
            msg.block.header.number
        );
        return Ok(None);
    }

    let block = msg.block.clone();
    let block_hash = block.hash();
    let digest = new_block_hash(&l2_state.chain, &block.header, &msg.fee_config);
    let signature = msg.signature;
    let trusted_sequencer = l2_state.trusted_sequencer().clone();
    let missed = l2_state.missed.clone();
    let check = move || {
        let Some(signer) = recover_signer(&signature, digest) else {
            return Err("its signer can't be recovered".to_owned());
        };
        if !validate_signature(&trusted_sequencer, signer) {
            missed.signed_by(signer);
            return Err("it isn't signed by the trusted sequencer".to_owned());
        }
        // The signature only covers the header. A relay could change the body, and the queued
        // block would keep the right one out.
        validate_block_body(&block.header, &block.body, &NativeCrypto)
            .map_err(|err| format!("its body doesn't match its header: {err}"))?;
        Ok(signer)
    };
    let signer = tokio::task::spawn_blocking(check)
        .await
        .map_err(|_| PeerConnectionError::InternalError("Block check task failed".to_string()))?;
    match signer {
        Ok(signer) => Ok(Some(signer)),
        Err(reason) => {
            warn!("Ignoring block {block_hash:#x}: {reason}");
            Ok(None)
        }
    }
}

/// Returns the trusted sequencer's address if it signed `msg` and the batch can be queued.
async fn batch_sealed_signer(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &BatchSealed,
) -> Result<Option<Address>, PeerConnectionError> {
    let batch = msg.batch();
    if l2_state.store_rollup.contains_batch(&batch.number).await? {
        debug!("Batch {} already sealed, ignoring it", batch.number);
        return Ok(None);
    }
    if is_sequencing(l2_state) {
        debug!("Not processing BatchSealedMessage, we are the sequencer");
        l2_state.missed.by_anyone();
        return Ok(None);
    }
    if !is_synced {
        debug!("Not processing BatchSealedMessage, blockchain is not synced");
        l2_state.missed.by_anyone();
        return Ok(None);
    }
    if batch.number == 0 || !has_valid_range(batch) {
        warn!(
            "Batch {} has invalid blocks {}..={}, ignoring it",
            batch.number, batch.first_block, batch.last_block
        );
        return Ok(None);
    }
    if l2_state
        .batch_queue
        .is_queued(batch.number, l2_state.trusted_sequencer())
    {
        debug!("Batch {} already queued, ignoring it", batch.number);
        return Ok(None);
    }

    let Some(recovered) = recover_signer(&msg.signature, batch_hash(&l2_state.chain, batch)) else {
        warn!(
            "Could not recover the signer of batch {}, ignoring it",
            batch.number
        );
        return Ok(None);
    };
    if !validate_signature(l2_state.trusted_sequencer(), recovered) {
        warn!(
            "Batch {} not signed by the trusted sequencer, ignoring it",
            batch.number
        );
        l2_state.missed.signed_by(recovered);
        return Ok(None);
    }
    if let Some(latest_stored_batch) = l2_state.store_rollup.get_batch_number().await? {
        if batch.number <= latest_stored_batch {
            debug!("Batch {} already sealed, ignoring it", batch.number);
            return Ok(None);
        }
        if Some(batch.number) == latest_stored_batch.checked_add(1) {
            match check_next_batch(storage, &l2_state.store_rollup, batch, latest_stored_batch)
                .await?
            {
                NextBatch::Ready | NextBatch::MissingBlocks | NextBatch::IncompleteBlock(_) => {}
                NextBatch::Invalid(reason) => {
                    warn!("Batch {} {reason}, ignoring it", batch.number);
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(recovered))
}

/// Sends the batches the peer hasn't been sent yet, a few per tick: every connection starts from
/// the first batch, and one per tick would delay new batches by minutes on a long chain.
pub(crate) async fn send_sealed_batch(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    for _ in 0..MAX_BATCHES_PER_BROADCAST {
        if !has_outbound_headroom(established) {
            break;
        }
        let l2_state = established.l2_state.connection_state()?;
        match next_batch_sealed_message(&established.blockchain, l2_state).await? {
            Outgoing::Send(batch_sealed_msg) => send(established, batch_sealed_msg.into()).await?,
            Outgoing::Skip => {}
            Outgoing::Wait => break,
        }
        let l2_state = established.l2_state.connection_state_mut()?;
        l2_state.latest_batch_sent = l2_state.latest_batch_sent.saturating_add(1);
    }
    Ok(())
}

pub async fn next_batch_sealed_message(
    blockchain: &Blockchain,
    l2_state: &L2ConnectedState,
) -> Result<Outgoing<BatchSealed>, PeerConnectionError> {
    let Some(next_batch_to_send) = l2_state.latest_batch_sent.checked_add(1) else {
        return Ok(Outgoing::Wait);
    };
    // The peer can only seal a batch once it has its blocks, and doesn't queue many until then.
    let blocks_sent = l2_state
        .store_rollup
        .get_block_numbers_by_batch(next_batch_to_send)
        .await?
        .and_then(|blocks| blocks.last().copied())
        .is_some_and(|last_block| last_block <= l2_state.latest_block_sent);
    if !blocks_sent {
        return Ok(Outgoing::Wait);
    }
    let l1_fork = blockchain.current_fork()?;
    let Some((batch, seal_generation, cached)) = l2_state
        .store_rollup
        .get_batch_with_signature(next_batch_to_send, l1_fork)
        .await?
    else {
        return Ok(Outgoing::Wait);
    };
    let signature = match trusted_signature(
        l2_state,
        cached,
        batch_hash(&l2_state.chain, &batch),
        batch_signing_preimage(&l2_state.chain, &batch),
    )
    .await?
    {
        Outgoing::Send(signature) => signature,
        Outgoing::Skip => {
            debug!(
                "No trusted sequencer signature for batch {next_batch_to_send}, not broadcasting it"
            );
            return Ok(Outgoing::Skip);
        }
        Outgoing::Wait => return Ok(Outgoing::Wait),
    };
    if cached != Some(signature)
        && !l2_state
            .store_rollup
            .store_signature_by_batch(next_batch_to_send, seal_generation, signature)
            .await?
    {
        // Another batch was sealed in place of this one since it was read. That is the one to send,
        // and the signature isn't of it.
        return Ok(Outgoing::Wait);
    }
    Ok(Outgoing::Send(BatchSealed::new(batch, signature)))
}

pub(crate) async fn process_queued_batches(
    established: &Established,
) -> Result<(), PeerConnectionError> {
    let l2_state = established.l2_state.connection_state()?;
    process_batches_on_queue(&established.storage, l2_state).await
}

fn has_valid_range(batch: &Batch) -> bool {
    batch.first_block > 0
        && batch
            .last_block
            .checked_sub(batch.first_block)
            .is_some_and(|blocks_after_the_first| blocks_after_the_first < MAX_BLOCKS_PER_BATCH)
}

enum NextBatch {
    Ready,
    /// The chain doesn't get to its last block yet.
    MissingBlocks,
    /// The chain has this block of the batch without its body.
    IncompleteBlock(IncompleteBlock),
    Invalid(String),
}

async fn check_next_batch(
    storage: &Store,
    store_rollup: &StoreRollup,
    batch: &Batch,
    latest_stored_batch: u64,
) -> Result<NextBatch, PeerConnectionError> {
    if !has_valid_range(batch) {
        return Ok(NextBatch::Invalid(format!(
            "has invalid blocks {}..={}",
            batch.first_block, batch.last_block
        )));
    }
    let Some(prev_last_block) = store_rollup
        .get_block_numbers_by_batch(latest_stored_batch)
        .await?
        .and_then(|blocks| blocks.last().copied())
    else {
        return Err(PeerConnectionError::InternalError(format!(
            "No blocks stored for sealed batch {latest_stored_batch}"
        )));
    };
    if Some(batch.first_block) != prev_last_block.checked_add(1) {
        return Ok(NextBatch::Invalid(format!(
            "starts at block {} instead of {prev_last_block} + 1",
            batch.first_block
        )));
    }
    let Some(last_header) = storage.get_block_header(batch.last_block)? else {
        return Ok(NextBatch::MissingBlocks);
    };
    if last_header.state_root != batch.state_root {
        return Ok(NextBatch::Invalid(format!(
            "has state root {:#x}, but block {} has {:#x}",
            batch.state_root, batch.last_block, last_header.state_root
        )));
    }
    let incomplete = first_incomplete_block(storage, batch.first_block..=batch.last_block)?;
    Ok(incomplete.map_or(NextBatch::Ready, NextBatch::IncompleteBlock))
}

/// Seals the queued batches that come next, if their blocks are stored. If that leaves room for the
/// ones that this connection dropped, it has to start over to get them.
pub async fn process_batches_on_queue(
    storage: &Store,
    l2_state: &L2ConnectedState,
) -> Result<(), PeerConnectionError> {
    seal_queued_batches(storage, l2_state).await?;
    let last_batch = l2_state.store_rollup.get_batch_number().await?;
    if l2_state.missed.sealed_up_to(last_batch) {
        // The queue can be full again right after, and that isn't a reason to do it twice.
        let gap = batch_gap(storage, l2_state).await?;
        l2_state.batch_queue.start_over_for(gap);
    }
    Ok(())
}

/// Invalid batches must be removed from the queue, or they block every later batch.
async fn seal_queued_batches(
    storage: &Store,
    l2_state: &L2ConnectedState,
) -> Result<(), PeerConnectionError> {
    let _sealing = l2_state.batch_queue.sealing.lock().await;
    loop {
        let _chain = storage.lock_l2_publication().await?;
        let Some(latest_stored_batch) = l2_state.store_rollup.get_batch_number().await? else {
            return Ok(());
        };
        let Some(next_batch_to_seal) = latest_stored_batch.checked_add(1) else {
            return Ok(());
        };
        let (_peer_work, msg, signer) = {
            // Locked before looking at whether the node is sequencing and at who is trusted. Any of
            // them could change in between, and the batches that another connection queued since
            // then would be dropped.
            let mut queue = l2_state.batch_queue.lock();
            // Held until the batch is sealed, so the node doesn't start sequencing meanwhile.
            let Some(peer_work) = l2_state.sequencer_state().begin_peer_work() else {
                queue.clear();
                return Ok(());
            };
            // The queued batches wait while nobody is trusted: their signer may still be the leader.
            let Some(trusted) = l2_state.trusted_sequencer().address() else {
                return Ok(());
            };
            queue.drop_stale(latest_stored_batch, Some(trusted));
            let Some((msg, signer)) = queue.get(next_batch_to_seal) else {
                return Ok(());
            };
            (peer_work, msg.clone(), signer)
        };
        let batch = msg.batch();
        match check_next_batch(storage, &l2_state.store_rollup, batch, latest_stored_batch).await? {
            NextBatch::MissingBlocks => {
                debug!("Missing blocks from the next batch to seal");
                return Ok(());
            }
            NextBatch::IncompleteBlock(block) => {
                debug!("{block:?}, from the next batch to seal, has no body");
                if l2_state.has_to_start_over_for(block) {
                    l2_state.missed.by_anyone();
                }
                return Ok(());
            }
            NextBatch::Invalid(reason) => {
                l2_state.batch_queue.lock().remove(next_batch_to_seal);
                warn!("Dropping queued batch {next_batch_to_seal}: it {reason}");
                return Ok(());
            }
            NextBatch::Ready => {}
        }
        // The leader may have changed during the checks. From here on it can't, until the batch
        // is sealed.
        let Some(_publication) = l2_state.trusted_sequencer().begin_publication(signer) else {
            continue;
        };
        // Without the hash of its last block, which the peer didn't send. Ours can be another block
        // with the same state root, and the committer would take it for the batch's.
        let sealed = l2_state
            .store_rollup
            .seal_next_batch(Batch::clone(batch), msg.signature)
            .await?;
        if !sealed {
            // The node can also be syncing batches from L1.
            debug!("Batch {next_batch_to_seal} no longer follows the last sealed one");
            return Ok(());
        }
        l2_state.batch_queue.lock().remove(next_batch_to_seal);
        info!(
            "Sealed batch {next_batch_to_seal} with blocks from {} to {}",
            batch.first_block, batch.last_block
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_l2_common::sequencer_state::SequencerStatus;

    #[test]
    fn broadcast_cursor_detects_rewind_and_same_height_replacement() -> Result<(), StoreError> {
        let old = H256::repeat_byte(1);
        let mut head = BroadcastHead {
            hash: old,
            epoch: None,
        };
        assert!(!head.replaced(1, true, || unreachable!())?);
        assert!(head.replaced(2, false, || Ok(Some(H256::repeat_byte(3))))?);
        assert!(!head.replaced(2, false, || Ok(Some(old)))?);
        assert!(!head.replaced(2, false, || unreachable!())?);
        assert!(head.replaced(3, true, || Ok(None))?);
        assert!(head.replaced(4, false, || Ok(Some(H256::repeat_byte(2))))?);
        Ok(())
    }

    #[test]
    fn only_the_trusted_sequencer_is_valid() {
        let sequencer = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);

        let trusted = TrustedSequencer::new(Some(sequencer));
        assert!(validate_signature(&trusted, sequencer));
        assert!(!validate_signature(&trusted, other));

        assert!(trusted.try_set(other, None));
        assert!(validate_signature(&trusted, other));
        assert!(!validate_signature(&trusted, sequencer));
    }

    #[test]
    fn no_trusted_sequencer_rejects_every_signer() {
        for trusted in [
            TrustedSequencer::new(None),
            TrustedSequencer::new(Some(Address::zero())),
        ] {
            assert!(!validate_signature(&trusted, Address::repeat_byte(1)));
            assert!(!validate_signature(&trusted, Address::zero()));
        }
    }

    /// A peer can sign with as many keys as it wants.
    #[test]
    fn the_signers_of_dropped_messages_are_bounded() {
        let signers: Vec<_> = (1..)
            .map(Address::from_low_u64_be)
            .take(MAX_MISSED_SIGNERS)
            .collect();
        let other = Address::repeat_byte(0xff);
        let missed = MissedMessages::default();
        assert!(!missed.any(other));

        for _ in 0..2 {
            for signer in &signers {
                missed.signed_by(*signer);
            }
            assert!(signers.iter().all(|signer| missed.any(*signer)));
            assert!(!missed.any(other));
        }

        // Which one it was isn't known any more, so it could be anyone.
        missed.signed_by(Address::repeat_byte(0xfe));
        assert_eq!(missed.inner().untrusted_signers.len(), MAX_MISSED_SIGNERS);
        assert!(missed.any(other));
    }

    /// The importer can take the same block right after it rejects it.
    #[test]
    fn a_rejected_block_is_missed_whatever_changes_after_that() {
        let [leader, other] = [1, 2].map(Address::repeat_byte);
        let mut block = Block::default();
        block.header.number = 1;
        let block = NewBlock {
            block: Arc::new(block),
            signature: Signature::default(),
            fee_config: Default::default(),
        };
        for reason in [BlockRejection::Sequencing, BlockRejection::UntrustedSigner] {
            let (state, trusted) = match reason {
                BlockRejection::Sequencing => (SequencerStatus::Sequencing, leader),
                BlockRejection::UntrustedSigner => (SequencerStatus::Following, other),
            };
            let importer = L2BlockImporter::new(
                SequencerState::from(state),
                TrustedSequencer::new(Some(trusted)),
            );
            let rejection = importer.submit(0, block.clone(), leader);
            assert_eq!(rejection, Err(reason));
            importer
                .sequencer_state()
                .new_status(SequencerStatus::Following);
            assert!(importer.trusted_sequencer().try_set(leader, None));

            let missed = MissedMessages::default();
            missed.rejected(reason, leader);
            assert!(missed.any(leader));
            assert_eq!(missed.any(other), reason == BlockRejection::Sequencing);
            let admission = importer.submit(0, block.clone(), leader);
            assert_eq!(admission, Ok(Admission::Queued));
        }
    }
}
