use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ethrex_blockchain::{Blockchain, BlockchainType};
use ethrex_common::{
    Address, H256, Signature,
    types::{
        BYTES_PER_BLOB, Block, BlockHeader, EIP1559Transaction, Transaction, TxKind,
        balance_diff::BalanceDiff,
        batch::{Batch, MAX_BLOCKS_PER_BATCH},
        blobs_bundle::BlobsBundle,
        fee_config::FeeConfig,
    },
};
use ethrex_crypto::{Crypto as _, NativeCrypto};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus, TrustedSequencer};
use ethrex_l2_rpc::signer::{LocalSigner, Signable as _, Signer};
use ethrex_p2p::rlpx::l2::{
    block_importer::{BlockRejection, L2BlockImporter},
    l2_connection::{
        BatchQueue, L2ConnectedState, Outgoing, P2PBasedContext, handle_batch_sealed,
        handle_new_block, new_block_message, next_batch_sealed_message, peer_head_on_local_chain,
        process_batches_on_queue,
    },
    messages::{
        BatchSealed, ChainIdentity, NewBlock, batch_hash, batch_signing_preimage, new_block_hash,
        new_block_signing_preimage,
    },
    signed_queue::{Admission, QueueLimits},
    signer::{L2P2pSignFuture, L2P2pSigner},
};
use ethrex_p2p::rlpx::{error::PeerConnectionError, message::RLPxMessage, utils::snappy_compress};
use ethrex_rlp::structs::Encoder;
use ethrex_storage::{EngineType, Store};
use ethrex_storage_rollup::{EngineTypeRollup, SQLStore, StoreRollup};
use secp256k1::SecretKey;

use super::p2p_block_import::{
    CHAIN, build_chain, follower_with, funded_account, import_block, l2_blockchain, new_block,
    open_test_store, test_store,
};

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
        let mut l2_state = L2ConnectedState::new(&P2PBasedContext {
            store_rollup: rollup.clone(),
            signer: Arc::new(signer),
            chain: *CHAIN,
            block_importer: L2BlockImporter::new(SequencerState::from(status), trusted.clone()),
            batch_queue: BatchQueue::default(),
        });
        // The peer already has our blocks.
        l2_state.latest_block_sent = blocks.len() as u64;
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

    async fn follower_with_sql(blocks: &[Block]) -> (Self, tempfile::TempDir) {
        let mut node = Self::follower(blocks, SequencerStatus::Following).await;
        let (rollup, dir) = sql_rollup_store().await;
        node.rollup = rollup.clone();
        node.l2_state.store_rollup = rollup;
        (node, dir)
    }

    fn change_leader(&self, leader: &Signer) {
        assert!(self.trusted.try_set(leader.address(), None));
    }

    /// Nobody confirms who the leader is until `trust_again`.
    fn stop_trusting(&self) {
        let expired = self
            .trusted
            .try_set(sequencer().address(), Some(Instant::now()));
        assert!(expired);
        assert_eq!(self.trusted.address(), None);
    }

    fn trust_again(&self) {
        self.change_leader(&sequencer());
    }

    /// Imports blocks as a running node does: in the background, as they are queued.
    fn spawn_importer(&mut self) {
        self.l2_state.block_importer = L2BlockImporter::spawn(
            self.store.clone(),
            self.blockchain.clone(),
            self.rollup.clone(),
            SequencerState::from(SequencerStatus::Following),
            self.trusted.clone(),
        );
    }

    async fn wait_for_head(&self, number: u64) {
        let reached = async {
            while self.head() < number {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), reached)
            .await
            .unwrap_or_else(|_| panic!("the head is {} and not {number}", self.head()));
    }

    /// Another connection of the same node.
    fn new_connection(&self) -> L2ConnectedState {
        L2ConnectedState::new(&P2PBasedContext {
            store_rollup: self.rollup.clone(),
            signer: self.l2_state.signer.clone(),
            chain: *CHAIN,
            block_importer: self.l2_state.block_importer.clone(),
            batch_queue: self.l2_state.batch_queue.clone(),
        })
    }

    /// Whether the connection has to start over, and the state of the new one if it does.
    fn start_over(&mut self) -> bool {
        if !self.l2_state.has_missed_messages(SYNCED) {
            return false;
        }
        self.l2_state = self.new_connection();
        true
    }

    /// Sends the blocks and batches a peer hasn't been sent yet, as every connection does.
    async fn send_new_messages(&mut self, peer: &Self) {
        for number in self.l2_state.latest_block_sent + 1..=self.head() {
            let msg = sent(self.next_block_message(number).await);
            peer.receive_block(&msg).await;
            self.l2_state.latest_block_sent = number;
        }
        while let Outgoing::Send(msg) = self.next_batch_message().await {
            peer.receive_batch(&msg).await;
            self.l2_state.latest_batch_sent += 1;
        }
    }

    /// Makes a block canonical without its body, as if it had been lost.
    async fn store_header_only(&self, block: &Block, head: &Block) {
        let hash = block.hash();
        self.store
            .add_block_header(hash, block.header.clone())
            .await
            .unwrap();
        let canonical = [block, head].map(|block| (block.header.number, block.hash()));
        self.store
            .forkchoice_update(
                canonical.to_vec(),
                head.header.number,
                head.hash(),
                None,
                None,
            )
            .await
            .unwrap();
        let number = block.header.number;
        assert!(self.store.get_block_header(number).unwrap().is_some());
        assert!(self.store.get_block_body(number).await.unwrap().is_none());
    }

    fn set_status(&self, status: SequencerStatus) {
        self.l2_state.sequencer_state().new_status(status);
    }

    async fn receive_block(&self, msg: &NewBlock) -> bool {
        handle_new_block(&self.store, SYNCED, &self.l2_state, msg)
            .await
            .unwrap()
    }

    async fn receive_batch(&self, msg: &BatchSealed) -> bool {
        handle_batch_sealed(&self.store, SYNCED, &self.l2_state, msg)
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

    /// The fee config that is stored for a block, encoded.
    async fn fee_config(&self, block: &Block) -> Option<Vec<u8>> {
        self.rollup
            .get_fee_config_by_block(block.hash())
            .await
            .unwrap()
            .map(|fee_config| fee_config.to_vec())
    }

    async fn batch_signature(&self, number: u64) -> Option<Signature> {
        self.rollup.get_signature_by_batch(number).await.unwrap()
    }

    async fn is_sealed(&self, number: u64) -> bool {
        self.rollup.contains_batch(&number).await.unwrap()
    }

    fn is_queued(&self, number: u64) -> bool {
        self.l2_state
            .batch_queue
            .is_queued(number, self.l2_state.trusted_sequencer())
    }

    /// Queues a batch without checking it first.
    fn queue_batch(&self, msg: BatchSealed) -> Admission {
        self.l2_state
            .batch_queue
            .lock()
            .insert(0, msg, sequencer().address())
    }

    async fn process_queued_batches(&self) {
        process_batches_on_queue(&self.store, &self.l2_state)
            .await
            .unwrap();
    }

    async fn next_block_message(&self, number: u64) -> Outgoing<NewBlock> {
        new_block_message(&self.store, &self.l2_state, number)
            .await
            .unwrap()
    }

    async fn next_batch_message(&self) -> Outgoing<BatchSealed> {
        next_batch_sealed_message(&self.blockchain, &self.l2_state)
            .await
            .unwrap()
    }

    fn head(&self) -> u64 {
        self.store.get_latest_block_number().unwrap()
    }
}

fn sent<T: std::fmt::Debug>(outgoing: Outgoing<T>) -> T {
    match outgoing {
        Outgoing::Send(msg) => msg,
        other => panic!("nothing to send: {other:?}"),
    }
}

fn sequencer() -> Signer {
    LocalSigner::new(SecretKey::from_slice(&[1; 32]).unwrap()).into()
}

fn follower() -> Signer {
    LocalSigner::new(SecretKey::from_slice(&[2; 32]).unwrap()).into()
}

/// Transfers from the account [`test_store`] funds.
pub(super) async fn funded_account_transfer() -> Transaction {
    let transfer = EIP1559Transaction {
        chain_id: CHAIN.chain_id,
        max_fee_per_gas: 10_000_000_000_u64.into(),
        gas_limit: 100_000,
        to: TxKind::Call(Address::repeat_byte(8)),
        value: 1.into(),
        ..Default::default()
    };
    Transaction::EIP1559Transaction(transfer)
        .sign(&funded_account())
        .await
        .unwrap()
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
        new_block_signing_preimage(&CHAIN, &block.header, &FeeConfig::default()),
    )
    .await
    .unwrap()
}

fn block_digest(block: &Block) -> H256 {
    new_block_hash(&CHAIN, &block.header, &FeeConfig::default())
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
    let signature = L2P2pSigner::sign(signer, batch_signing_preimage(&CHAIN, &batch))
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
    assert_eq!(node.block_signature(&chain[2]).await, None);
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 3);
    assert_eq!(node.block_signature(&chain[2]).await, Some(msg.signature));
}

