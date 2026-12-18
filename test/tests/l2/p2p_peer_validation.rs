use std::{path::Path, sync::Arc};

use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, H256, Signature,
    types::{
        BYTES_PER_BLOB, Block, balance_diff::BalanceDiff, batch::Batch, blobs_bundle::BlobsBundle,
        fee_config::FeeConfig,
    },
};
use ethrex_crypto::{Crypto as _, NativeCrypto};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus, TrustedSequencer};
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use ethrex_p2p::rlpx::l2::{
    block_importer::L2BlockImporter,
    l2_connection::{
        L2ConnectedState, P2PBasedContext, handle_batch_sealed, handle_new_block,
        new_block_message, next_batch_sealed_message, process_batches_on_queue,
    },
    messages::{
        BatchSealed, NewBlock, batch_hash, batch_signing_preimage, new_block_hash,
        new_block_signing_preimage,
    },
    signer::{L2P2pSignFuture, L2P2pSigner},
};
use ethrex_storage::Store;
use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};
use secp256k1::SecretKey;

use super::p2p_block_import::{build_chain, follower_with, import_block};

const SYNCED: bool = true;

struct Node {
    store: Store,
    blockchain: Arc<Blockchain>,
    rollup: StoreRollup,
    trusted: TrustedSequencer,
    l2_state: L2ConnectedState,
}

impl Node {
    async fn new(
        blocks: &[Block],
        status: SequencerStatus,
        trusted: Option<Address>,
        signer: Signer,
    ) -> Self {
        let (store, blockchain) = follower_with(blocks).await;
        let rollup = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
        rollup.init().await.unwrap();
        let trusted = TrustedSequencer::new(trusted);
        let l2_state = L2ConnectedState::new(&P2PBasedContext {
            store_rollup: rollup.clone(),
            signer: Arc::new(signer),
            trusted_sequencer: trusted.clone(),
            block_importer: L2BlockImporter::new(SequencerState::from(status)),
        });
        Self {
            store,
            blockchain,
            rollup,
            trusted,
            l2_state,
        }
    }

    async fn follower(blocks: &[Block], status: SequencerStatus) -> Self {
        Self::new(blocks, status, Some(sequencer().address()), follower()).await
    }

    fn set_status(&self, status: SequencerStatus) {
        self.l2_state.sequencer_state().new_status(status);
    }

    async fn receive_block(&self, msg: &NewBlock) -> bool {
        handle_new_block(&self.store, SYNCED, &self.l2_state, msg)
            .await
            .unwrap()
    }

    async fn receive_batch(&mut self, msg: &BatchSealed) -> bool {
        handle_batch_sealed(&self.store, SYNCED, &mut self.l2_state, msg)
            .await
            .unwrap()
    }

    async fn import_queued_blocks(&self) {
        self.l2_state
            .block_importer
            .import_ready_blocks(&self.store, &self.blockchain, &self.rollup)
            .await
            .unwrap();
    }

    async fn block_signature(&self, block: &Block) -> Option<Signature> {
        self.rollup
            .get_signature_by_block(block.hash())
            .await
            .unwrap()
    }

    async fn batch_signature(&self, number: u64) -> Option<Signature> {
        self.rollup.get_signature_by_batch(number).await.unwrap()
    }

    async fn is_sealed(&self, number: u64) -> bool {
        self.rollup.contains_batch(&number).await.unwrap()
    }

    fn is_queued(&self, number: u64) -> bool {
        self.l2_state.batches_on_queue.contains_key(&number)
    }

    fn head(&self) -> u64 {
        self.store.get_latest_block_number().unwrap()
    }
}

fn sequencer() -> Signer {
    LocalSigner::new(SecretKey::from_slice(&[1; 32]).unwrap()).into()
}

fn follower() -> Signer {
    LocalSigner::new(SecretKey::from_slice(&[2; 32]).unwrap()).into()
}

fn recover(signature: &Signature, digest: H256) -> Address {
    NativeCrypto
        .recover_signer(&signature.to_fixed_bytes(), &digest.to_fixed_bytes())
        .unwrap()
}

async fn new_block_msg(block: &Block, signer: &Signer) -> NewBlock {
    NewBlock {
        block: Arc::new(block.clone()),
        signature: block_signature(block, signer).await,
        fee_config: FeeConfig::default(),
    }
}

async fn block_signature(block: &Block, signer: &Signer) -> Signature {
    L2P2pSigner::sign(
        signer,
        new_block_signing_preimage(&block.header, &FeeConfig::default()),
    )
    .await
    .unwrap()
}

