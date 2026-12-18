use crate::rlpx::connection::server::send;
use crate::rlpx::l2::messages::{BatchSealed, L2Message, NewBlock};
use crate::rlpx::{connection::server::Established, error::PeerConnectionError, message::Message};
use bytes::Bytes;
use ethereum_types::Address;
use ethereum_types::Signature;
use ethrex_blockchain::Blockchain;
use ethrex_common::H256;
use ethrex_common::types::Block;
use ethrex_common::types::batch::Batch;
use ethrex_crypto::{Crypto as _, NativeCrypto};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus, TrustedSequencer};
use ethrex_storage::{Store, error::StoreError};
use ethrex_storage_rollup::StoreRollup;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use super::block_importer::L2BlockImporter;
use super::messages::{
    batch_hash, batch_signing_preimage, new_block_hash, new_block_signing_preimage,
};
use super::signer::L2P2pSigner;
use super::{PERIODIC_BATCH_BROADCAST_INTERVAL, PERIODIC_BLOCK_BROADCAST_INTERVAL};

/// Batches carry their blobs, so a peer catching up on them is sent at most this many per
/// broadcast tick, to bound what it can hold in its outbound queue.
const MAX_BATCHES_PER_BROADCAST: usize = 16;

#[derive(Debug, Clone)]
pub struct L2ConnectedState {
    pub latest_block_sent: u64,
    pub latest_batch_sent: u64,
    pub batches_on_queue: BTreeMap<u64, BatchSealed>,
    pub store_rollup: StoreRollup,
    pub signer: Arc<dyn L2P2pSigner>,
    pub trusted_sequencer: TrustedSequencer,
    pub next_block_broadcast: Instant,
    pub next_batch_broadcast: Instant,
    pub block_importer: L2BlockImporter,
}

impl L2ConnectedState {
    #[allow(clippy::arithmetic_side_effects)]
    pub fn new(ctxt: &P2PBasedContext) -> Self {
        Self {
            latest_block_sent: 0,
            batches_on_queue: BTreeMap::new(),
            latest_batch_sent: 0,
            store_rollup: ctxt.store_rollup.clone(),
            signer: ctxt.signer.clone(),
            trusted_sequencer: ctxt.trusted_sequencer.clone(),
            next_block_broadcast: Instant::now() + PERIODIC_BLOCK_BROADCAST_INTERVAL,
            next_batch_broadcast: Instant::now() + PERIODIC_BATCH_BROADCAST_INTERVAL,
            block_importer: ctxt.block_importer.clone(),
        }
    }

    pub fn sequencer_state(&self) -> &SequencerState {
        self.block_importer.sequencer_state()
    }
}