#[tokio::test]
async fn a_sequencing_node_rejects_peer_batches() {
    let chain = build_chain(3).await;
    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;

    let node = Node::follower(&chain, SequencerStatus::Sequencing).await;
    assert!(!node.receive_batch(&msg).await);
    assert!(!node.is_sealed(1).await);
    assert!(!node.is_queued(1));
    assert_eq!(node.batch_signature(1).await, None);

    let node = Node::follower(&chain, SequencerStatus::Following).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(msg.signature));
    let last_block_hash = node.rollup.get_last_block_hash_by_batch(1).await.unwrap();
    assert_eq!(last_block_hash, None, "the peer didn't send it");
}

#[tokio::test]
async fn queued_batches_are_dropped_once_sequencing() {
    let chain = build_chain(3).await;
    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
    let node = Node::follower(&chain[..2], SequencerStatus::Following).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(1));

    node.set_status(SequencerStatus::Sequencing);
    import_block(&node.blockchain, &node.store, chain[2].clone()).await;
    node.process_queued_batches().await;
    assert!(!node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);
}

#[tokio::test]
async fn importer_rejects_blocks_while_sequencing_and_the_ones_of_other_signers() {
    let chain = build_chain(1).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    let signer = sequencer().address();
    let importer = L2BlockImporter::new(
        SequencerState::from(SequencerStatus::Sequencing),
        TrustedSequencer::new(Some(signer)),
    );
    let submit = |signer| importer.submit(0, msg.clone(), signer);
    assert_eq!(submit(signer), Err(BlockRejection::Sequencing));
    assert!(!importer.is_queued(1));

    importer
        .sequencer_state()
        .new_status(SequencerStatus::Following);
    let other = follower().address();
    assert_eq!(submit(other), Err(BlockRejection::UntrustedSigner));
    assert!(!importer.is_queued(1));
    assert_eq!(submit(signer), Ok(Admission::Queued));
    assert!(importer.is_queued(1));
}

#[tokio::test]
async fn importer_drops_queued_blocks_once_sequencing() {
    let chain = build_chain(4).await;
    let node = Node::follower(&chain[..2], SequencerStatus::Following).await;
    let importer = &node.l2_state.block_importer;
    for block in &chain[2..] {
        assert!(
            node.receive_block(&new_block_msg(block, &sequencer()).await)
                .await
        );
    }

    node.set_status(SequencerStatus::Sequencing);
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 2);
    assert!(!importer.is_queued(3));
    assert!(!importer.is_queued(4));
    assert!(
        node.rollup
            .get_fee_config_by_block(chain[2].hash())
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
    let node = Node::follower(&chain, SequencerStatus::Following).await;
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

        let node = Node::new(&chain, SequencerStatus::Following, trusted, sequencer()).await;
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

        let node = Node::follower(&chain, status).await;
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

    node.change_leader(&follower());
    assert!(node.receive_block(&by_new_leader).await);

    let by_old_leader = new_block_msg(&chain[1], &sequencer()).await;
    assert!(!node.receive_block(&by_old_leader).await);
    assert_eq!(node.block_signature(&chain[1]).await, None);
}

async fn store_block_for_broadcast(node: &Node, block: &Block) {
    node.rollup
        .store_fee_config_by_block(block.hash(), FeeConfig::default())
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

    let msg = sent(node.next_block_message(1).await);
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

    assert!(matches!(node.next_block_message(1).await, Outgoing::Skip));
    assert_eq!(node.block_signature(&chain[0]).await, None);

    let stale = block_signature(&chain[0], &follower()).await;
    node.rollup
        .store_signature_by_block(chain[0].hash(), stale)
        .await
        .unwrap();
    assert!(matches!(node.next_block_message(1).await, Outgoing::Skip));

    let trusted = block_signature(&chain[0], &sequencer()).await;
    node.rollup
        .store_signature_by_block(chain[0].hash(), trusted)
        .await
        .unwrap();
    let msg = sent(node.next_block_message(1).await);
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
    let sealed = node.rollup.seal_next_batch(batch.clone(), stale).await;
    assert!(sealed.unwrap());

    let msg = sent(node.next_batch_message().await);
    assert_eq!(msg.batch().number, 1);
    assert_eq!(
        recover(&msg.signature, batch_hash(&CHAIN, &batch)),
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

    assert!(matches!(node.next_batch_message().await, Outgoing::Skip));
    assert_eq!(node.batch_signature(1).await, None);

    let node = Node::follower(&chain, SequencerStatus::Following).await;
    let trusted = batch_msg(batch.clone(), &sequencer()).await.signature;
    let sealed = node.rollup.seal_next_batch(batch, trusted).await;
    assert!(sealed.unwrap());
    let msg = sent(node.next_batch_message().await);
    assert_eq!(msg.signature, trusted);
}

async fn assert_batch_rejected(node: &Node, batch: Batch) {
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
    assert_batch_rejected(&node, batch_of(&chain, 0, 0, 1)).await;
    assert_eq!(
        node.rollup.get_block_numbers_by_batch(0).await.unwrap(),
        Some(vec![0])
    );

    let rollup = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
    node.rollup = rollup.clone();
    node.l2_state.store_rollup = rollup;
    assert_batch_rejected(&node, batch_of(&chain, 0, 1, 1)).await;
    assert!(!node.is_sealed(0).await);
}

#[tokio::test]
async fn batches_with_an_invalid_range_are_rejected() {
    let chain = build_chain(3).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;

    assert_batch_rejected(&node, batch_of(&chain, 1, 0, 2)).await;
    assert_batch_rejected(&node, batch_of(&chain, 1, 3, 2)).await;
    // Starts right after the genesis batch, so only the range check rejects it.
    assert_batch_rejected(&node, batch(1, 1, 0, chain[0].header.state_root)).await;
    // Not the next batch, so not checked against the previous one.
    assert_batch_rejected(&node, batch_of(&chain, 2, 0, 2)).await;
    assert_batch_rejected(&node, batch_of(&chain, 2, 3, 2)).await;
    // Leaves block 1 out.
    assert_batch_rejected(&node, batch_of(&chain, 1, 2, 3)).await;

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(1).await);
    // Overlaps the first batch.
    assert_batch_rejected(&node, batch_of(&chain, 2, 2, 3)).await;
    // Leaves block 3 out.
    assert_batch_rejected(&node, batch_of(&chain, 2, 4, 4)).await;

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
    let node = Node::follower(&chain, SequencerStatus::Following).await;
    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await)
            .await
    );

    assert_batch_rejected(&node, batch_of(&chain, 1, 1, 2)).await;
    assert_eq!(
        node.rollup.get_block_numbers_by_batch(1).await.unwrap(),
        Some(vec![1])
    );
}

#[tokio::test]
async fn a_batch_with_a_different_state_root_is_rejected() {
    let chain = build_chain(2).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;

    assert_batch_rejected(&node, batch(1, 1, 2, H256::random())).await;

    assert!(
        node.receive_batch(&batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await)
            .await
    );
    assert!(node.is_sealed(1).await);
}

#[tokio::test]
async fn a_batch_waits_for_its_blocks() {
    let chain = build_chain(3).await;
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;

    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    // Delivered again by another peer: not re-broadcast.
    assert!(!node.receive_batch(&msg).await);

    import_block(&node.blockchain, &node.store, chain[1].clone()).await;
    node.process_queued_batches().await;
    assert!(node.is_queued(1));
    assert!(!node.is_sealed(1).await);

    assert_eq!(node.batch_signature(1).await, None);

    import_block(&node.blockchain, &node.store, chain[2].clone()).await;
    node.process_queued_batches().await;
    assert!(!node.is_queued(1));
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(msg.signature));
}

#[tokio::test]
async fn an_invalid_queued_batch_does_not_block_the_queue() {
    let chain = build_chain(2).await;
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;

    let wrong_root = batch(1, 1, 2, H256::random());
    assert!(
        node.receive_batch(&batch_msg(wrong_root, &sequencer()).await)
            .await
    );
    assert!(node.is_queued(1));

    import_block(&node.blockchain, &node.store, chain[1].clone()).await;
    node.process_queued_batches().await;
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
    let node = Node::follower(&chain, SequencerStatus::Following).await;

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
    let node = Node::follower(&chain, SequencerStatus::Following).await;
    let genesis_root = node.store.get_block_header(0).unwrap().unwrap().state_root;
    let sealed = batch_msg(batch_of(&chain, 0, 0, 0), &sequencer()).await;
    assert_eq!(node.queue_batch(sealed), Admission::Refused);
    let queued = [
        // Starts right after the genesis batch, with a matching root: only its range is invalid.
        batch(1, 1, 0, genesis_root),
        batch_of(&chain, 2, 2, 2),
    ];
    for batch in queued {
        let msg = batch_msg(batch, &sequencer()).await;
        assert_eq!(node.queue_batch(msg), Admission::Queued);
    }

    node.process_queued_batches().await;
    assert!(!node.is_queued(1));
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);
    assert!(node.is_queued(2));

    let first = batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await;
    assert_eq!(node.queue_batch(first), Admission::Queued);
    node.process_queued_batches().await;
    assert!(node.is_sealed(1).await);
    assert!(node.is_sealed(2).await);
    assert!(node.l2_state.batch_queue.lock().is_empty());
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
}