fn block_digest(block: &Block) -> H256 {
    new_block_hash(&block.header, &FeeConfig::default())
}

/// The batch gets a random state root if `chain` has no block `last`.
fn batch_of(chain: &[Block], number: u64, first: u64, last: u64) -> Batch {
    let state_root = chain
        .iter()
        .find(|block| block.header.number == last)
        .map(|block| block.header.state_root)
        .unwrap_or_else(H256::random);
    batch(number, first, last, state_root)
}

fn batch(number: u64, first: u64, last: u64, state_root: H256) -> Batch {
    Batch {
        number,
        first_block: first,
        last_block: last,
        state_root,
        blobs_bundle: BlobsBundle::empty(),
        ..Default::default()
    }
}

async fn batch_msg(batch: Batch, signer: &Signer) -> BatchSealed {
    let signature = L2P2pSigner::sign(signer, batch_signing_preimage(&batch))
        .await
        .unwrap();
    BatchSealed::new(batch, signature)
}

#[tokio::test]
async fn a_sequencing_node_rejects_peer_blocks() {
    let chain = build_chain(3).await;
    let msg = new_block_msg(&chain[2], &sequencer()).await;

    let node = Node::follower(&chain[..2], SequencerStatus::Sequencing).await;
    assert!(!node.receive_block(&msg).await);
    assert_eq!(node.block_signature(&chain[2]).await, None);
    assert!(!node.l2_state.block_importer.is_queued(3));
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 2);

    let node = Node::follower(&chain[..2], SequencerStatus::Following).await;
    assert!(node.receive_block(&msg).await);
    assert_eq!(node.block_signature(&chain[2]).await, Some(msg.signature));
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 3);
}

#[tokio::test]
async fn a_sequencing_node_rejects_peer_batches() {
    let chain = build_chain(3).await;
    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;

    let mut node = Node::follower(&chain, SequencerStatus::Sequencing).await;
    assert!(!node.receive_batch(&msg).await);
    assert!(!node.is_sealed(1).await);
    assert!(!node.is_queued(1));
    assert_eq!(node.batch_signature(1).await, None);

    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(msg.signature));
}

#[tokio::test]
async fn queued_batches_are_dropped_once_sequencing() {
    let chain = build_chain(3).await;
    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
    let mut node = Node::follower(&chain[..2], SequencerStatus::Following).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(1));

    node.set_status(SequencerStatus::Sequencing);
    import_block(&node.blockchain, &node.store, chain[2].clone()).await;
    process_batches_on_queue(&node.store, &mut node.l2_state)
        .await
        .unwrap();
    assert!(!node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);
}

#[tokio::test]
async fn importer_refuses_blocks_while_sequencing() {
    let chain = build_chain(1).await;
    let importer = L2BlockImporter::new(SequencerState::from(SequencerStatus::Sequencing));
    assert!(!importer.submit(Arc::new(chain[0].clone()), FeeConfig::default()));
    assert!(!importer.is_queued(1));

    importer
        .sequencer_state()
        .new_status(SequencerStatus::Following);
    assert!(importer.submit(Arc::new(chain[0].clone()), FeeConfig::default()));
    assert!(importer.is_queued(1));
}

#[tokio::test]
async fn importer_drops_queued_blocks_once_sequencing() {
    let chain = build_chain(4).await;
    let node = Node::follower(&chain[..2], SequencerStatus::Following).await;
    let importer = &node.l2_state.block_importer;
    for block in &chain[2..] {
        assert!(importer.submit(Arc::new(block.clone()), FeeConfig::default()));
    }

    node.set_status(SequencerStatus::Sequencing);
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 2);
    assert!(!importer.is_queued(3));
    assert!(!importer.is_queued(4));
    assert!(
        node.rollup
            .get_fee_config_by_block(3)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn blocks_signed_by_an_untrusted_key_are_rejected() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let msg = new_block_msg(&chain[0], &follower()).await;

    assert!(!node.receive_block(&msg).await);
    assert_eq!(node.block_signature(&chain[0]).await, None);
    assert!(!node.l2_state.block_importer.is_queued(1));
}

#[tokio::test]
async fn batches_signed_by_an_untrusted_key_are_rejected() {
    let chain = build_chain(1).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    let msg = batch_msg(batch_of(&chain, 1, 1, 1), &follower()).await;

    assert!(!node.receive_batch(&msg).await);
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);
}