#[derive(Debug, Clone)]
pub struct P2PBasedContext {
    pub store_rollup: StoreRollup,
    pub signer: Arc<dyn L2P2pSigner>,
    pub trusted_sequencer: TrustedSequencer,
    /// Shared by every connection of the node, which hand it the blocks they receive.
    pub block_importer: L2BlockImporter,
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
        state.latest_block_sent = peer_head_on_local_chain(storage, number, hash)
            .inspect_err(|err| {
                warn!("Could not look up the peer's head, broadcasting blocks from genesis: {err}")
            })
            .ok()
            .flatten()
            .unwrap_or(0);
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

fn is_sequencing(l2_state: &L2ConnectedState) -> bool {
    l2_state.sequencer_state().status() == SequencerStatus::Sequencing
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
    let rebroadcast = match msg {
        L2Message::BatchSealed(ref batch_sealed_msg) => {
            let l2_state = established.l2_state.connection_state_mut()?;
            handle_batch_sealed(&established.storage, is_synced, l2_state, batch_sealed_msg).await?
        }
        L2Message::NewBlock(ref new_block_msg) => {
            let l2_state = established.l2_state.connection_state()?;
            handle_new_block(&established.storage, is_synced, l2_state, new_block_msg).await?
        }
    };
    if rebroadcast {
        broadcast_message(established, msg.into())?;
    }
    Ok(())
}

/// Returns whether `msg` must be re-broadcast.
pub async fn handle_new_block(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &NewBlock,
) -> Result<bool, PeerConnectionError> {
    if !should_process_new_block(storage, is_synced, l2_state, msg).await?
        || !l2_state
            .block_importer
            .submit(msg.block.clone(), msg.fee_config)
    {
        return Ok(false);
    }
    l2_state
        .store_rollup
        .store_signature_by_block(msg.block.hash(), msg.signature)
        .await?;
    Ok(true)
}

/// Returns whether `msg` must be re-broadcast.
pub async fn handle_batch_sealed(
    storage: &Store,
    is_synced: bool,
    l2_state: &mut L2ConnectedState,
    msg: &BatchSealed,
) -> Result<bool, PeerConnectionError> {
    let accepted = should_process_batch_sealed(storage, is_synced, l2_state, msg).await?;
    if accepted {
        l2_state
            .batches_on_queue
            .entry(msg.batch.number)
            .or_insert_with(|| msg.clone());
    }
    process_batches_on_queue(storage, l2_state).await?;
    Ok(accepted)
}

pub(crate) async fn handle_l2_broadcast(
    state: &mut Established,
    l2_msg: &Message,
) -> Result<(), PeerConnectionError> {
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

#[allow(clippy::arithmetic_side_effects)]
pub(crate) async fn send_new_block(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    let latest_block_number = established.storage.get_latest_block_number()?;
    let latest_block_sent = established.l2_state.connection_state()?.latest_block_sent;
    for block_number in latest_block_sent + 1..=latest_block_number {
        if !has_outbound_headroom(established) {
            break;
        }
        let l2_state = established.l2_state.connection_state()?;
        debug!(
            "Broadcasting new block, current: {block_number}, last broadcasted: {}",
            l2_state.latest_block_sent
        );
        let Some(new_block_msg) =
            new_block_message(&established.storage, l2_state, block_number).await?
        else {
            break;
        };
        send(established, new_block_msg.into()).await?;
        established
            .l2_state
            .connection_state_mut()?
            .latest_block_sent = block_number;
    }

    Ok(())
}

pub async fn new_block_message(
    storage: &Store,
    l2_state: &L2ConnectedState,
    block_number: u64,
) -> Result<Option<NewBlock>, PeerConnectionError> {
    let new_block_body =
        storage
            .get_block_body(block_number)
            .await?
            .ok_or(PeerConnectionError::InternalError(
                "Block body not found after querying for the block number".to_owned(),
            ))?;
    let new_block_header =
        storage
            .get_block_header(block_number)?
            .ok_or(PeerConnectionError::InternalError(
                "Block header not found after querying for the block number".to_owned(),
            ))?;
    let new_block = Block {
        header: new_block_header,
        body: new_block_body,
    };
    let Some(fee_config) = l2_state
        .store_rollup
        .get_fee_config_by_block(block_number)
        .await?
    else {
        return Err(PeerConnectionError::InternalError(
            "Fee config not found in rollup store for block".to_owned(),
        ));
    };

    let block_hash = new_block.hash();
    let cached = l2_state
        .store_rollup
        .get_signature_by_block(block_hash)
        .await?;
    let Some(signature) = trusted_signature(
        l2_state,
        cached,
        new_block_hash(&new_block.header, &fee_config),
        new_block_signing_preimage(&new_block.header, &fee_config),
    )
    .await?
    else {
        debug!("No trusted sequencer signature for block {block_number}, not broadcasting it");
        return Ok(None);
    };
    if cached != Some(signature) {
        l2_state
            .store_rollup
            .store_signature_by_block(block_hash, signature)
            .await?;
    }

    Ok(Some(NewBlock {
        block: new_block.into(),
        signature,
        fee_config,
    }))
}

/// Never signs unless our signer is the trusted sequencer: peers would reject anything else.
async fn trusted_signature(
    l2_state: &L2ConnectedState,
    cached: Option<Signature>,
    digest: H256,
    preimage: Bytes,
) -> Result<Option<Signature>, PeerConnectionError> {
    let Some(trusted) = l2_state.trusted_sequencer.address() else {
        return Ok(None);
    };
    if let Some(signature) = cached
        && recover_signer(&signature, digest) == Some(trusted)
    {
        return Ok(Some(signature));
    }
    if l2_state.signer.address() != trusted {
        return Ok(None);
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
    Ok(Some(signature))
}

async fn should_process_new_block(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &NewBlock,
) -> Result<bool, PeerConnectionError> {
    if is_sequencing(l2_state) {
        debug!("Not processing new block, we are the sequencer");
        return Ok(false);
    }
    if !is_synced {
        debug!("Not processing new block, blockchain is not synced");
        return Ok(false);
    }
    if storage.get_block_header(msg.block.header.number)?.is_some() {
        debug!(
            "Block {} received by peer already stored, ignoring it",
            msg.block.header.number
        );
        return Ok(false);
    }
    if l2_state.block_importer.is_queued(msg.block.header.number) {
        debug!(
            "Block {} received by peer already queued, ignoring it",
            msg.block.header.number
        );
        return Ok(false);
    }

    let block_hash = msg.block.hash();
    let digest = new_block_hash(&msg.block.header, &msg.fee_config);
    let msg_signature = msg.signature;
    let recovered = tokio::task::spawn_blocking(move || recover_signer(&msg_signature, digest))
        .await
        .map_err(|_| {
            PeerConnectionError::InternalError("Recover Address task failed".to_string())
        })?;
    let Some(recovered) = recovered else {
        warn!("Could not recover the signer of block {block_hash:#x}, ignoring it");
        return Ok(false);
    };
    if !validate_signature(&l2_state.trusted_sequencer, recovered) {
        warn!("Block {block_hash:#x} not signed by the trusted sequencer, ignoring it");
        return Ok(false);
    }
    Ok(true)
}

async fn should_process_batch_sealed(
    storage: &Store,
    is_synced: bool,
    l2_state: &L2ConnectedState,
    msg: &BatchSealed,
) -> Result<bool, PeerConnectionError> {
    let batch = &msg.batch;
    if is_sequencing(l2_state) {
        debug!("Not processing BatchSealedMessage, we are the sequencer");
        return Ok(false);
    }
    if !is_synced {
        debug!("Not processing BatchSealedMessage, blockchain is not synced");
        return Ok(false);
    }
    if batch.number == 0 || !has_valid_range(batch) {
        warn!(
            "Batch {} has invalid blocks {}..={}, ignoring it",
            batch.number, batch.first_block, batch.last_block
        );
        return Ok(false);
    }
    if l2_state.store_rollup.contains_batch(&batch.number).await? {
        debug!("Batch {} already sealed, ignoring it", batch.number);
        return Ok(false);
    }
    if l2_state.batches_on_queue.contains_key(&batch.number) {
        debug!("Batch {} already queued, ignoring it", batch.number);
        return Ok(false);
    }

    let Some(recovered) = recover_signer(&msg.signature, batch_hash(batch)) else {
        warn!(
            "Could not recover the signer of batch {}, ignoring it",
            batch.number
        );
        return Ok(false);
    };
    if !validate_signature(&l2_state.trusted_sequencer, recovered) {
        warn!(
            "Batch {} not signed by the trusted sequencer, ignoring it",
            batch.number
        );
        return Ok(false);
    }
    if let Some(latest_stored_batch) = l2_state.store_rollup.get_batch_number().await? {
        if batch.number <= latest_stored_batch {
            debug!("Batch {} already sealed, ignoring it", batch.number);
            return Ok(false);
        }
        if Some(batch.number) == latest_stored_batch.checked_add(1) {
            match check_next_batch(storage, &l2_state.store_rollup, batch, latest_stored_batch)
                .await?
            {
                NextBatch::Ready | NextBatch::MissingBlocks => {}
                NextBatch::Invalid(reason) => {
                    warn!("Batch {} {reason}, ignoring it", batch.number);
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Sends the batches the peer hasn't been sent yet, a few per tick: every connection starts from
/// the first batch, and one per tick would delay new batches by minutes on a long chain.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) async fn send_sealed_batch(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    for _ in 0..MAX_BATCHES_PER_BROADCAST {
        if !has_outbound_headroom(established) {
            break;
        }
        let l2_state = established.l2_state.connection_state()?;
        let Some(batch_sealed_msg) =
            next_batch_sealed_message(&established.blockchain, l2_state).await?
        else {
            break;
        };
        send(established, batch_sealed_msg.into()).await?;
        established
            .l2_state
            .connection_state_mut()?
            .latest_batch_sent += 1;
    }
    Ok(())
}

#[allow(clippy::arithmetic_side_effects)]
pub async fn next_batch_sealed_message(
    blockchain: &Blockchain,
    l2_state: &L2ConnectedState,
) -> Result<Option<BatchSealed>, PeerConnectionError> {
    let next_batch_to_send = l2_state.latest_batch_sent + 1;
    if !l2_state
        .store_rollup
        .contains_batch(&next_batch_to_send)
        .await?
    {
        return Ok(None);
    }
    let l1_fork = blockchain.current_fork()?;
    let Some(batch) = l2_state
        .store_rollup
        .get_batch(next_batch_to_send, l1_fork)
        .await?
    else {
        return Ok(None);
    };
    let cached = l2_state
        .store_rollup
        .get_signature_by_batch(next_batch_to_send)
        .await?;
    let Some(signature) = trusted_signature(
        l2_state,
        cached,
        batch_hash(&batch),
        batch_signing_preimage(&batch),
    )
    .await?
    else {
        debug!(
            "No trusted sequencer signature for batch {next_batch_to_send}, not broadcasting it"
        );
        return Ok(None);
    };
    if cached != Some(signature) {
        l2_state
            .store_rollup
            .store_signature_by_batch(next_batch_to_send, signature)
            .await?;
    }
    Ok(Some(BatchSealed::new(batch, signature)))
}

pub(crate) async fn process_queued_batches(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    let l2_state = established.l2_state.connection_state_mut()?;
    process_batches_on_queue(&established.storage, l2_state).await
}

fn has_valid_range(batch: &Batch) -> bool {
    batch.first_block > 0 && batch.first_block <= batch.last_block
}

enum NextBatch {
    Ready,
    MissingBlocks,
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
    Ok(NextBatch::Ready)
}

/// Invalid batches must be removed from the queue, or they block every later batch.
pub async fn process_batches_on_queue(
    storage: &Store,
    l2_state: &mut L2ConnectedState,
) -> Result<(), PeerConnectionError> {
    if is_sequencing(l2_state) {
        l2_state.batches_on_queue.clear();
        return Ok(());
    }
    let Some(mut latest_stored_batch) = l2_state.store_rollup.get_batch_number().await? else {
        return Ok(());
    };
    l2_state
        .batches_on_queue
        .retain(|&number, _| number > latest_stored_batch);
    loop {
        if is_sequencing(l2_state) {
            l2_state.batches_on_queue.clear();
            return Ok(());
        }
        let Some(next_batch_to_seal) = latest_stored_batch.checked_add(1) else {
            return Ok(());
        };
        let Some(queued) = l2_state.batches_on_queue.get(&next_batch_to_seal) else {
            return Ok(());
        };
        match check_next_batch(
            storage,
            &l2_state.store_rollup,
            &queued.batch,
            latest_stored_batch,
        )
        .await?
        {
            NextBatch::MissingBlocks => {
                debug!("Missing blocks from the next batch to seal");
                return Ok(());
            }
            NextBatch::Invalid(reason) => {
                l2_state.batches_on_queue.remove(&next_batch_to_seal);
                warn!("Dropping queued batch {next_batch_to_seal}: it {reason}");
                return Ok(());
            }
            NextBatch::Ready => {}
        }
        let Some(BatchSealed { batch, signature }) =
            l2_state.batches_on_queue.remove(&next_batch_to_seal)
        else {
            return Ok(());
        };
        let batch = Arc::unwrap_or_clone(batch);
        let (batch_first_block, batch_last_block) = (batch.first_block, batch.last_block);
        l2_state.store_rollup.seal_batch(batch).await?;
        l2_state
            .store_rollup
            .store_signature_by_batch(next_batch_to_seal, signature)
            .await?;
        info!(
            "Sealed batch {next_batch_to_seal} with blocks from {batch_first_block} to {batch_last_block}"
        );
        latest_stored_batch = next_batch_to_seal;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_trusted_sequencer_is_valid() {
        let sequencer = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);

        let trusted = TrustedSequencer::new(Some(sequencer));
        assert!(validate_signature(&trusted, sequencer));
        assert!(!validate_signature(&trusted, other));

        trusted.set(other);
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
}