#[tokio::test]
async fn batches_with_tampered_fields_are_rejected() {
    let chain = build_chain(2).await;
    // Block 2 is missing, so only the signature can catch a wrong state root.
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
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
        let mut batch = Batch::clone(msg.batch());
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
    let node = Node::follower(&chain, SequencerStatus::Following).await;
    let mut batch = batch_of(&chain, 1, 1, 1);
    batch.blobs_bundle.commitments = vec![[1; 48]];
    batch.blobs_bundle.proofs = vec![[2; 48]];
    let signed = batch_msg(batch, &sequencer()).await;

    let mut batch = Batch::clone(signed.batch());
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

    // The node relays the batch with the sequencer's signature, without the changed fields.
    let relayed = sent(node.next_batch_message().await);
    assert!(relayed.batch().blobs_bundle.commitments.is_empty());
    assert!(relayed.batch().blobs_bundle.proofs.is_empty());
    assert_eq!(relayed.signature, signed.signature);
}

#[tokio::test]
async fn nothing_is_sealed_after_a_batch_without_blocks() {
    let chain = build_chain(2).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;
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
        handle_batch_sealed(&node.store, SYNCED, &node.l2_state, &msg)
            .await
            .is_err()
    );
    assert!(!node.is_queued(2));
    assert!(!node.is_sealed(2).await);
    assert_eq!(node.batch_signature(2).await, None);

    assert_eq!(node.queue_batch(msg), Admission::Queued);
    assert!(
        process_batches_on_queue(&node.store, &node.l2_state)
            .await
            .is_err()
    );
    assert!(!node.is_sealed(2).await);
    assert_eq!(node.batch_signature(2).await, None);
}

#[tokio::test]
async fn contiguous_batches_are_sealed() {
    let chain = build_chain(4).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;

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
    assert!(node.l2_state.batch_queue.lock().is_empty());
    assert_eq!(node.rollup.get_batch_number().await.unwrap(), Some(3));
}

/// `msg` as a peer can send it: a batch signed by the sequencer, with L1 transactions the
/// signature doesn't cover.
fn encode_with_l1_transactions(msg: &BatchSealed, commit_tx: H256, verify_tx: H256) -> Vec<u8> {
    let batch = msg.batch();
    let mut encoded = vec![];
    Encoder::new(&mut encoded)
        .encode_field(&batch.number)
        .encode_field(&batch.first_block)
        .encode_field(&batch.last_block)
        .encode_field(&batch.state_root)
        .encode_field(&batch.l1_in_messages_rolling_hash)
        .encode_field(&batch.l2_in_message_rolling_hashes)
        .encode_field(&batch.non_privileged_transactions)
        .encode_field(&batch.l1_out_message_hashes)
        .encode_field(&batch.blobs_bundle.blobs)
        .encode_field(&batch.blobs_bundle.commitments)
        .encode_field(&batch.blobs_bundle.proofs)
        .encode_field(&commit_tx)
        .encode_field(&verify_tx)
        .encode_field(&msg.signature)
        .encode_field(&batch.balance_diffs)
        .finish();
    snappy_compress(encoded).unwrap()
}

fn database_path(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("rollup.db")
}

/// A rollup store in a new directory, which is deleted when the returned handle is dropped.
async fn sql_rollup_store() -> (StoreRollup, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let rollup = StoreRollup::new(&database_path(&dir), EngineTypeRollup::SQL).unwrap();
    rollup.init().await.unwrap();
    (rollup, dir)
}

#[tokio::test]
async fn l1_transactions_sent_by_a_peer_are_never_stored() {
    let chain = build_chain(1).await;
    let signed = batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await;
    let forged = encode_with_l1_transactions(&signed, H256([1; 32]), H256([2; 32]));
    let (sql, _dir) = sql_rollup_store().await;

    for rollup in [None, Some(sql)] {
        let mut node = Node::follower(&chain, SequencerStatus::Following).await;
        if let Some(rollup) = rollup {
            node.rollup = rollup.clone();
            node.l2_state.store_rollup = rollup;
        }
        let msg = BatchSealed::decode(&forged).unwrap();
        assert_eq!(msg.signature, signed.signature);
        assert!(node.receive_batch(&msg).await);
        assert!(node.is_sealed(1).await);
        assert_eq!(node.rollup.get_commit_tx_by_batch(1).await.unwrap(), None);
        assert_eq!(node.rollup.get_verify_tx_by_batch(1).await.unwrap(), None);
        // Nor relayed.
        let relayed = sent(node.next_batch_message().await);
        assert_eq!(relayed.batch().commit_tx, None);
        assert_eq!(relayed.batch().verify_tx, None);

        // The ones the node gets from L1 are kept.
        let commit_tx = H256([3; 32]);
        node.rollup
            .store_commit_tx_by_batch(1, commit_tx)
            .await
            .unwrap();
        assert_eq!(
            node.rollup.get_commit_tx_by_batch(1).await.unwrap(),
            Some(commit_tx)
        );
    }
}

#[tokio::test]
async fn messages_signed_for_another_chain_are_rejected() {
    let chain = build_chain(1).await;
    let batch = batch_of(&chain, 1, 1, 1);
    let other_chains = [
        ChainIdentity {
            chain_id: CHAIN.chain_id + 1,
            ..*CHAIN
        },
        ChainIdentity {
            genesis_hash: H256([1; 32]),
            ..*CHAIN
        },
    ];
    for other in other_chains {
        let block_preimage =
            new_block_signing_preimage(&other, &chain[0].header, &FeeConfig::default());
        let replayed = NewBlock {
            block: Arc::new(chain[0].clone()),
            signature: L2P2pSigner::sign(&sequencer(), block_preimage)
                .await
                .unwrap(),
            fee_config: FeeConfig::default(),
        };
        let node = Node::follower(&[], SequencerStatus::Following).await;
        assert!(!node.receive_block(&replayed).await, "{other:?}");
        assert!(!node.l2_state.block_importer.is_queued(1));

        let batch_preimage = batch_signing_preimage(&other, &batch);
        let signature = L2P2pSigner::sign(&sequencer(), batch_preimage)
            .await
            .unwrap();
        let node = Node::follower(&chain, SequencerStatus::Following).await;
        let replayed = BatchSealed::new(batch.clone(), signature);
        assert!(!node.receive_batch(&replayed).await, "{other:?}");
        assert!(!node.is_sealed(1).await);
    }
}

#[tokio::test]
async fn blocks_queued_from_a_former_leader_are_not_imported() {
    let chain = build_chain(3).await;
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
    // Waits for block 2.
    let by_old_leader = new_block_msg(&chain[2], &sequencer()).await;
    assert!(node.receive_block(&by_old_leader).await);

    node.change_leader(&follower());
    let by_new_leader = new_block_msg(&chain[1], &follower()).await;
    assert!(node.receive_block(&by_new_leader).await);
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 2);
    assert_eq!(node.block_signature(&chain[2]).await, None);
    let executed = node.store.get_block_header_by_hash(chain[2].hash());
    assert!(executed.unwrap().is_none());

    // The former leader's block doesn't keep the new leader's out.
    let by_new_leader = new_block_msg(&chain[2], &follower()).await;
    assert!(node.receive_block(&by_new_leader).await);
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 3);
    assert_eq!(
        node.block_signature(&chain[2]).await,
        Some(by_new_leader.signature)
    );
}

#[tokio::test]
async fn a_queued_block_from_a_former_leader_is_replaced() {
    let chain = build_chain(2).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    assert!(
        node.receive_block(&new_block_msg(&chain[1], &sequencer()).await)
            .await
    );

    node.change_leader(&follower());
    assert!(!node.l2_state.block_importer.is_queued(2));
    assert!(
        node.receive_block(&new_block_msg(&chain[1], &follower()).await)
            .await
    );
    assert!(node.l2_state.block_importer.is_queued(2));
}

/// The leader changes while one of its blocks is being executed.
#[tokio::test]
async fn a_block_executed_during_a_leader_change_does_not_become_canonical() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    assert!(node.receive_block(&msg).await);

    // `join!` polls the import first, up to where it waits for the execution.
    tokio::join!(node.import_queued_blocks(), async {
        assert!(!node.l2_state.block_importer.is_queued(1));
        node.change_leader(&follower());
    });
    assert_eq!(node.head(), 0);
    assert_eq!(node.block_signature(&chain[0]).await, None);
}

#[tokio::test]
async fn batches_queued_from_a_former_leader_are_not_sealed() {
    let chain = build_chain(2).await;
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
    let batch = batch_of(&chain, 1, 1, 2);
    assert!(
        node.receive_batch(&batch_msg(batch.clone(), &sequencer()).await)
            .await
    );
    assert!(node.is_queued(1));

    node.change_leader(&follower());
    import_block(&node.blockchain, &node.store, chain[1].clone()).await;
    node.process_queued_batches().await;
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, None);

    let by_new_leader = batch_msg(batch, &follower()).await;
    assert!(node.receive_batch(&by_new_leader).await);
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(by_new_leader.signature));
}