#[tokio::test]
async fn nothing_is_accepted_without_a_trusted_sequencer() {
    let chain = build_chain(1).await;
    let block = new_block_msg(&chain[0], &sequencer()).await;
    let batch = batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await;

    for trusted in [None, Some(Address::zero())] {
        let node = Node::new(&[], SequencerStatus::Following, trusted, sequencer()).await;
        assert!(!node.receive_block(&block).await);
        assert_eq!(node.block_signature(&chain[0]).await, None);

        let mut node = Node::new(&chain, SequencerStatus::Following, trusted, sequencer()).await;
        assert!(!node.receive_batch(&batch).await);
        assert!(!node.is_sealed(1).await);
    }
}

/// A standby sequencer in a zero-downtime handover catches up over P2P while `Syncing`.
#[tokio::test]
async fn the_trusted_sequencer_is_accepted_while_following_or_syncing() {
    let chain = build_chain(1).await;
    let block = new_block_msg(&chain[0], &sequencer()).await;
    let batch = batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await;

    for status in [SequencerStatus::Following, SequencerStatus::Syncing] {
        let node = Node::follower(&[], status).await;
        assert!(node.receive_block(&block).await, "{status}");
        assert!(node.l2_state.block_importer.is_queued(1), "{status}");

        let mut node = Node::follower(&chain, status).await;
        assert!(node.receive_batch(&batch).await, "{status}");
        assert!(node.is_sealed(1).await, "{status}");
    }
}

#[tokio::test]
async fn a_new_trusted_sequencer_replaces_the_old_one() {
    let chain = build_chain(2).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let by_new_leader = new_block_msg(&chain[0], &follower()).await;
    assert!(!node.receive_block(&by_new_leader).await);

    node.trusted.set(follower().address());
    assert!(node.receive_block(&by_new_leader).await);

    let by_old_leader = new_block_msg(&chain[1], &sequencer()).await;
    assert!(!node.receive_block(&by_old_leader).await);
    assert_eq!(node.block_signature(&chain[1]).await, None);
}

async fn store_block_for_broadcast(node: &Node, block: &Block) {
    node.rollup
        .store_fee_config_by_block(block.header.number, FeeConfig::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_stale_block_signature_is_replaced_by_the_trusted_sequencer() {
    let chain = build_chain(1).await;
    let node = Node::new(
        &chain,
        SequencerStatus::Sequencing,
        Some(sequencer().address()),
        sequencer(),
    )
    .await;
    store_block_for_broadcast(&node, &chain[0]).await;
    let stale = block_signature(&chain[0], &follower()).await;
    node.rollup
        .store_signature_by_block(chain[0].hash(), stale)
        .await
        .unwrap();

    let msg = new_block_message(&node.store, &node.l2_state, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recover(&msg.signature, block_digest(&chain[0])),
        sequencer().address()
    );
    assert_eq!(node.block_signature(&chain[0]).await, Some(msg.signature));
}

#[tokio::test]
async fn a_node_does_not_sign_blocks_for_another_sequencer() {
    let chain = build_chain(1).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;
    store_block_for_broadcast(&node, &chain[0]).await;

    let msg = new_block_message(&node.store, &node.l2_state, 1)
        .await
        .unwrap();
    assert!(msg.is_none());
    assert_eq!(node.block_signature(&chain[0]).await, None);

    let stale = block_signature(&chain[0], &follower()).await;
    node.rollup
        .store_signature_by_block(chain[0].hash(), stale)
        .await
        .unwrap();
    assert!(
        new_block_message(&node.store, &node.l2_state, 1)
            .await
            .unwrap()
            .is_none()
    );

    let trusted = block_signature(&chain[0], &sequencer()).await;
    node.rollup
        .store_signature_by_block(chain[0].hash(), trusted)
        .await
        .unwrap();
    let msg = new_block_message(&node.store, &node.l2_state, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.signature, trusted);
}

/// Claims the sequencer's address but signs with another key.
#[derive(Debug)]
struct MisconfiguredSigner;

impl L2P2pSigner for MisconfiguredSigner {
    fn address(&self) -> Address {
        sequencer().address()
    }

    fn sign(&self, data: bytes::Bytes) -> L2P2pSignFuture<'_> {
        Box::pin(async move { L2P2pSigner::sign(&follower(), data).await })
    }
}

#[tokio::test]
async fn signatures_that_do_not_recover_to_the_signer_are_not_broadcast() {
    let chain = build_chain(1).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    node.l2_state.signer = Arc::new(MisconfiguredSigner);
    store_block_for_broadcast(&node, &chain[0]).await;

    assert!(
        new_block_message(&node.store, &node.l2_state, 1)
            .await
            .is_err()
    );
    assert_eq!(node.block_signature(&chain[0]).await, None);
}

#[tokio::test]
async fn a_stale_batch_signature_is_replaced_by_the_trusted_sequencer() {
    let chain = build_chain(2).await;
    let node = Node::new(
        &chain,
        SequencerStatus::Sequencing,
        Some(sequencer().address()),
        sequencer(),
    )
    .await;
    let batch = batch_of(&chain, 1, 1, 2);
    let stale = batch_msg(batch.clone(), &follower()).await.signature;
    node.rollup.seal_batch(batch.clone()).await.unwrap();
    node.rollup
        .store_signature_by_batch(1, stale)
        .await
        .unwrap();

    let msg = next_batch_sealed_message(&node.blockchain, &node.l2_state)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.batch.number, 1);
    assert_eq!(
        recover(&msg.signature, batch_hash(&batch)),
        sequencer().address()
    );
    assert_eq!(node.batch_signature(1).await, Some(msg.signature));
}

