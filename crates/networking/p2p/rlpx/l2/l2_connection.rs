use crate::rlpx::connection::server::send;
use crate::rlpx::l2::messages::{BatchSealed, L2Message, NewBlock};
use crate::rlpx::{connection::server::Established, error::PeerConnectionError, message::Message};
use crate::types::Node;
use ethereum_types::Address;
use ethereum_types::Signature;
use ethrex_common::H256;
use ethrex_common::types::{Block, batch::Batch};
use ethrex_crypto::{Crypto as _, NativeCrypto};
use ethrex_storage::{Store, error::StoreError};
use ethrex_storage_rollup::StoreRollup;
use secp256k1::{Message as SecpMessage, SecretKey};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use super::block_importer::L2BlockImporter;
use super::messages::batch_hash;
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
    pub committer_key: Arc<SecretKey>,
    pub next_block_broadcast: Instant,
    pub next_batch_broadcast: Instant,
    pub block_importer: L2BlockImporter,
}

#[derive(Debug, Clone)]
pub struct P2PBasedContext {
    pub store_rollup: StoreRollup,
    pub committer_key: Arc<SecretKey>,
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

    #[allow(clippy::arithmetic_side_effects)]
    pub(crate) fn set_established(&mut self) -> Result<(), PeerConnectionError> {
        match self {
            Self::Unsupported => Err(PeerConnectionError::IncompatibleProtocol),
            Self::Disconnected(ctxt) => {
                let state = L2ConnectedState {
                    latest_block_sent: 0,
                    batches_on_queue: BTreeMap::new(),
                    latest_batch_sent: 0,
                    store_rollup: ctxt.store_rollup.clone(),
                    committer_key: ctxt.committer_key.clone(),
                    next_block_broadcast: Instant::now() + PERIODIC_BLOCK_BROADCAST_INTERVAL,
                    next_batch_broadcast: Instant::now() + PERIODIC_BATCH_BROADCAST_INTERVAL,
                    block_importer: ctxt.block_importer.clone(),
                };
                *self = L2ConnState::Connected(state);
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

fn validate_signature(_recovered_lead_sequencer: Address) -> bool {
    // Until the RPC module can be included in the P2P crate, we skip the validation
    true
}

pub(crate) async fn handle_based_capability_message(
    established: &mut Established,
    msg: L2Message,
) -> Result<(), PeerConnectionError> {
    established.l2_state.connection_state()?;
    match msg {
        L2Message::BatchSealed(ref batch_sealed_msg) => {
            let is_synced = established.blockchain.is_synced();
            let l2_state = established.l2_state.connection_state_mut()?;
            if queue_batch(
                is_synced,
                &l2_state.store_rollup,
                &established.node,
                &mut l2_state.batches_on_queue,
                batch_sealed_msg,
            )
            .await?
            {
                broadcast_message(established, msg.into())?;
            }
            process_batches_on_queue(established).await?;
        }
        L2Message::NewBlock(ref new_block_msg) => {
            if should_process_new_block(established, new_block_msg).await?
                && established
                    .l2_state
                    .connection_state()?
                    .block_importer
                    .submit(new_block_msg.block.clone(), new_block_msg.fee_config)
            {
                broadcast_message(established, msg.into())?;
            }
        }
    }
    Ok(())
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
    let latest_block_sent = established
        .l2_state
        .connection_state_mut()?
        .latest_block_sent;
    for block_number in latest_block_sent + 1..=latest_block_number {
        if !has_outbound_headroom(established) {
            break;
        }
        let new_block_msg = {
            let l2_state = established.l2_state.connection_state_mut()?;
            debug!(
                "Broadcasting new block, current: {}, last broadcasted: {}",
                block_number, l2_state.latest_block_sent
            );

            let new_block_body = established
                .storage
                .get_block_body(block_number)
                .await?
                .ok_or(PeerConnectionError::InternalError(
                    "Block body not found after querying for the block number".to_owned(),
                ))?;
            let new_block_header = established.storage.get_block_header(block_number)?.ok_or(
                PeerConnectionError::InternalError(
                    "Block header not found after querying for the block number".to_owned(),
                ),
            )?;
            let new_block = Block {
                header: new_block_header,
                body: new_block_body,
            };
            let signature = match l2_state
                .store_rollup
                .get_signature_by_block(new_block.hash())
                .await?
            {
                Some(sig) => sig,
                None => {
                    let (recovery_id, signature) = secp256k1::SECP256K1
                        .sign_ecdsa_recoverable(
                            &SecpMessage::from_digest(new_block.hash().to_fixed_bytes()),
                            &l2_state.committer_key,
                        )
                        .serialize_compact();
                    let recovery_id: u8 =
                        Into::<i32>::into(recovery_id).try_into().map_err(|e| {
                            PeerConnectionError::InternalError(format!(
                                "Failed to convert recovery id to u8: {e}. This is a bug."
                            ))
                        })?;
                    let mut sig = [0u8; 65];
                    sig[..64].copy_from_slice(&signature);
                    sig[64] = recovery_id;
                    let signature = Signature::from_slice(&sig);
                    l2_state
                        .store_rollup
                        .store_signature_by_block(new_block.hash(), signature)
                        .await?;
                    signature
                }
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

            NewBlock {
                block: new_block.into(),
                signature,
                fee_config,
            }
        };

        send(established, new_block_msg.into()).await?;
        established
            .l2_state
            .connection_state_mut()?
            .latest_block_sent = block_number;
    }

    Ok(())
}

async fn should_process_new_block(
    established: &mut Established,
    msg: &NewBlock,
) -> Result<bool, PeerConnectionError> {
    let l2_state = established.l2_state.connection_state_mut()?;
    if !established.blockchain.is_synced() {
        debug!("Not processing new block, blockchain is not synced");
        return Ok(false);
    }
    if established
        .storage
        .get_block_header(msg.block.header.number)?
        .is_some()
    {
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

    let msg_signature = msg.signature;
    let recovered_lead_sequencer = tokio::task::spawn_blocking(move || {
        NativeCrypto.recover_signer(
            &msg_signature.to_fixed_bytes(),
            &block_hash.to_fixed_bytes(),
        )
    })
    .await
    .map_err(|_| PeerConnectionError::InternalError("Recover Address task failed".to_string()))?
    .map_err(|e| {
        error!(
            peer=%established.node,
            error=%e,
            "Failed to recover lead sequencer",
        );
        PeerConnectionError::CryptographyError(e.to_string())
    })?;

    if !validate_signature(recovered_lead_sequencer) {
        return Ok(false);
    }
    l2_state
        .store_rollup
        .store_signature_by_block(block_hash, msg.signature)
        .await?;
    Ok(true)
}

/// Queues a batch from a peer until it can be sealed. Returns whether it must be broadcast.
async fn queue_batch(
    is_synced: bool,
    store_rollup: &StoreRollup,
    peer: &Node,
    batches_on_queue: &mut BTreeMap<u64, BatchSealed>,
    msg: &BatchSealed,
) -> Result<bool, PeerConnectionError> {
    if !should_process_batch_sealed(is_synced, store_rollup, peer, msg).await? {
        return Ok(false);
    }
    batches_on_queue
        .entry(msg.batch.number)
        .or_insert_with(|| msg.clone());
    Ok(true)
}

async fn should_process_batch_sealed(
    is_synced: bool,
    store_rollup: &StoreRollup,
    peer: &Node,
    msg: &BatchSealed,
) -> Result<bool, PeerConnectionError> {
    if !is_synced {
        debug!("Not processing BatchSealedMessage, blockchain is not synced");
        return Ok(false);
    }
    // It could never be sealed, and in the queue it would keep the right one out.
    if msg.batch.first_block > msg.batch.last_block {
        warn!(
            peer=%peer,
            "Ignoring batch {}: it has no blocks, from {} to {}",
            msg.batch.number, msg.batch.first_block, msg.batch.last_block
        );
        return Ok(false);
    }
    if store_rollup.contains_batch(&msg.batch.number).await? {
        debug!("Batch {} already sealed, ignoring it", msg.batch.number);
        return Ok(false);
    }
    let hash = batch_hash(&msg.batch);

    let recovered_lead_sequencer = NativeCrypto
        .recover_signer(&msg.signature.to_fixed_bytes(), &hash.to_fixed_bytes())
        .map_err(|e| {
            error!(
                peer=%peer,
                error=%e,
                "Failed to recover lead sequencer",
            );
            PeerConnectionError::CryptographyError(e.to_string())
        })?;

    // The signature is stored when the batch is sealed: another one can be sealed instead.
    Ok(validate_signature(recovered_lead_sequencer))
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
        let Some(batch_sealed_msg) = next_batch_sealed_msg(established).await? else {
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
async fn next_batch_sealed_msg(
    established: &mut Established,
) -> Result<Option<BatchSealed>, PeerConnectionError> {
    let l2_state = established.l2_state.connection_state_mut()?;
    let next_batch_to_send = l2_state.latest_batch_sent + 1;
    if !l2_state
        .store_rollup
        .contains_batch(&next_batch_to_send)
        .await?
    {
        return Ok(None);
    }
    let l1_fork = established.blockchain.current_fork()?;
    let Some((batch, seal_generation, signature)) = l2_state
        .store_rollup
        .get_batch_with_signature(next_batch_to_send, l1_fork)
        .await?
    else {
        return Ok(None);
    };
    batch_sealed_msg(
        &l2_state.store_rollup,
        &l2_state.committer_key,
        batch,
        seal_generation,
        signature,
    )
    .await
}

/// Returns the message for a batch of the store, which is signed, and its signature stored, if it
/// didn't have one. Returns `None` if another batch was sealed in place of it since it was read: that
/// is the one to send, and the signature isn't of it.
async fn batch_sealed_msg(
    store_rollup: &StoreRollup,
    committer_key: &SecretKey,
    batch: Batch,
    seal_generation: u64,
    signature: Option<Signature>,
) -> Result<Option<BatchSealed>, PeerConnectionError> {
    if let Some(signature) = signature {
        return Ok(Some(BatchSealed::new(batch, signature)));
    }
    let msg = BatchSealed::from_batch_and_key(batch, committer_key)?;
    let is_stored = store_rollup
        .store_signature_by_batch(msg.batch.number, seal_generation, msg.signature)
        .await?;
    Ok(is_stored.then_some(msg))
}

pub async fn process_batches_on_queue(
    established: &mut Established,
) -> Result<(), PeerConnectionError> {
    let l2_state = established.l2_state.connection_state_mut()?;
    seal_queued_batches(
        &established.storage,
        &l2_state.store_rollup,
        &mut l2_state.batches_on_queue,
    )
    .await
}

/// Seals the queued batches that come next, if their blocks are stored.
///
/// They are sealed without the hash of their last block, because the peer didn't send it. Our
/// block at that height can be another one with the same state root, so it isn't a substitute:
/// the committer would take it for the one the batch was sealed with, and submit it. Without a
/// hash, it doesn't submit the batch.
///
/// The committer can seal a batch of ours at any time. One with the same number stays as it is, and
/// doesn't get the signature of the peer's, which is dropped.
async fn seal_queued_batches(
    storage: &Store,
    store_rollup: &StoreRollup,
    batches_on_queue: &mut BTreeMap<u64, BatchSealed>,
) -> Result<(), PeerConnectionError> {
    while let Some(latest_stored_batch) = store_rollup.get_batch_number().await? {
        // Others may have been sealed with the numbers of these, by this node or from L1.
        batches_on_queue.retain(|batch_number, _| *batch_number > latest_stored_batch);
        let Some(next_batch_to_seal) = latest_stored_batch.checked_add(1) else {
            return Ok(());
        };
        let Some(msg) = batches_on_queue.get(&next_batch_to_seal) else {
            return Ok(());
        };
        if storage
            .get_block_by_number(msg.batch.last_block)
            .await?
            .is_none()
        {
            debug!("Missing blocks from the next batch to seal");
            return Ok(());
        }
        let Some(msg) = batches_on_queue.remove(&next_batch_to_seal) else {
            return Ok(());
        };
        let batch = Arc::unwrap_or_clone(msg.batch);
        let (batch_number, batch_first_block, batch_last_block) =
            (batch.number, batch.first_block, batch.last_block);
        if store_rollup.seal_next_batch(batch, msg.signature).await? {
            info!(
                "Sealed batch {} with blocks from {} to {}",
                batch_number, batch_first_block, batch_last_block
            );
        } else {
            debug!("Dropping batch {batch_number}: it doesn't follow the last sealed one");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::message::RLPxMessage as _;
    use bytes::Bytes;
    use ethrex_common::types::{BlockHeader, Fork, Genesis};
    use ethrex_storage::EngineType;

    fn block(number: u64, extra_data: &'static [u8]) -> Block {
        Block {
            header: BlockHeader {
                number,
                state_root: H256::repeat_byte(1),
                extra_data: Bytes::from_static(extra_data),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The stores of a node with these blocks after the genesis one, and no batches.
    async fn stores(blocks: &[Block]) -> (Store, StoreRollup) {
        let mut store = Store::new("", EngineType::InMemory).expect("store");
        store
            .add_initial_state(Genesis::default())
            .await
            .expect("genesis");
        for block in blocks {
            store.add_block(block.clone()).await.expect("block");
        }
        let head = blocks.last().expect("head");
        let canonical = blocks.iter().map(|b| (b.header.number, b.hash())).collect();
        store
            .forkchoice_update(canonical, head.header.number, head.hash(), None, None)
            .await
            .expect("head");
        let store_rollup = StoreRollup::default();
        store_rollup.init().await.expect("rollup store");
        (store, store_rollup)
    }

    /// The sender and this node can have different blocks at the same height, with the same state
    /// root. The message doesn't tell which one the batch was sealed with.
    #[tokio::test]
    async fn a_batch_from_a_peer_is_not_sealed_with_the_hash_of_our_own_block() {
        let [sent, ours] = [b"sent", b"ours"].map(|extra_data| block(1, extra_data));
        assert_ne!(sent.hash(), ours.hash());
        let (store, store_rollup) = stores(std::slice::from_ref(&ours)).await;

        let batch = Batch {
            number: 1,
            first_block: 1,
            last_block: 1,
            last_block_hash: Some(sent.hash()),
            state_root: sent.header.state_root,
            ..Default::default()
        };
        let key = SecretKey::from_slice(&[1; 32]).expect("signing key");
        let message = BatchSealed::from_batch_and_key(batch, &key).expect("signature");
        let mut encoded = Vec::new();
        message.encode(&mut encoded).expect("encode");
        let received = BatchSealed::decode(&encoded).expect("decode");
        let mut queue = BTreeMap::from([(1, received)]);

        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("seal");

        assert!(queue.is_empty());
        let fork = store.get_chain_config().fork(0);
        let sealed = store_rollup.get_batch(1, fork).await.expect("batch");
        let sealed = sealed.expect("it is sealed");
        assert_eq!(sealed.state_root, ours.header.state_root);
        assert_eq!(sealed.last_block_hash, None);
    }

    /// A peer can have cut its batches at other blocks than this node did.
    #[tokio::test]
    async fn a_batch_from_a_peer_does_not_take_blocks_of_our_own() {
        let blocks = [1, 2, 3].map(|number| block(number, b""));
        let (store, store_rollup) = stores(&blocks).await;
        let batch = |number, first_block, last_block| Batch {
            number,
            first_block,
            last_block,
            ..Default::default()
        };
        store_rollup
            .seal_batch(batch(1, 1, 2))
            .await
            .expect("our batch");
        let signature = |byte| Signature::repeat_byte(byte);
        let queued = [(batch(1, 1, 1), 1), (batch(2, 2, 3), 2)];
        let mut queue = queued
            .map(|(batch, byte)| (batch.number, BatchSealed::new(batch, signature(byte))))
            .into();

        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("the batch is dropped");

        assert!(!queue.contains_key(&2));
        let ours = store_rollup.get_block_numbers_by_batch(1).await;
        assert_eq!(ours.expect("our batch"), Some(vec![1, 2]));
        assert!(!store_rollup.contains_batch(&2).await.expect("batches"));
        for number in [1, 2] {
            let stored = store_rollup.get_signature_by_batch(number).await;
            assert_eq!(stored.expect("signature"), None, "batch {number}");
        }

        queue.insert(2, BatchSealed::new(batch(2, 3, 3), signature(3)));
        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("seal");
        assert!(store_rollup.contains_batch(&2).await.expect("batches"));
        let stored = store_rollup.get_signature_by_batch(2).await;
        assert_eq!(stored.expect("signature"), Some(signature(3)));
    }

    /// The committer seals its own batch after the peer's is queued, and before it is sealed.
    #[tokio::test]
    async fn the_signature_of_a_batch_that_is_not_sealed_is_not_stored() {
        let blocks = [1, 2].map(|number| block(number, b""));
        let (store, store_rollup) = stores(&blocks).await;
        let batch = |last_block| Batch {
            number: 1,
            first_block: 1,
            last_block,
            ..Default::default()
        };
        let key = SecretKey::from_slice(&[1; 32]).expect("signing key");
        let peer = Node::new([127, 0, 0, 1].into(), 1, 1, Default::default());
        let received = BatchSealed::from_batch_and_key(batch(2), &key).expect("signature");
        let is_queued = should_process_batch_sealed(true, &store_rollup, &peer, &received).await;
        assert!(is_queued.expect("the batch is valid"));
        let stored = store_rollup.get_signature_by_batch(1).await;
        assert_eq!(stored.expect("signature"), None);
        let mut queue = BTreeMap::from([(1, received)]);
        store_rollup.seal_batch(batch(1)).await.expect("our batch");

        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("the peer's batch isn't sealed");

        assert!(queue.is_empty(), "it can't be sealed any more");
        let ours = store_rollup.get_block_numbers_by_batch(1).await;
        assert_eq!(ours.expect("our batch"), Some(vec![1]));
        let stored = store_rollup.get_signature_by_batch(1).await;
        assert_eq!(stored.expect("signature"), None);
    }

    /// The queue keeps the first batch that comes with each number, so one that can't be sealed would
    /// keep the right one out, and relaying it would do the same to others.
    #[tokio::test]
    async fn a_batch_without_blocks_is_not_queued() {
        let blocks = [1, 2].map(|number| block(number, b""));
        let (store, store_rollup) = stores(&blocks).await;
        let peer = Node::new([127, 0, 0, 1].into(), 1, 1, Default::default());
        let key = SecretKey::from_slice(&[1; 32]).expect("signing key");
        let msg = |number, first_block, last_block| {
            let batch = Batch {
                number,
                first_block,
                last_block,
                ..Default::default()
            };
            BatchSealed::from_batch_and_key(batch, &key).expect("signature")
        };
        let mut queue = BTreeMap::new();
        // The next batch, and one that waits for it.
        for number in [2, 1] {
            for (first_block, last_block) in [(number, number - 1), (5, 3), (u64::MAX, 0)] {
                let msg = msg(number, first_block, last_block);
                let must_broadcast = queue_batch(true, &store_rollup, &peer, &mut queue, &msg);
                assert!(!must_broadcast.await.expect("the batch is ignored"));
                assert!(
                    !queue.contains_key(&number),
                    "{first_block} to {last_block}"
                );
            }

            let msg = msg(number, number, number);
            let must_broadcast = queue_batch(true, &store_rollup, &peer, &mut queue, &msg);
            assert!(must_broadcast.await.expect("the batch is valid"));
            seal_queued_batches(&store, &store_rollup, &mut queue)
                .await
                .expect("seal");
        }
        assert!(queue.is_empty());
        for number in [1, 2] {
            let sealed = store_rollup.get_block_numbers_by_batch(number).await;
            assert_eq!(sealed.expect("batch"), Some(vec![number]));
        }
    }

    /// Batches have their blobs, and nothing else would remove these from the queue.
    #[tokio::test]
    async fn queued_batches_are_dropped_once_others_are_sealed_with_their_numbers() {
        let blocks = [1, 2, 3, 4].map(|number| block(number, b""));
        let (store, store_rollup) = stores(&blocks[..3]).await;
        let batch = |number, first_block, last_block| Batch {
            number,
            first_block,
            last_block,
            ..Default::default()
        };
        let queued = [(1, 1, 4), (2, 5, 5), (3, 4, 4), (4, 5, 5)].map(|(number, first, last)| {
            let msg = BatchSealed::new(batch(number, first, last), Signature::repeat_byte(1));
            (number, msg)
        });
        let mut queue = BTreeMap::from(queued);
        let numbers = |queue: &BTreeMap<u64, _>| queue.keys().copied().collect::<Vec<_>>();
        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("block 4 is missing");
        assert_eq!(numbers(&queue), [1, 2, 3, 4]);

        for batch in [batch(1, 1, 1), batch(2, 2, 3)] {
            store_rollup.seal_batch(batch).await.expect("our batch");
        }
        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("block 4 is missing");
        assert_eq!(numbers(&queue), [3, 4]);

        store.add_block(blocks[3].clone()).await.expect("block");
        let head = &blocks[3];
        store
            .forkchoice_update(vec![(4, head.hash())], 4, head.hash(), None, None)
            .await
            .expect("head");
        seal_queued_batches(&store, &store_rollup, &mut queue)
            .await
            .expect("block 5 is missing");
        assert_eq!(numbers(&queue), [4]);
        let sealed = store_rollup.get_block_numbers_by_batch(3).await;
        assert_eq!(sealed.expect("batch"), Some(vec![4]));
    }

    /// There is no batch after the one with the largest number.
    #[tokio::test]
    async fn the_queue_is_processed_after_the_last_possible_batch() {
        let (store, store_rollup) = stores(&[block(1, b"")]).await;
        let batch = Batch {
            number: u64::MAX,
            first_block: 1,
            last_block: 1,
            ..Default::default()
        };
        store_rollup.seal_batch(batch.clone()).await.expect("batch");
        let msg = BatchSealed::new(batch, Signature::repeat_byte(1));
        for mut queue in [BTreeMap::new(), BTreeMap::from([(u64::MAX, msg)])] {
            seal_queued_batches(&store, &store_rollup, &mut queue)
                .await
                .expect("nothing to seal");
            assert!(queue.is_empty());
        }
    }

    /// The committer can replace a batch while it is being signed for a peer. The new one can have the
    /// same blocks, and differ only in something else that is signed.
    #[tokio::test]
    async fn a_batch_replaced_while_it_is_signed_is_not_sent() {
        let (_, store_rollup) = stores(&[block(1, b"")]).await;
        let key = SecretKey::from_slice(&[1; 32]).expect("signing key");
        let batch = |byte| Batch {
            number: 1,
            first_block: 1,
            last_block: 1,
            l1_in_messages_rolling_hash: H256::repeat_byte(byte),
            ..Default::default()
        };
        let read = async || {
            let read = store_rollup.get_batch_with_signature(1, Fork::Osaka).await;
            read.expect("store").expect("batch")
        };
        store_rollup.seal_batch(batch(1)).await.expect("batch");
        let (former, generation, signature) = read().await;
        assert_eq!(signature, None);
        store_rollup.seal_batch(batch(2)).await.expect("batch");

        let msg = batch_sealed_msg(&store_rollup, &key, former, generation, signature).await;
        assert!(msg.expect("store").is_none());
        let (current, generation, signature) = read().await;
        assert_eq!(signature, None);

        let msg = batch_sealed_msg(&store_rollup, &key, current, generation, signature).await;
        let msg = msg.expect("store").expect("it is sealed");
        let hash = msg.batch.l1_in_messages_rolling_hash;
        assert_eq!(hash, batch(2).l1_in_messages_rolling_hash);
        let (current, generation, signature) = read().await;
        assert_eq!(signature, Some(msg.signature));

        // It isn't signed again.
        let key = SecretKey::from_slice(&[2; 32]).expect("signing key");
        let sent = batch_sealed_msg(&store_rollup, &key, current, generation, signature).await;
        let sent = sent.expect("store").expect("it is sealed");
        assert_eq!(sent.signature, msg.signature);
    }
}