#[tokio::test]
async fn a_queued_batch_from_a_former_leader_is_replaced() {
    let chain = build_chain(2).await;
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
    let batch = batch_of(&chain, 1, 1, 2);
    assert!(
        node.receive_batch(&batch_msg(batch.clone(), &sequencer()).await)
            .await
    );

    node.change_leader(&follower());
    assert!(!node.is_queued(1));
    assert!(
        node.receive_batch(&batch_msg(batch, &follower()).await)
            .await
    );
    assert!(node.is_queued(1));
}

/// Keeps the rollup store in `dir` from being written until [`Self::unblock`].
struct BlockedWrites(SQLStore);

impl BlockedWrites {
    async fn new(dir: &tempfile::TempDir) -> Self {
        let database = SQLStore::new(database_path(dir)).unwrap();
        database.query("BEGIN IMMEDIATE", ()).await.unwrap();
        Self(database)
    }

    async fn unblock(self) {
        self.0.query("COMMIT", ()).await.unwrap();
    }
}

async fn wait_for_publication(node: &Node) {
    let started = async {
        while !node.trusted.is_publishing() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), started)
        .await
        .expect("nothing was published");
}

/// The leader changes after one of its blocks is executed and checked, and before it is canonical.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leader_change_waits_for_the_block_being_published() {
    let chain = build_chain(2).await;
    let (node, dir) = Node::follower_with_sql(&[]).await;
    for block in &chain {
        let msg = new_block_msg(block, &sequencer()).await;
        assert!(node.receive_block(&msg).await);
    }

    let writes = BlockedWrites::new(&dir).await;
    let (_, importing) = tokio::join!(
        async {
            wait_for_publication(&node).await;
            assert_eq!(node.head(), 0);
            assert!(!node.trusted.try_set(follower().address(), None));
            assert_eq!(node.head(), 0);
            writes.unblock().await;
        },
        tokio::spawn({
            let importer = node.l2_state.block_importer.clone();
            let (store, rollup) = (node.store.clone(), node.rollup.clone());
            let blockchain = node.blockchain.clone();
            async move {
                importer
                    .import_ready_blocks(&store, &blockchain, &rollup)
                    .await
            }
        })
    );
    importing.unwrap().unwrap();

    // The block that was being published is complete, and the next one wasn't imported.
    assert_eq!(node.head(), 1);
    assert!(node.block_signature(&chain[0]).await.is_some());
    assert_eq!(node.block_signature(&chain[1]).await, None);
    node.change_leader(&follower());
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 1);
}

/// The leader changes after one of its batches is checked, and before it is sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leader_change_waits_for_the_batch_being_sealed() {
    let chain = build_chain(2).await;
    let (node, dir) = Node::follower_with_sql(&chain).await;
    let first = batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await;
    let second = batch_msg(batch_of(&chain, 2, 2, 2), &sequencer()).await;
    for msg in [&first, &second] {
        assert_eq!(node.queue_batch(msg.clone()), Admission::Queued);
    }

    let writes = BlockedWrites::new(&dir).await;
    let (_, sealing) = tokio::join!(
        async {
            wait_for_publication(&node).await;
            assert!(!node.is_sealed(1).await);
            assert!(!node.trusted.try_set(follower().address(), None));
            assert!(!node.is_sealed(1).await);
            writes.unblock().await;
        },
        tokio::spawn({
            let (store, l2_state) = (node.store.clone(), node.l2_state.clone());
            async move { process_batches_on_queue(&store, &l2_state).await }
        })
    );
    sealing.unwrap().unwrap();

    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(first.signature));
    assert!(!node.is_sealed(2).await);
    node.change_leader(&follower());
    node.process_queued_batches().await;
    assert!(!node.is_sealed(2).await);
}

/// The fee config of a block is the sequencer's when it built the block. A follower updates its
/// own from L1 at other times.
#[tokio::test]
async fn blocks_are_executed_with_their_own_fee_config() {
    let fee_config = FeeConfig {
        base_fee_vault: Some(Address::repeat_byte(7)),
        ..Default::default()
    };
    let store = test_store().await;
    let blockchain = l2_blockchain(&store, fee_config);
    blockchain
        .add_transaction_to_pool(funded_account_transfer().await)
        .await
        .unwrap();
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = new_block(&blockchain, &store, &genesis).await;
    assert_eq!(block.body.transactions.len(), 1);
    let digest = new_block_signing_preimage(&CHAIN, &block.header, &fee_config);
    let msg = NewBlock {
        signature: L2P2pSigner::sign(&sequencer(), digest).await.unwrap(),
        block: Arc::new(block.clone()),
        fee_config,
    };

    let node = Node::follower(&[], SequencerStatus::Following).await;
    let current_fee_config = || {
        let BlockchainType::L2(l2_config) = &node.blockchain.options.r#type else {
            panic!("not an L2");
        };
        l2_config.fee_config.read().unwrap().to_vec()
    };
    assert_ne!(current_fee_config(), fee_config.to_vec());
    assert!(node.receive_block(&msg).await);
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 1);
    assert_eq!(node.fee_config(&block).await, Some(fee_config.to_vec()));
    assert_eq!(current_fee_config(), FeeConfig::default().to_vec());
}

/// Without its fee config, a canonical block can't be executed again or sent to peers. Nobody
/// sends it again either, so it has to be stored before the block is canonical.
#[tokio::test]
async fn a_block_is_not_canonical_before_its_metadata_is_stored() {
    let chain = build_chain(1).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    for table in ["fee_configs_by_hash", "block_signatures"] {
        for restart in [false, true] {
            let (mut node, dir) = Node::follower_with_sql(&[]).await;
            let path = database_path(&dir);
            let database = SQLStore::new(&path).unwrap();
            let drop_table = format!("DROP TABLE {table}");
            database.query(&drop_table, ()).await.unwrap();

            assert!(node.receive_block(&msg).await);
            node.l2_state
                .block_importer
                .import_ready_blocks(&node.store, &node.blockchain, &node.rollup)
                .await
                .unwrap_err();
            assert!(
                node.store
                    .get_block_header_by_hash(chain[0].hash())
                    .unwrap()
                    .is_some()
            );
            assert_eq!(node.head(), 0, "canonical without {table}");

            // Opening the database creates the missing table.
            SQLStore::new(&path).unwrap();
            if restart {
                // The queue is lost, and the peer sends the block again.
                node.l2_state.block_importer = L2BlockImporter::new(
                    SequencerState::from(SequencerStatus::Following),
                    node.trusted.clone(),
                );
                assert!(node.receive_block(&msg).await);
            }
            node.import_queued_blocks().await;
            assert_eq!(node.head(), 1);
            assert_eq!(node.block_signature(&chain[0]).await, Some(msg.signature));
            assert!(node.fee_config(&chain[0]).await.is_some());
        }
    }
}

/// The next block may take long to come, and peers don't send this one again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_is_imported_again_by_itself_if_its_metadata_could_not_be_stored() {
    let chain = build_chain(1).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    for table in ["fee_configs_by_hash", "block_signatures"] {
        let (mut node, dir) = Node::follower_with_sql(&[]).await;
        let path = database_path(&dir);
        let database = SQLStore::new(&path).unwrap();
        let drop_table = format!("DROP TABLE {table}");
        database.query(&drop_table, ()).await.unwrap();
        node.spawn_importer();

        assert!(node.receive_block(&msg).await);
        let failed = async {
            // The block is executed before its metadata is stored.
            let executed = || node.store.get_block_header_by_hash(chain[0].hash());
            while executed().unwrap().is_none() || !node.l2_state.block_importer.is_queued(1) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), failed)
            .await
            .expect("the block isn't kept");
        assert_eq!(node.head(), 0, "canonical without {table}");

        // Opening the database creates the missing table.
        SQLStore::new(&path).unwrap();
        node.wait_for_head(1).await;
        assert_eq!(node.block_signature(&chain[0]).await, Some(msg.signature));
        assert!(node.fee_config(&chain[0]).await.is_some());
    }
}

/// The follower can't read L1 for a while, so it stops trusting the leader. The leader goes on,
/// and sends each block and batch once per connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_recovers_what_it_dropped_while_it_did_not_trust_the_leader() {
    let chain = build_chain(6).await;
    let mut leader = Node::new(
        &chain[..2],
        SequencerStatus::Sequencing,
        Some(sequencer().address()),
        sequencer(),
    )
    .await;
    leader.l2_state.latest_block_sent = 0;
    let mut follower = Node::follower(&[], SequencerStatus::Following).await;
    follower.spawn_importer();
    let produce = async |leader: &Node, blocks: &[Block], batch: Batch| {
        for block in blocks {
            import_block(&leader.blockchain, &leader.store, block.clone()).await;
        }
        for number in batch.first_block..=batch.last_block {
            let hash = leader.store.get_canonical_block_hash(number).await.unwrap();
            leader
                .rollup
                .store_fee_config_by_block(hash.unwrap(), FeeConfig::default())
                .await
                .unwrap();
        }
        leader.rollup.seal_batch(batch).await.unwrap();
    };
    produce(&leader, &[], batch_of(&chain, 1, 1, 2)).await;
    leader.send_new_messages(&follower).await;
    follower.wait_for_head(2).await;

    follower.stop_trusting();
    produce(&leader, &chain[2..4], batch_of(&chain, 2, 3, 4)).await;
    leader.send_new_messages(&follower).await;
    assert!(!follower.start_over(), "they would be dropped again");

    follower.trust_again();
    produce(&leader, &chain[4..], batch_of(&chain, 3, 5, 6)).await;
    leader.send_new_messages(&follower).await;
    assert!(follower.l2_state.block_importer.is_queued(6));
    assert_eq!(follower.head(), 2, "blocks 3 and 4 won't come again");

    assert!(follower.start_over());
    let head = follower.store.get_block_header(2).unwrap().unwrap();
    let head = peer_head_on_local_chain(&leader.store, Some(2), head.hash());
    leader.l2_state.latest_block_sent = head.unwrap().unwrap();
    leader.l2_state.latest_batch_sent = 0;
    leader.send_new_messages(&follower).await;
    follower.wait_for_head(6).await;
    follower.process_queued_batches().await;
    assert!(follower.is_sealed(3).await);
    assert!(!follower.start_over(), "nothing else was dropped");
}