#[tokio::test]
async fn a_node_does_not_sign_batches_for_another_sequencer() {
    let chain = build_chain(2).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;
    let batch = batch_of(&chain, 1, 1, 2);
    node.rollup.seal_batch(batch.clone()).await.unwrap();

    assert!(
        next_batch_sealed_message(&node.blockchain, &node.l2_state)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(node.batch_signature(1).await, None);

    let trusted = batch_msg(batch, &sequencer()).await.signature;
    node.rollup
        .store_signature_by_batch(1, trusted)
        .await
        .unwrap();
    let msg = next_batch_sealed_message(&node.blockchain, &node.l2_state)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.signature, trusted);
}

async fn assert_batch_rejected(node: &mut Node, batch: Batch) {
    let number = batch.number;
    let msg = batch_msg(batch, &sequencer()).await;
    let sealed_before = node.is_sealed(number).await;
    let signature_before = node.batch_signature(number).await;
    assert!(!node.receive_batch(&msg).await, "batch {number} accepted");
    assert!(!node.is_queued(number), "batch {number} queued");
    assert_eq!(node.is_sealed(number).await, sealed_before);
    assert_eq!(node.batch_signature(number).await, signature_before);
}

#[tokio::test]
async fn batch_zero_is_rejected() {
    let chain = build_chain(1).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    assert_batch_rejected(&mut node, batch_of(&chain, 0, 0, 1)).await;
    assert_eq!(
        node.rollup.get_block_numbers_by_batch(0).await.unwrap(),
        Some(vec![0])
    );

    let rollup = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
    node.rollup = rollup.clone();
    node.l2_state.store_rollup = rollup;
    assert_batch_rejected(&mut node, batch_of(&chain, 0, 1, 1)).await;
    assert!(!node.is_sealed(0).await);
}

#[tokio::test]
async fn batches_with_an_invalid_range_are_rejected() {
    let chain = build_chain(3).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;

    assert_batch_rejected(&mut node, batch_of(&chain, 1, 0, 2)).await;
    assert_batch_rejected(&mut node, batch_of(&chain, 1, 3, 2)).await;
    // Starts right after batch 0, so only the range check rejects it.
    assert_batch_rejected(&mut node, batch(1, 1, 0, chain[0].header.state_root)).await;
    // Not the next batch, so not checked against the previous one.
    assert_batch_rejected(&mut node, batch_of(&chain, 2, 0, 2)).await;
    assert_batch_rejected(&mut node, batch_of(&chain, 2, 3, 2)).await;
    // Leaves block 1 out.
    assert_batch_rejected(&mut node, batch_of(&chain, 1, 2, 3)).await;

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(1).await);
    // Overlaps batch 1.
    assert_batch_rejected(&mut node, batch_of(&chain, 2, 2, 3)).await;
    // Leaves block 3 out.
    assert_batch_rejected(&mut node, batch_of(&chain, 2, 4, 4)).await;

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 2, 3, 3), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(2).await);
    assert_eq!(
        node.rollup.get_block_numbers_by_batch(2).await.unwrap(),
        Some(vec![3])
    );
}

#[tokio::test]
async fn batches_already_sealed_are_rejected() {
    let chain = build_chain(2).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await)
            .await
    );

    assert_batch_rejected(&mut node, batch_of(&chain, 1, 1, 2)).await;
    assert_eq!(
        node.rollup.get_block_numbers_by_batch(1).await.unwrap(),
        Some(vec![1])
    );
}