/// What was already accepted doesn't have to be sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_wait_for_the_leader_to_be_trusted_again() {
    let chain = build_chain(2).await;
    let mut node = Node::follower(&[], SequencerStatus::Following).await;
    let blocks = [
        new_block_msg(&chain[0], &sequencer()).await,
        new_block_msg(&chain[1], &sequencer()).await,
    ];
    let batch = batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await;
    assert!(node.receive_batch(&batch).await);
    let importer = node.l2_state.block_importer.clone();
    for block in blocks {
        assert!(node.receive_block(&block).await);
    }

    node.stop_trusting();
    node.import_queued_blocks().await;
    node.process_queued_batches().await;
    assert_eq!(node.head(), 0);

    node.trust_again();
    assert!(importer.is_queued(1) && importer.is_queued(2));
    assert!(node.is_queued(1));
    assert!(!node.start_over());
    node.import_queued_blocks().await;
    node.process_queued_batches().await;
    assert_eq!(node.head(), 2);
    assert!(node.is_sealed(1).await);
}

/// Nothing else tells the importer that it can go on.
#[tokio::test]
async fn the_importer_goes_on_by_itself_once_the_leader_is_trusted_again() {
    let chain = build_chain(1).await;
    let mut node = Node::follower(&[], SequencerStatus::Following).await;
    node.spawn_importer();
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    // The importer runs on this same thread, so it finds the block when nobody is trusted.
    let importer = &node.l2_state.block_importer;
    let admission = importer.submit(0, msg, sequencer().address());
    node.stop_trusting();
    assert_eq!(admission, Ok(Admission::Queued));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(node.head(), 0);

    node.trust_again();
    node.wait_for_head(1).await;
}

/// Trusts a signer when it is woken, on the thread that wakes it.
struct TrustOnWake(TrustedSequencer, Address);

impl std::task::Wake for TrustOnWake {
    fn wake(self: Arc<Self>) {
        assert!(self.0.try_set(self.1, None));
    }
}

/// The importer looks for the next block first, and then decides what to wait for.
#[tokio::test]
async fn the_importer_goes_on_if_the_leader_is_trusted_again_before_it_sleeps() {
    let chain = build_chain(1).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    let mut node = Node::follower(&[], SequencerStatus::Following).await;
    node.spawn_importer();
    let importer = node.l2_state.block_importer.clone();
    // It runs on this same thread, so it is waiting for the first block after this.
    importer.room_freed().await;

    let leader = sequencer().address();
    assert_eq!(importer.submit(0, msg, leader), Ok(Admission::Queued));
    node.stop_trusting();
    // It tells that there is room right after it finds that nobody is trusted.
    let mut looked_for_the_block = std::pin::pin!(importer.room_freed());
    let waker = Arc::new(TrustOnWake(node.trusted.clone(), leader)).into();
    let mut context = std::task::Context::from_waker(&waker);
    assert!(
        looked_for_the_block
            .as_mut()
            .poll(&mut context)
            .is_pending()
    );
    assert_eq!(node.trusted.address(), None);

    node.wait_for_head(1).await;
}

/// The trust can end while a block is being executed too.
#[tokio::test]
async fn a_block_executed_while_the_trust_ends_is_kept() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    assert!(node.receive_block(&msg).await);

    // `join!` polls the import first, up to where it waits for the execution.
    tokio::join!(node.import_queued_blocks(), async {
        node.stop_trusting();
    });
    assert_eq!(node.head(), 0);

    node.trust_again();
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 1);
}

/// The same happens with the first messages of a new leader, if they come before L1 is checked,
/// and with the ones that come while the node isn't following the leader yet.
#[tokio::test]
async fn a_connection_starts_over_once_the_node_accepts_what_it_dropped() {
    let chain = build_chain(2).await;
    let block = new_block_msg(&chain[1], &sequencer()).await;
    let batch = batch_msg(batch_of(&chain, 1, 1, 2), &sequencer()).await;
    for is_block in [true, false] {
        let receive = async |node: &Node, synced: bool| {
            let accepted = if is_block {
                handle_new_block(&node.store, synced, &node.l2_state, &block).await
            } else {
                handle_batch_sealed(&node.store, synced, &node.l2_state, &batch).await
            };
            assert!(!accepted.unwrap());
        };
        let is_missed = |node: &Node, synced| node.l2_state.has_missed_messages(synced);
        let node = async || Node::follower(&chain[..1], SequencerStatus::Following).await;

        let by_a_new_leader = node().await;
        by_a_new_leader.change_leader(&follower());
        receive(&by_a_new_leader, SYNCED).await;
        assert!(!is_missed(&by_a_new_leader, SYNCED));
        by_a_new_leader.change_leader(&sequencer());
        assert!(is_missed(&by_a_new_leader, SYNCED));

        let while_syncing = node().await;
        receive(&while_syncing, !SYNCED).await;
        assert!(!is_missed(&while_syncing, !SYNCED));
        assert!(is_missed(&while_syncing, SYNCED));
        while_syncing.stop_trusting();
        assert!(!is_missed(&while_syncing, SYNCED));

        let while_sequencing = node().await;
        while_sequencing.set_status(SequencerStatus::Sequencing);
        receive(&while_sequencing, SYNCED).await;
        assert!(!is_missed(&while_sequencing, SYNCED));
        while_sequencing.set_status(SequencerStatus::Following);
        assert!(is_missed(&while_sequencing, SYNCED));
    }

    // Peers also relay to a sequencing node what it has sent them.
    let node = Node::follower(&chain, SequencerStatus::Sequencing).await;
    node.rollup
        .seal_batch(batch_of(&chain, 1, 1, 2))
        .await
        .unwrap();
    assert!(!node.receive_block(&block).await);
    assert!(!node.receive_batch(&batch).await);
    node.set_status(SequencerStatus::Following);
    assert!(!node.l2_state.has_missed_messages(SYNCED));
}

/// A block that waits for room was accepted when it came, but it may not be once there is room.
#[tokio::test]
async fn a_connection_starts_over_for_a_block_whose_signer_changed_while_it_waited() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let lookahead = QueueLimits::default().lookahead;
    for number in [1, lookahead] {
        let msg = block_at(&chain[0], number).await;
        assert!(node.receive_block(&msg).await);
    }

    let next = block_at(&chain[0], lookahead + 1).await;
    let (accepted, ()) = tokio::join!(node.receive_block(&next), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        node.change_leader(&follower());
        node.import_queued_blocks().await;
    });

    assert!(!accepted);
    assert!(!node.l2_state.has_missed_messages(SYNCED));
    node.trust_again();
    assert!(node.l2_state.has_missed_messages(SYNCED));
}

/// The leader can be trusted again at any time, also while a block of it is being dropped.
#[tokio::test]
async fn a_block_is_queued_or_missed_however_the_trust_changes_meanwhile() {
    let chain = build_chain(1).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    let [leader, other] = [sequencer(), follower()].map(|signer| signer.address());
    for _ in 0..300 {
        let node = Node::follower(&[], SequencerStatus::Following).await;
        let done = Arc::new(AtomicBool::new(false));
        let changes = std::thread::spawn({
            let (trusted, done) = (node.trusted.clone(), done.clone());
            move || {
                while !done.load(Ordering::Relaxed) {
                    assert!(trusted.try_set(other, None));
                    assert!(trusted.try_set(leader, None));
                }
            }
        });
        // Not in another executor: the runtime of the test can put off waking the future until it
        // runs again, which would be never.
        let accepted = handle_new_block(&node.store, SYNCED, &node.l2_state, &msg).await;
        done.store(true, Ordering::Relaxed);
        changes.join().unwrap();
        let accepted = accepted.unwrap();

        assert_eq!(node.l2_state.block_importer.is_queued(1), accepted);
        assert_eq!(node.l2_state.has_missed_messages(SYNCED), !accepted);
    }
}

/// Leaders can change more than once before the node trusts one whose messages it dropped.
#[tokio::test]
async fn a_connection_starts_over_for_any_of_the_leaders_it_dropped_messages_of() {
    let chain = build_chain(2).await;
    let block = &chain[1];
    let batch = batch_of(&chain, 1, 1, 2);
    let leaders = [1, 2, 3].map(|key| {
        let key = SecretKey::from_slice(&[key; 32]).unwrap();
        Signer::from(LocalSigner::new(key))
    });
    for blocks in [[true, true], [true, false], [false, true], [false, false]] {
        let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
        node.stop_trusting();
        for (leader, is_block) in leaders.iter().zip(blocks) {
            let accepted = if is_block {
                node.receive_block(&new_block_msg(block, leader).await)
                    .await
            } else {
                node.receive_batch(&batch_msg(batch.clone(), leader).await)
                    .await
            };
            assert!(!accepted);
        }
        for (leader, is_missed) in leaders.iter().zip([true, true, false]) {
            assert!(!node.l2_state.has_missed_messages(SYNCED));
            node.change_leader(leader);
            assert_eq!(node.l2_state.has_missed_messages(SYNCED), is_missed);
            node.stop_trusting();
        }
    }
}

/// A canonical block can be stored without its body. A batch with it can't be proven or sent.
#[tokio::test]
async fn a_block_without_its_body_is_not_stored() {
    let chain = build_chain(3).await;
    for (incomplete, is_queued) in [
        (&chain[1], false),
        (&chain[1], true),
        (&chain[2], false),
        (&chain[2], true),
    ] {
        let number = incomplete.header.number;
        let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
        let msg = new_block_msg(incomplete, &sequencer()).await;
        if is_queued {
            // It is still there when the chain gets to it in another way.
            assert!(node.receive_block(&msg).await);
        }
        if number == 2 {
            node.store.add_block(chain[2].clone()).await.unwrap();
        } else {
            import_block(&node.blockchain, &node.store, chain[1].clone()).await;
        }
        node.store_header_only(incomplete, &chain[2]).await;

        let batch = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
        assert!(node.receive_batch(&batch).await);
        node.process_queued_batches().await;
        assert!(!node.is_sealed(1).await, "without block {number}");
        assert!(node.is_queued(1));

        assert_eq!(node.l2_state.block_importer.is_queued(number), is_queued);
        assert!(node.receive_block(&msg).await);
        let body = node.store.get_block_body(number).await.unwrap();
        assert_eq!(body.as_ref(), Some(&incomplete.body));
        assert_eq!(node.block_signature(incomplete).await, Some(msg.signature));
        assert!(node.fee_config(incomplete).await.is_some());
        assert_eq!(node.head(), 3);
        node.process_queued_batches().await;
        assert!(node.is_sealed(1).await);

        assert!(!node.receive_block(&msg).await, "it is stored already");
    }
}

/// Peers sent it on connections where they won't send it again, and it can have come from any.
#[tokio::test]
async fn what_was_queued_before_sequencing_is_asked_for_again() {
    let chain = build_chain(3).await;
    let block = new_block_msg(&chain[2], &sequencer()).await;
    let batch = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
    for (has_block, has_batch) in [(false, false), (true, false), (false, true)] {
        let mut node = Node::follower(&chain[..1], SequencerStatus::Following).await;
        if has_block {
            assert!(node.receive_block(&block).await);
        }
        if has_batch {
            assert!(node.receive_batch(&batch).await);
        }
        let other_connection = node.new_connection();

        assert!(node.l2_state.sequencer_state().stop_peer_work());
        node.import_queued_blocks().await;
        node.process_queued_batches().await;
        assert!(!node.l2_state.block_importer.is_queued(3));
        assert!(!node.is_queued(1));
        node.set_status(SequencerStatus::Sequencing);
        assert!(!node.l2_state.has_missed_messages(SYNCED));

        node.set_status(SequencerStatus::Following);
        let is_lost = has_block || has_batch;
        assert_eq!(other_connection.has_missed_messages(SYNCED), is_lost);
        assert_eq!(node.start_over(), is_lost);
        assert!(!node.start_over(), "once is enough");
    }
}

/// A block with the parent and the state of `block`, and a message with it and this fee config.
async fn replacement_of(block: &Block, fee_config: FeeConfig) -> (Block, NewBlock) {
    let mut replacement = block.clone();
    replacement.header.hash = Default::default();
    replacement.header.extra_data = b"other"[..].into();
    let preimage = new_block_signing_preimage(&CHAIN, &replacement.header, &fee_config);
    let msg = NewBlock {
        signature: L2P2pSigner::sign(&sequencer(), preimage).await.unwrap(),
        block: Arc::new(replacement.clone()),
        fee_config,
    };
    (replacement, msg)
}

fn fee_config_with_vault(byte: u8) -> FeeConfig {
    FeeConfig {
        base_fee_vault: Some(Address::repeat_byte(byte)),
        ..Default::default()
    }
}

/// The importer replaces a canonical block without a body while the body comes from a peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_block_and_the_one_that_it_replaces_do_not_mix_their_fee_configs() {
    let chain = build_chain(2).await;
    let incomplete = &chain[1];
    let incomplete_msg = new_block_msg(incomplete, &sequencer()).await;
    let fee_config = fee_config_with_vault(7);
    let (replacement, replacement_msg) = replacement_of(incomplete, fee_config).await;

    for is_import_first in [true, false] {
        let (node, dir) = Node::follower_with_sql(&chain[..1]).await;
        assert!(node.receive_block(&replacement_msg).await);
        let mut importing = Box::pin({
            let importer = node.l2_state.block_importer.clone();
            let (store, rollup) = (node.store.clone(), node.rollup.clone());
            let blockchain = node.blockchain.clone();
            async move {
                importer
                    .import_ready_blocks(&store, &blockchain, &rollup)
                    .await
            }
        });
        // It takes the block and starts to execute it. It doesn't go on until it is polled again.
        assert!(futures::poll!(&mut importing).is_pending());
        node.store_header_only(incomplete, incomplete).await;
        let completing = {
            let (store, l2_state) = (node.store.clone(), node.l2_state.clone());
            let msg = incomplete_msg.clone();
            async move { handle_new_block(&store, SYNCED, &l2_state, &msg).await }
        };

        // Whichever is first is stopped when it writes, and the other one gets as far as it can.
        let writes = BlockedWrites::new(&dir).await;
        let (importing, completing) = if is_import_first {
            let importing = tokio::spawn(importing);
            wait_for_publication(&node).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            (importing, tokio::spawn(completing))
        } else {
            let completing = tokio::spawn(completing);
            wait_for_publication(&node).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            (tokio::spawn(importing), completing)
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        writes.unblock().await;
        importing.await.unwrap().unwrap();
        completing.await.unwrap().unwrap();

        let canonical = node.store.get_canonical_block_hash(2).await.unwrap();
        assert_eq!(canonical, Some(replacement.hash()));
        assert_eq!(
            node.fee_config(&replacement).await,
            Some(fee_config.to_vec())
        );
        let signature = node.block_signature(&replacement).await;
        assert_eq!(signature, Some(replacement_msg.signature));
        // Each one keeps its own.
        assert_eq!(
            node.fee_config(incomplete).await,
            Some(FeeConfig::default().to_vec())
        );
    }
}

/// The body of a block can come after another one replaced it. The peer doesn't send it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_that_is_not_canonical_any_more_is_imported_as_any_other() {
    let chain = build_chain(2).await;
    let [first, incomplete] = &chain[..] else {
        panic!("two blocks");
    };
    let (node, dir) = Node::follower_with_sql(&chain[..1]).await;
    node.store_header_only(incomplete, incomplete).await;
    let msg = new_block_msg(incomplete, &sequencer()).await;

    let writes = BlockedWrites::new(&dir).await;
    let completing = tokio::spawn({
        let (store, l2_state) = (node.store.clone(), node.l2_state.clone());
        let msg = msg.clone();
        async move { handle_new_block(&store, SYNCED, &l2_state, &msg).await }
    });
    wait_for_publication(&node).await;
    // The chain goes back to the block before.
    node.store
        .forkchoice_update(vec![], 1, first.hash(), None, None)
        .await
        .unwrap();
    writes.unblock().await;

    assert!(completing.await.unwrap().unwrap());
    assert!(node.l2_state.block_importer.is_queued(2));
    node.import_queued_blocks().await;
    assert_eq!(node.head(), 2);
    let canonical = node.store.get_canonical_block_hash(2).await.unwrap();
    assert_eq!(canonical, Some(incomplete.hash()));
}