#[tokio::test]
async fn a_batch_with_a_different_state_root_is_rejected() {
    let chain = build_chain(2).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;

    assert_batch_rejected(&mut node, batch(1, 1, 2, H256::random())).await;

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(1).await);
}

#[tokio::test]
async fn a_batch_waits_for_its_blocks() {
    let chain = build_chain(3).await;
    let mut node = Node::follower(&chain[..1], SequencerStatus::Following).await;

    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    // Delivered again by another peer: not re-broadcast.
    assert!(!node.receive_batch(&msg).await);

    import_block(&node.blockchain, &node.store, chain[1].clone()).await;
    process_batches_on_queue(&node.store, &mut node.l2_state)
        .await
        .unwrap();
    assert!(node.is_queued(1));
    assert!(!node.is_sealed(1).await);

    assert_eq!(node.batch_signature(1).await, None);

    import_block(&node.blockchain, &node.store, chain[2].clone()).await;
    process_batches_on_queue(&node.store, &mut node.l2_state)
        .await
        .unwrap();
    assert!(!node.is_queued(1));
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(msg.signature));
}

#[tokio::test]
async fn an_invalid_queued_batch_does_not_block_the_queue() {
    let chain = build_chain(2).await;
    let mut node = Node::follower(&chain[..1], SequencerStatus::Following).await;

    let wrong_root = batch(1, 1, 2, H256::random());
    assert!(
        node.receive_batch(&batch_msg(wrong_root, &sequencer()).await)
            .await
    );
    assert!(node.is_queued(1));

    import_block(&node.blockchain, &node.store, chain[1].clone()).await;
    process_batches_on_queue(&node.store, &mut node.l2_state)
        .await
        .unwrap();
    assert!(!node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);

    let valid = batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await;
    assert!(node.receive_batch(&valid).await);
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(valid.signature));
    assert_eq!(
        node.rollup.get_state_root_by_batch(1).await.unwrap(),
        Some(chain[1].header.state_root)
    );
}

#[tokio::test]
async fn a_queued_batch_not_extending_the_previous_one_is_dropped() {
    let chain = build_chain(3).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;

    // Leaves block 2 out.
    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 2, 3, 3), &sequencer()).await)
            .await
    );
    assert!(node.is_queued(2));

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(1).await);
    assert!(!node.is_queued(2));
    assert!(!node.is_sealed(2).await);
    assert_eq!(node.batch_signature(2).await, None);

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 2, 2, 3), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(2).await);
}

#[tokio::test]
async fn the_queue_drops_sealed_and_invalid_batches() {
    let chain = build_chain(2).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    let genesis_root = node.store.get_block_header(0).unwrap().unwrap().state_root;
    let queued = [
        batch_of(&chain, 0, 0, 0),
        // Starts right after batch 0 and closes on a matching root: only its range is invalid.
        batch(1, 1, 0, genesis_root),
        batch_of(&chain, 2, 2, 2),
    ];
    for batch in queued {
        let msg = batch_msg(batch, &sequencer()).await;
        node.l2_state.batches_on_queue.insert(msg.batch.number, msg);
    }

    process_batches_on_queue(&node.store, &mut node.l2_state)
        .await
        .unwrap();
    assert!(!node.is_queued(0));
    assert!(!node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);
    assert!(node.is_queued(2));

    node.l2_state
        .batches_on_queue
        .insert(1, batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await);
    process_batches_on_queue(&node.store, &mut node.l2_state)
        .await
        .unwrap();
    assert!(node.is_sealed(1).await);
    assert!(node.is_sealed(2).await);
    assert!(node.l2_state.batches_on_queue.is_empty());
}

#[tokio::test]
async fn a_new_block_with_a_tampered_fee_config_is_rejected() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    let tampered = NewBlock {
        fee_config: FeeConfig {
            base_fee_vault: Some(Address::repeat_byte(9)),
            ..msg.fee_config
        },
        ..msg.clone()
    };

    assert!(!node.receive_block(&tampered).await);
    assert_eq!(node.block_signature(&chain[0]).await, None);
    assert!(!node.l2_state.block_importer.is_queued(1));

    assert!(node.receive_block(&msg).await);
    assert_eq!(node.block_signature(&chain[0]).await, Some(msg.signature));
}