/// A competing writer must wait for the importer to publish or undo its speculative
/// state. After failure or cancellation the other block must be executable and keep
/// its own fee configuration, even if the importer already persisted metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_block_that_is_not_published_does_not_change_the_canonical_one() {
    let chain = build_chain(2).await;
    let canonical = &chain[1];
    let [own, other] = [1, 7].map(fee_config_with_vault);
    let (replacement, msg) = replacement_of(canonical, other).await;

    #[derive(Debug, PartialEq)]
    enum Failure {
        Signature,
        ForkChoice,
        NodeStops,
        None,
    }
    for failure in [
        Failure::Signature,
        Failure::ForkChoice,
        Failure::NodeStops,
        Failure::None,
    ] {
        let (mut node, dir) = Node::follower_with_sql(&[]).await;
        let chain_path = dir.path().join("chain");
        node.store = open_test_store(&chain_path, EngineType::EthrexDbPureRust).await;
        node.blockchain = l2_blockchain(&node.store, FeeConfig::default());
        import_block(&node.blockchain, &node.store, chain[0].clone()).await;
        let stored = node.rollup.store_fee_config_by_block(canonical.hash(), own);
        stored.await.unwrap();
        let database = SQLStore::new(database_path(&dir)).unwrap();
        if failure == Failure::Signature {
            let trigger = "CREATE TRIGGER fails BEFORE INSERT ON block_signatures
                           BEGIN SELECT RAISE(ABORT, 'fails'); END";
            database.query(trigger, ()).await.unwrap();
        }

        // It stops once the block is executed, when it writes to the rollup store.
        assert!(node.receive_block(&msg).await);
        let writes = BlockedWrites::new(&dir).await;
        let importing = tokio::spawn({
            let importer = node.l2_state.block_importer.clone();
            let (store, rollup) = (node.store.clone(), node.rollup.clone());
            let blockchain = node.blockchain.clone();
            async move {
                importer
                    .import_ready_blocks(&store, &blockchain, &rollup)
                    .await
            }
        });
        wait_for_publication(&node).await;
        if failure == Failure::ForkChoice {
            // A block that isn't stored can't be the head.
            node.store.flush_block_data_for_test().unwrap();
            let head = replacement.hash();
            let updated = node
                .store
                .forkchoice_update(vec![(2, head)], 2, head, None, None);
            updated.await.unwrap();
            node.store.remove_block(2).await.unwrap();
            let head = chain[0].hash();
            let updated = node.store.forkchoice_update(vec![], 1, head, None, None);
            updated.await.unwrap();
        }
        // Use the same exclusion as a competing L1 fetch. A direct pipeline
        // call here would bypass the lock and execute on a speculative sibling.
        {
            // Drop the pending probe at the end of select: after success the
            // importer reacquires this lock to inspect the next queue entry.
            tokio::select! {
                biased;
                result = node.store.lock_l2_publication() => panic!("publication was not serialized: {result:?}"),
                () = tokio::task::yield_now() => {}
            }
            let fork_choice = match failure {
                Failure::NodeStops => Some(node.store.lock_fcu().await),
                _ => None,
            };
            writes.unblock().await;
            if failure == Failure::NodeStops {
                let is_stored = async {
                    while node.block_signature(&replacement).await.is_none() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(60), is_stored)
                    .await
                    .expect("it isn't stored before the fork choice");
                importing.abort();
                assert!(importing.await.unwrap_err().is_cancelled());
            } else {
                let imported = tokio::time::timeout(Duration::from_secs(30), importing)
                    .await
                    .expect("importer did not finish")
                    .unwrap();
                assert_eq!(imported.is_ok(), failure == Failure::None, "{failure:?}");
            }
            drop(fork_choice);
            let publication =
                tokio::time::timeout(Duration::from_secs(10), node.store.lock_l2_publication())
                    .await
                    .expect("publication lock was not released")
                    .unwrap();
            if failure == Failure::None {
                assert_eq!(
                    node.store.get_canonical_block_hash_sync(2).unwrap(),
                    Some(replacement.hash())
                );
            } else {
                assert_eq!(node.head(), 1, "{failure:?}");
                assert_eq!(
                    node.store.inline_merkle_v2_head_block().unwrap().1,
                    chain[0].hash(),
                    "{failure:?}"
                );
                import_block(&node.blockchain, &node.store, canonical.clone()).await;
            }
            drop(publication);
        }
        node.store.flush_block_data_for_test().unwrap();
        drop((node, database));

        let store = open_test_store(&chain_path, EngineType::EthrexDbPureRust).await;
        let rollup = StoreRollup::new(&database_path(&dir), EngineTypeRollup::SQL).unwrap();
        rollup.init().await.unwrap();
        let fee_config = async |hash| {
            let stored = rollup.get_fee_config_by_block(hash).await.unwrap();
            stored.map(|fee_config| fee_config.to_vec())
        };
        // What came with the block is there, so it could have been taken for the canonical one's.
        assert_eq!(
            fee_config(replacement.hash()).await,
            Some(other.to_vec()),
            "{failure:?}"
        );
        let (expected, expected_fee_config) = match failure {
            Failure::None => (&replacement, other),
            _ => (canonical, own),
        };
        let head = store.get_canonical_block_hash(2).await.unwrap().unwrap();
        assert_eq!(head, expected.hash(), "{failure:?}");
        assert_eq!(store.get_latest_block_number().unwrap(), 2);
        assert_eq!(
            fee_config(head).await,
            Some(expected_fee_config.to_vec()),
            "{failure:?}"
        );
    }
}

/// Blocks synced from L1 come without their fee config, which the signature covers.
#[tokio::test]
async fn a_block_without_a_fee_config_does_not_hold_back_the_next_ones() {
    let chain = build_chain(2).await;
    let node = Node::new(
        &chain,
        SequencerStatus::Sequencing,
        Some(sequencer().address()),
        sequencer(),
    )
    .await;
    store_block_for_broadcast(&node, &chain[1]).await;

    assert!(matches!(node.next_block_message(1).await, Outgoing::Skip));
    let msg = sent(node.next_block_message(2).await);
    assert_eq!(msg.block.hash(), chain[1].hash());
}

#[tokio::test]
async fn batches_with_too_many_blocks_are_rejected() {
    let chain = build_chain(1).await;
    let node = Node::follower(&chain, SequencerStatus::Following).await;
    // Not the next batch, so its blocks aren't looked up.
    for last in [MAX_BLOCKS_PER_BATCH + 2, u64::MAX] {
        assert_batch_rejected(&node, batch_of(&chain, 2, 2, last)).await;
    }

    let largest = batch_of(&chain, 2, 2, MAX_BLOCKS_PER_BATCH + 1);
    let msg = batch_msg(largest, &sequencer()).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(2));

    // Queued without the check.
    let too_large = batch_msg(batch_of(&chain, 1, 1, u64::MAX), &sequencer()).await;
    assert_eq!(node.queue_batch(too_large), Admission::Queued);
    node.process_queued_batches().await;
    assert!(!node.is_queued(1));
    assert!(!node.is_sealed(1).await);
}

#[tokio::test]
async fn a_batch_waits_for_the_blocks_before_its_last_one() {
    let chain = build_chain(3).await;
    let node = Node::follower(&chain[..1], SequencerStatus::Following).await;
    for block in &chain[1..] {
        node.blockchain
            .add_block_pipeline(block.clone(), None)
            .unwrap();
    }
    let make_canonical = async |blocks: &[Block]| {
        let blocks = blocks
            .iter()
            .map(|block| (block.header.number, block.hash()))
            .collect();
        node.store
            .forkchoice_update(blocks, 3, chain[2].hash(), None, None)
            .await
            .unwrap();
    };
    // Block 2 isn't in the canonical chain yet.
    make_canonical(&chain[2..]).await;
    assert!(node.store.get_block_header(2).unwrap().is_none());

    let msg = batch_msg(batch_of(&chain, 1, 1, 3), &sequencer()).await;
    assert!(node.receive_batch(&msg).await);
    assert!(node.is_queued(1));
    assert!(!node.is_sealed(1).await);

    make_canonical(&chain[1..]).await;
    node.process_queued_batches().await;
    assert!(node.is_sealed(1).await);
}

/// A block signed by the sequencer whose number is `number`, with the body of `block`.
async fn block_at(block: &Block, number: u64) -> NewBlock {
    let mut block = block.clone();
    block.header = BlockHeader {
        number,
        hash: Default::default(),
        ..block.header
    };
    new_block_msg(&block, &sequencer()).await
}

#[tokio::test]
async fn blocks_far_ahead_are_not_queued() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let limits = QueueLimits::default();
    for number in [limits.lookahead + 1, 1_000_000, u64::MAX] {
        assert!(!node.receive_block(&block_at(&chain[0], number).await).await);
        assert!(!node.l2_state.block_importer.is_queued(number));
    }

    // Block 1 is missing, so none of these can be imported.
    for number in (2..=limits.lookahead).rev() {
        node.receive_block(&block_at(&chain[0], number).await).await;
    }
    let queued = (1..=limits.lookahead)
        .filter(|&number| node.l2_state.block_importer.is_queued(number))
        .collect::<Vec<_>>();
    assert_eq!(queued, (2..=limits.items as u64 + 1).collect::<Vec<_>>());

    // The queue still takes the block it waits for.
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    assert!(node.receive_block(&msg).await);
    assert!(node.l2_state.block_importer.is_queued(1));
}

#[tokio::test]
async fn batches_far_ahead_are_not_queued() {
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let limits = QueueLimits::default();
    for number in [limits.lookahead + 1, 1_000_000, u64::MAX] {
        let msg = batch_msg(batch(number, 1, 1, H256::random()), &sequencer()).await;
        assert!(!node.receive_batch(&msg).await);
        assert!(!node.is_queued(number));
    }

    for number in (2..=limits.lookahead).rev() {
        let msg = batch_msg(batch(number, 1, 1, H256::random()), &sequencer()).await;
        node.receive_batch(&msg).await;
    }
    assert_eq!(node.l2_state.batch_queue.lock().len(), limits.items);
    assert!(node.is_queued(2));
    assert!(!node.is_queued(limits.items as u64 + 2));
}