#[tokio::test]
async fn batches_with_tampered_fields_are_rejected() {
    let chain = build_chain(2).await;
    // Block 2 is missing, so only the signature can catch a wrong state root.
    let mut node = Node::follower(&chain[..1], SequencerStatus::Following).await;
    let msg = batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await;
    let tamperings: [fn(&mut Batch); 7] = [
        |batch| batch.state_root = H256::random(),
        |batch| batch.l1_in_messages_rolling_hash = H256::repeat_byte(1),
        |batch| batch.l2_in_message_rolling_hashes = vec![(1, H256::repeat_byte(1))],
        |batch| batch.non_privileged_transactions = 1,
        |batch| batch.l1_out_message_hashes = vec![H256::repeat_byte(1)],
        |batch| batch.blobs_bundle.blobs = vec![[1; BYTES_PER_BLOB]],
        |batch| {
            batch.balance_diffs = vec![BalanceDiff {
                value: 1.into(),
                ..Default::default()
            }]
        },
    ];
    for (i, tamper) in tamperings.iter().enumerate() {
        let mut batch = (*msg.batch).clone();
        tamper(&mut batch);
        let tampered = BatchSealed::new(batch, msg.signature);
        assert!(
            !node.receive_batch(&tampered).await,
            "tampering {i} accepted"
        );
        assert!(!node.is_queued(1), "tampering {i} queued");
    }

    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(1));
}

#[tokio::test]
async fn fields_set_or_rebuilt_after_sealing_are_not_signed() {
    let chain = build_chain(1).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    let mut batch = batch_of(&chain, 1, 1, 1);
    batch.blobs_bundle.commitments = vec![[1; 48]];
    batch.blobs_bundle.proofs = vec![[2; 48]];
    let signed = batch_msg(batch, &sequencer()).await;

    let mut batch = (*signed.batch).clone();
    batch.commit_tx = Some(H256::repeat_byte(1));
    batch.verify_tx = Some(H256::repeat_byte(2));
    batch.blobs_bundle.commitments = vec![[3; 48]];
    batch.blobs_bundle.proofs = vec![[4; 48], [5; 48]];
    assert!(
        node.receive_batch(&BatchSealed::new(batch, signed.signature))
            .await
    );
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(signed.signature));

    // The store rebuilds the commitments and proofs from the blobs, so they differ from the
    // signed ones, and the node still relays the batch with the sequencer's signature.
    let relayed = next_batch_sealed_message(&node.blockchain, &node.l2_state)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        relayed.batch.blobs_bundle.commitments,
        signed.batch.blobs_bundle.commitments
    );
    assert_eq!(relayed.signature, signed.signature);
}

#[tokio::test]
async fn nothing_is_sealed_after_a_batch_without_blocks() {
    let chain = build_chain(2).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;
    node.rollup
        .seal_batch(batch(1, 2, 1, H256::random()))
        .await
        .unwrap();
    assert_eq!(
        node.rollup.get_block_numbers_by_batch(1).await.unwrap(),
        Some(vec![])
    );

    let msg = batch_msg(batch_of(&chain, 2, 1, 2), &sequencer()).await;
    assert!(
        handle_batch_sealed(&node.store, SYNCED, &mut node.l2_state, &msg)
            .await
            .is_err()
    );
    assert!(!node.is_queued(2));
    assert!(!node.is_sealed(2).await);
    assert_eq!(node.batch_signature(2).await, None);

    node.l2_state.batches_on_queue.insert(2, msg);
    assert!(
        process_batches_on_queue(&node.store, &mut node.l2_state)
            .await
            .is_err()
    );
    assert!(!node.is_sealed(2).await);
    assert_eq!(node.batch_signature(2).await, None);
}

#[tokio::test]
async fn contiguous_batches_are_sealed() {
    let chain = build_chain(4).await;
    let mut node = Node::follower(&chain, SequencerStatus::Following).await;

    for (number, first, last) in [(1, 1, 2), (2, 3, 3), (3, 4, 4)] {
        let msg = batch_msg(batch_of(&chain, number, first, last), &sequencer()).await;
        assert!(node.receive_batch(&msg).await);
        assert!(node.is_sealed(number).await);
        assert_eq!(node.batch_signature(number).await, Some(msg.signature));
        assert_eq!(
            node.rollup
                .get_block_numbers_by_batch(number)
                .await
                .unwrap(),
            Some((first..=last).collect())
        );
    }
    assert!(node.l2_state.batches_on_queue.is_empty());
    assert_eq!(node.rollup.get_batch_number().await.unwrap(), Some(3));
}