/// Peers send each block once per connection, so a block that doesn't fit yet can't be dropped.
#[tokio::test]
async fn a_full_block_queue_holds_the_peer_back_until_an_import() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let lookahead = QueueLimits::default().lookahead;
    let first = new_block_msg(&chain[0], &sequencer()).await;
    assert!(node.receive_block(&first).await);
    assert!(
        node.receive_block(&block_at(&chain[0], lookahead).await)
            .await
    );

    let next = block_at(&chain[0], lookahead + 1).await;
    let (accepted, ()) = tokio::join!(node.receive_block(&next), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!node.l2_state.block_importer.is_queued(lookahead + 1));
        node.import_queued_blocks().await;
    });
    assert!(accepted);
    assert_eq!(node.head(), 1);
    assert!(node.l2_state.block_importer.is_queued(lookahead + 1));
}

#[tokio::test(start_paused = true)]
async fn a_peer_is_not_held_back_forever() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let lookahead = QueueLimits::default().lookahead;
    assert!(
        node.receive_block(&block_at(&chain[0], lookahead).await)
            .await
    );

    let next = block_at(&chain[0], lookahead + 1).await;
    let result = handle_new_block(&node.store, SYNCED, &node.l2_state, &next).await;
    assert!(matches!(result, Err(PeerConnectionError::L2QueueFull)));
}

/// Unlike a block, a batch can't wait: the blocks that make room for it may be behind it.
#[tokio::test]
async fn a_batch_that_does_not_fit_is_not_dropped_silently() {
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let lookahead = QueueLimits::default().lookahead;
    let last = batch_msg(batch(lookahead, 1, 1, H256::random()), &sequencer()).await;
    assert!(node.receive_batch(&last).await);

    let next = batch_msg(batch(lookahead + 1, 1, 1, H256::random()), &sequencer()).await;
    let result = handle_batch_sealed(&node.store, SYNCED, &node.l2_state, &next).await;
    assert!(matches!(result, Err(PeerConnectionError::L2QueueFull)));
}

#[tokio::test]
async fn a_batch_is_sent_after_its_blocks() {
    let chain = build_chain(2).await;
    let mut node = Node::new(
        &chain,
        SequencerStatus::Sequencing,
        Some(sequencer().address()),
        sequencer(),
    )
    .await;
    node.rollup
        .seal_batch(batch_of(&chain, 1, 1, 2))
        .await
        .unwrap();

    node.l2_state.latest_block_sent = 1;
    assert!(matches!(node.next_batch_message().await, Outgoing::Wait));
    node.l2_state.latest_block_sent = 2;
    assert_eq!(sent(node.next_batch_message().await).batch().number, 1);
}

/// Before the leader is known, a block or batch that can't be sent may turn out to be the
/// leader's, so it isn't skipped.
#[tokio::test]
async fn nothing_is_skipped_without_a_trusted_sequencer() {
    let chain = build_chain(1).await;
    let node = Node::new(&chain, SequencerStatus::Syncing, None, follower()).await;
    store_block_for_broadcast(&node, &chain[0]).await;
    node.rollup
        .seal_batch(batch_of(&chain, 1, 1, 1))
        .await
        .unwrap();
    assert!(matches!(node.next_block_message(1).await, Outgoing::Wait));
    assert!(matches!(node.next_batch_message().await, Outgoing::Wait));
}

/// Peers never get a sealed batch again, so sealing one without its signature would leave this
/// node unable to relay it.
#[tokio::test]
async fn a_batch_is_not_sealed_if_its_signature_is_not_stored() {
    let chain = build_chain(1).await;
    let (node, dir) = Node::follower_with_sql(&chain).await;
    let path = database_path(&dir);
    let database = SQLStore::new(&path).unwrap();
    database
        .query("DROP TABLE batch_signatures", ())
        .await
        .unwrap();

    let msg = batch_msg(batch_of(&chain, 1, 1, 1), &sequencer()).await;
    assert!(
        handle_batch_sealed(&node.store, SYNCED, &node.l2_state, &msg)
            .await
            .is_err()
    );
    assert!(!node.is_sealed(1).await);
    assert_eq!(node.rollup.get_batch_number().await.unwrap(), Some(0));

    // Opening the database creates the missing table. The batch is still queued.
    SQLStore::new(&path).unwrap();
    node.process_queued_batches().await;
    assert!(node.is_sealed(1).await);
    assert_eq!(node.batch_signature(1).await, Some(msg.signature));
}

#[tokio::test]
async fn a_signed_header_with_another_body_is_rejected() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    let mut block = chain[0].clone();
    block
        .body
        .transactions
        .push(Transaction::LegacyTransaction(Default::default()));
    let tampered = NewBlock {
        block: Arc::new(block),
        ..msg.clone()
    };

    assert!(!node.receive_block(&tampered).await);
    assert!(!node.l2_state.block_importer.is_queued(1));
    assert!(node.receive_block(&msg).await);
}

#[tokio::test]
async fn a_new_block_with_a_non_canonical_fee_config_is_not_decoded() {
    let chain = build_chain(1).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    let encode = |fee_config: Vec<u8>| {
        let mut encoded = vec![];
        Encoder::new(&mut encoded)
            .encode_field(&chain[0])
            .encode_field(&msg.signature)
            .encode_field(&fee_config)
            .finish();
        snappy_compress(encoded).unwrap()
    };

    let canonical = msg.fee_config.to_vec();
    assert_eq!(
        NewBlock::decode(&encode(canonical.clone()))
            .unwrap()
            .signature,
        msg.signature
    );
    let trailing_byte = [canonical.as_slice(), &[0]].concat();
    assert!(NewBlock::decode(&encode(trailing_byte)).is_err());
    let unknown_type = vec![0, 8];
    assert!(NewBlock::decode(&encode(unknown_type)).is_err());
}

#[tokio::test]
async fn sequencing_does_not_start_during_an_import() {
    let chain = build_chain(1).await;
    let node = Node::follower(&[], SequencerStatus::Following).await;
    let msg = new_block_msg(&chain[0], &sequencer()).await;
    assert!(node.receive_block(&msg).await);

    // `join!` polls the import first, up to where it waits for the execution.
    let state = node.l2_state.sequencer_state();
    tokio::join!(node.import_queued_blocks(), async {
        assert!(!state.stop_peer_work());
    });
    assert_eq!(node.head(), 1);
    assert!(state.stop_peer_work());
}

/// Signs as [`sequencer`] does, after another batch is sealed in place of the one to sign.
#[derive(Debug)]
struct SlowSigner(StoreRollup, Batch);

impl L2P2pSigner for SlowSigner {
    fn address(&self) -> Address {
        sequencer().address()
    }

    fn sign(&self, data: bytes::Bytes) -> L2P2pSignFuture<'_> {
        Box::pin(async move {
            self.0.seal_batch(self.1.clone()).await.unwrap();
            L2P2pSigner::sign(&sequencer(), data).await
        })
    }
}

/// The new batch can have the same blocks, state root and last block, and differ only in something else
/// that is signed.
#[tokio::test]
async fn a_batch_replaced_while_it_is_signed_is_not_sent() {
    let chain = build_chain(2).await;
    let leader = Some(sequencer().address());
    let replaced = Batch {
        last_block_hash: Some(chain[0].hash()),
        ..batch_of(&chain, 1, 1, 1)
    };
    let replacements = [
        Batch {
            last_block_hash: Some(chain[1].hash()),
            ..batch_of(&chain, 1, 1, 2)
        },
        Batch {
            l1_in_messages_rolling_hash: H256::repeat_byte(1),
            ..replaced.clone()
        },
        Batch {
            l2_in_message_rolling_hashes: vec![(1, H256::repeat_byte(1))],
            ..replaced.clone()
        },
        Batch {
            balance_diffs: vec![BalanceDiff {
                chain_id: 1.into(),
                value: 1.into(),
                value_per_token: Vec::new(),
                message_hashes: Vec::new(),
            }],
            ..replaced.clone()
        },
    ];
    for sealed in replacements {
        assert_ne!(batch_hash(&CHAIN, &sealed), batch_hash(&CHAIN, &replaced));
        for is_sql in [false, true] {
            let mut node =
                Node::new(&chain, SequencerStatus::Sequencing, leader, sequencer()).await;
            let (sql, _dir) = sql_rollup_store().await;
            if is_sql {
                node.rollup = sql.clone();
                node.l2_state.store_rollup = sql;
            }
            node.rollup.seal_batch(replaced.clone()).await.unwrap();
            let signer = node.l2_state.signer.clone();
            node.l2_state.signer = Arc::new(SlowSigner(node.rollup.clone(), sealed.clone()));

            assert!(matches!(node.next_batch_message().await, Outgoing::Wait));
            assert_eq!(node.batch_signature(1).await, None);

            node.l2_state.signer = signer;
            let msg = sent(node.next_batch_message().await);
            let digest = batch_hash(&CHAIN, &sealed);
            assert_eq!(batch_hash(&CHAIN, msg.batch()), digest);
            assert_eq!(Some(recover(&msg.signature, digest)), leader);
            assert_eq!(node.batch_signature(1).await, Some(msg.signature));
        }
    }
}
