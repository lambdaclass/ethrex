//! NativeBlockProducer actor — produces L2 blocks compatible with the
//! EXECUTE precompile on L1.
//!
//! Follows the same pattern as `payload_builder.rs` in the L2 stack, with one
//! ordering difference: the L1 messages are selected and their relayer txs are
//! built *before* the payload is created, because the L1-messages Merkle root is
//! seeded into the payload's `parent_beacon_block_root` at creation time.
//! 1. Select pending L1 messages and build their relayer txs (not via mempool)
//! 2. `create_payload` builds the block, seeding `parent_beacon_block_root` with
//!    the L1-messages Merkle root
//! 3. Relayer txs are executed first to guarantee L1 message inclusion, then
//!    remaining gas is filled from mempool txs
//! 4. `finalize_payload` computes state root and receipts
//! 5. Block is stored and fork choice is applied
//!
//! The key difference from the L2 payload builder: this uses `BlockchainType::L1`
//! (and thus `VMType::L1`), has no blob-size constraints, and handles L1 message
//! relay via Merkle proofs. Relayer txs bypass the mempool to ensure they always
//! get priority over regular transactions.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::payload::{BuildPayloadArgs, HeadTransaction, PayloadBuildContext};
use ethrex_blockchain::{Blockchain, fork_choice::apply_fork_choice, payload::create_payload};
use ethrex_common::types::{EIP1559Transaction, MempoolTransaction, Transaction, TxKind};
use ethrex_common::{Address, H256, U256};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_common::merkle_tree::{compute_merkle_proof, compute_merkle_root};
use ethrex_l2_common::messages::NATIVE_ROLLUP_L2_BRIDGE;
use ethrex_l2_rpc::signer::{Signable, Signer};
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_storage::Store;
use ethrex_vm::BlockExecutionResult;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, send_after},
};
use tracing::{debug, error, info, warn};

use super::types::L1Message;

/// Fixed gas the relayer tx reserves for `processL1Message`'s own body (nonce
/// check, Merkle-proof verification, event) on top of the forwarded
/// `msg.gas_limit`. Must match `RELAYER_GAS_BODY_ALLOWANCE` in `NativeRollup.sol`,
/// which caps `sendL1Message` so every accepted message stays includable.
pub const RELAYER_GAS_BODY_ALLOWANCE: u64 = 300_000;

/// Gas limit the producer assigns to the relayer tx that delivers an L1 message
/// with the given `msg_gas_limit`: the forwarded gas grossed up by the 63/64
/// call-gas rule, plus the body allowance. This is what the message actually
/// costs in an L2 block, so message selection must budget against it (not the
/// raw `gas_limit`), otherwise a message near the block ceiling becomes
/// un-includable and its deposit gets permanently stuck.
fn relayer_tx_gas_limit(msg_gas_limit: u64) -> u64 {
    msg_gas_limit
        .saturating_mul(64)
        .saturating_div(63)
        .saturating_add(RELAYER_GAS_BODY_ALLOWANCE)
}

/// The mempool txs a block build included, and those that failed in it: both leave the pool
/// once the block is canonical.
#[derive(Debug, Default)]
struct BuiltMempoolTxs {
    included: Vec<H256>,
    failed: Vec<H256>,
}

/// Configuration for the native block producer.
#[derive(Clone, Debug)]
pub struct NativeBlockProducerConfig {
    pub block_time_ms: u64,
    pub coinbase: Address,
    pub block_gas_limit: u64,
    pub chain_id: u64,
    /// Signer for the relayer that calls L2Bridge.processL1Message().
    pub relayer_signer: Signer,
}

#[derive(Debug, thiserror::Error)]
pub enum NativeBlockProducerError {
    #[error("Store error: {0}")]
    Store(#[from] ethrex_storage::error::StoreError),
    #[error("Chain error: {0}")]
    Chain(#[from] ethrex_blockchain::error::ChainError),
    #[error("Fork choice error: {0}")]
    ForkChoice(#[from] ethrex_blockchain::error::InvalidForkChoice),
    #[error("Evm error: {0}")]
    Evm(#[from] ethrex_vm::EvmError),
    #[error("VM error: {0}")]
    Vm(String),
    #[error("parent header not found in store")]
    MissingParentHeader,
    #[error("Encoding error: {0}")]
    Encoding(String),
    #[error("Internal error: {0}")]
    Internal(#[from] spawned_concurrency::error::ActorError),
    #[error("System time error: {0}")]
    SystemTime(#[from] std::time::SystemTimeError),
    #[error("Signer error: {0}")]
    Signer(String),
    #[error("Mempool error: {0}")]
    Mempool(String),
}

#[protocol]
pub trait NativeBlockProducerProtocol: Send + Sync {
    fn produce(&self) -> Result<(), ActorError>;
    fn enqueue_l1_messages(&self, messages: Vec<L1Message>) -> Result<(), ActorError>;
}

pub struct NativeBlockProducer {
    store: Store,
    config: NativeBlockProducerConfig,
    blockchain: Arc<Blockchain>,
    /// Queue of L1 messages waiting to be included in the next L2 block.
    /// Populated by the L1 watcher via `EnqueueL1Messages` messages.
    pending_l1_messages: VecDeque<L1Message>,
}

impl NativeBlockProducer {
    pub fn new(
        store: Store,
        config: NativeBlockProducerConfig,
        blockchain: Arc<Blockchain>,
    ) -> Self {
        Self {
            store,
            config,
            blockchain,
            pending_l1_messages: VecDeque::new(),
        }
    }

    /// Produce a single L2 block following the payload_builder.rs pattern.
    async fn produce_block(&mut self) -> Result<(), NativeBlockProducerError> {
        // 1. Select (without dequeuing) L1 messages that fit within the block gas
        //    limit. They are removed from the queue only after the block is stored
        //    and made canonical (step 10), so a failure in any intermediate step
        //    retries them instead of dropping them.
        let mut l1_messages = self.select_l1_messages_for_block();

        // 2.-7. Build the block. One whose access list goes past the EIP-7928 item cap
        //    is invalid, so it is built again, taking back each mempool tx that would
        //    take it there, and while the L1 messages alone do, with half of them.
        let mut take_back = false;
        let (context, built_txs) = loop {
            match self.build_block(&l1_messages, take_back).await {
                Err(NativeBlockProducerError::Chain(ChainError::InvalidBlock(
                    InvalidBlockError::BlockAccessListSizeExceeded { items, max_items },
                ))) if !take_back || !l1_messages.is_empty() => {
                    if take_back {
                        l1_messages.truncate(l1_messages.len() / 2);
                    }
                    take_back = true;
                    warn!(
                        "NativeBlockProducer: block access list of {items} items is past the \
                         limit of {max_items}, building the block again with {} L1 messages",
                        l1_messages.len()
                    );
                }
                built => break built?,
            }
        };
        let block_number = context.payload.header.number;

        // 8. Store block
        let block = context.payload;
        let account_updates = context.account_updates;

        let block_hash = block.hash();
        let execution_result = BlockExecutionResult {
            receipts: context.receipts,
            requests: Vec::new(),
            block_gas_used: block.header.gas_used,
            burned_fees: None,
            tx_gas_breakdowns: Vec::new(),
            precomputed_receipts_root_and_bloom: None,
        };

        let transactions_count = block.body.transactions.len();
        if self.store.is_inline_merkle_v2() {
            return Err(NativeBlockProducerError::Store(
                ethrex_storage::error::StoreError::Custom(
                    "NativeBlockProducer requires MPT state trie storage; EthrexDB hybrid backend is currently supported for L1 nodes only"
                        .to_string(),
                ),
            ));
        }

        let block_state_root = block.header.state_root;
        let v2_gen_before = self.store.inline_merkle_v2_generation();
        self.blockchain
            .apply_and_store_block(block, &account_updates, execution_result)?;

        struct V2SpeculativePublishGuard<'a> {
            store: &'a Store,
            v2_gen_before: u64,
            block_number: u64,
            block_hash: H256,
            block_state_root: H256,
            disarmed: bool,
        }
        impl Drop for V2SpeculativePublishGuard<'_> {
            fn drop(&mut self) {
                if self.disarmed || !self.store.is_inline_merkle_v2() {
                    return;
                }
                if self
                    .store
                    .get_canonical_block_hash_sync(self.block_number)
                    .ok()
                    .flatten()
                    == Some(self.block_hash)
                {
                    return;
                }
                if let Ok(_v2_guard) = self.store.lock_v2_branch_mutation()
                    && self.store.inline_merkle_v2_generation() == self.v2_gen_before
                {
                    let _ = self.store.rollback_inline_merkle_v2_if_head(
                        self.block_number,
                        self.block_hash,
                        self.block_state_root,
                    );
                }
            }
        }
        let mut v2_publish_guard = V2SpeculativePublishGuard {
            store: &self.store,
            v2_gen_before,
            block_number,
            block_hash,
            block_state_root,
            disarmed: false,
        };

        // 9. Apply fork choice
        apply_fork_choice(&self.store, block_hash, block_hash, block_hash, None).await?;
        v2_publish_guard.disarmed = true;

        // 10. The block is stored and canonical, so the L1 messages it consumed are
        //     now settled — remove exactly those (the front `n` we selected in step 1)
        //     from the queue. Draining only here, not at selection time, means any
        //     failure in the steps above leaves the messages queued for retry rather
        //     than dropping them; dropping would desync the producer from the
        //     contract's sequential `l1MessageIndex` and wedge the L1→L2 bridge.
        let consumed = l1_messages.len();
        self.pending_l1_messages.drain(..consumed);

        // 11. The mempool txs of the block, and those that failed in it, leave the pool only
        //     now: a block built again for the EIP-7928 item cap, or one that fails before it
        //     is canonical, leaves them in. A tx can fail on a block that is built again only
        //     because of a tx or L1 message the next build leaves out.
        for tx_hash in built_txs.included.iter().chain(&built_txs.failed) {
            self.blockchain.remove_transaction_from_pool(tx_hash)?;
        }

        info!(
            "NativeBlockProducer: produced block {} ({:?}) with {} txs, gas_used={}",
            block_number, block_hash, transactions_count, context.cumulative_gas_spent
        );

        Ok(())
    }

    /// Runs the calls that end a block, after its transactions, as the L1 builder and block
    /// import do: at the access list index after the last transaction (EIP-7928), the
    /// withdrawals, then the request system calls.
    fn close_block(
        &self,
        context: &mut PayloadBuildContext,
    ) -> Result<(), NativeBlockProducerError> {
        context.set_post_transaction_bal_index();
        self.blockchain.apply_withdrawals(context)?;
        self.blockchain.extract_requests(context)?;
        Ok(())
    }

    /// Whether the block, ended where it is, has an access list within the EIP-7928 item cap.
    fn ends_within_access_list_limit(
        &self,
        context: &PayloadBuildContext,
    ) -> Result<bool, NativeBlockProducerError> {
        let mut ended = context.clone();
        self.close_block(&mut ended)?;
        Ok(!ended.exceeds_block_access_list_limit())
    }

    /// Steps 1 to 7 of `produce_block`: the block with `l1_messages`, finalized, and the
    /// mempool txs it included and failed. With `take_back`, a mempool tx after which the
    /// block would end past the EIP-7928 item cap is taken back.
    async fn build_block(
        &self,
        l1_messages: &[L1Message],
        take_back: bool,
    ) -> Result<(PayloadBuildContext, BuiltMempoolTxs), NativeBlockProducerError> {
        // 1. Build the relayer txs of the L1 messages.
        let relayer_txs = if !l1_messages.is_empty() {
            debug!(
                "NativeBlockProducer: building relayer txs for {} L1 messages",
                l1_messages.len()
            );
            self.build_relayer_transactions(l1_messages).await?
        } else {
            VecDeque::new()
        };

        // 2. Create initial payload (same as L2 block producer)
        let head_header = {
            let current_block_number = self.store.get_latest_block_number()?;
            self.store
                .get_block_header(current_block_number)?
                .ok_or(NativeBlockProducerError::MissingParentHeader)?
        };
        let head_hash = head_header.hash();

        // Compute L1 messages Merkle root for parent_beacon_block_root.
        // This value will be stored by the EIP-4788 system contract during
        // block processing, making it accessible to L2 contracts via
        // BEACON_ROOTS_ADDRESS.
        let message_hashes: Vec<H256> = l1_messages.iter().map(L1Message::compute_hash).collect();
        let l1_merkle_root = compute_merkle_root(&message_hashes);

        let args = BuildPayloadArgs {
            parent: head_hash,
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            fee_recipient: self.config.coinbase,
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(l1_merkle_root),
            // EIP-7843: the L2 provides its own slot number (there is no CL). This
            // defaults to the block number — a monotonic value always available and
            // consistent with the RLP `Some` invariant on LStar blocks. The value is
            // an L2 policy choice; a rollup may substitute any provided/arbitrary u64.
            slot_number: Some(head_header.number.saturating_add(1)),
            version: 3,
            elasticity_multiplier: 2, // EIP-1559 default
            gas_ceil: self.config.block_gas_limit,
        };
        let payload = create_payload(&args, &self.store, Bytes::new())?;

        // 3. Build PayloadBuildContext with BlockchainType::L1 (VMType::L1)
        let mut context =
            PayloadBuildContext::new(payload, &self.store, &self.blockchain.options.r#type)?;

        // 4. Apply system operations (beacon root, block hash history)
        self.blockchain.apply_system_operations(&mut context)?;

        // 5. Fill transactions: relayer txs first, then mempool
        let mempool_txs = self
            .fill_transactions(&mut context, relayer_txs, take_back)
            .await?;

        // 6. Apply withdrawals and extract requests (match L1 execute_block order)
        self.close_block(&mut context)?;

        // 7. Finalize payload (compute state root, receipts root, etc.)
        self.blockchain.finalize_payload(&mut context)?;

        Ok((context, mempool_txs))
    }

    // -- Helpers --

    /// Select (without removing) the L1 messages at the front of the queue that
    /// fit within the block gas limit.
    ///
    /// Budgets each message against the gas its *relayer tx* consumes
    /// (`relayer_tx_gas_limit`), not the raw `msg.gas_limit`: the relayer tx is what
    /// actually lands in the block, and `fill_transactions` checks each relayer tx's
    /// full gas limit against the remaining block gas. Budgeting the raw `gas_limit`
    /// would select a message whose relayer tx then can't fit, which
    /// `fill_transactions` treats as a hard error. Once adding another message would
    /// exceed `block_gas_limit`, selection stops. (`sendL1Message` on L1 caps
    /// `gasLimit` so a single message always fits, so this can never deadlock on an
    /// over-large head-of-queue message.)
    ///
    /// Messages are peeked (cloned), not popped. `produce_block` removes them from
    /// the queue only after the block is stored and made canonical (the `drain` at
    /// the end of `produce_block`). If block production fails at any of its many
    /// fallible steps, the selected messages stay queued and are retried on the next
    /// tick instead of being silently dropped — which, given `processL1Message`'s
    /// sequential-nonce requirement on L2, would otherwise wedge the bridge
    /// permanently.
    fn select_l1_messages_for_block(&self) -> Vec<L1Message> {
        let mut selected = Vec::new();
        let mut cumulative_gas: u64 = 0;

        for msg in &self.pending_l1_messages {
            let next_gas = cumulative_gas.saturating_add(relayer_tx_gas_limit(msg.gas_limit));
            if next_gas > self.config.block_gas_limit {
                warn!(
                    "NativeBlockProducer: L1 messages relayer gas ({next_gas}) would exceed \
                     block gas limit ({}), deferring {} remaining messages",
                    self.config.block_gas_limit,
                    self.pending_l1_messages.len() - selected.len()
                );
                break;
            }
            cumulative_gas = next_gas;
            selected.push(msg.clone());
        }

        selected
    }

    /// Build signed EIP-1559 relayer transactions for each L1 message.
    ///
    /// Returns `HeadTransaction`s to be executed before mempool txs,
    /// guaranteeing L1 messages get priority in the block.
    async fn build_relayer_transactions(
        &self,
        messages: &[L1Message],
    ) -> Result<VecDeque<HeadTransaction>, NativeBlockProducerError> {
        let relayer_address = self.config.relayer_signer.address();

        // Get relayer nonce from store
        let latest_block_number = self.store.get_latest_block_number()?;
        let start_nonce = self
            .store
            .get_account_state(latest_block_number, relayer_address)
            .await?
            .map(|a| a.nonce)
            .unwrap_or(0);

        // Get base fee from latest block header
        let base_fee = self
            .store
            .get_block_header(latest_block_number)?
            .and_then(|h| h.base_fee_per_gas)
            .unwrap_or(1_000_000_000);

        // Compute Merkle root and individual proofs
        let message_hashes: Vec<H256> = messages.iter().map(L1Message::compute_hash).collect();

        let mut relayer_txs = VecDeque::with_capacity(messages.len());

        for (i, msg) in messages.iter().enumerate() {
            let merkle_proof = compute_merkle_proof(&message_hashes, i).ok_or_else(|| {
                NativeBlockProducerError::Encoding(format!(
                    "failed to build merkle proof for L1 message index {i}"
                ))
            })?;

            let calldata = encode_calldata(
                "processL1Message(address,address,uint256,uint256,bytes,uint256,bytes32[])",
                &[
                    Value::Address(msg.sender),
                    Value::Address(msg.to),
                    Value::Uint(msg.value),
                    Value::Uint(U256::from(msg.gas_limit)),
                    Value::Bytes(msg.data.clone()),
                    Value::Uint(msg.nonce),
                    Value::Array(
                        merkle_proof
                            .iter()
                            .map(|h| Value::FixedBytes(Bytes::from(h.as_bytes().to_vec())))
                            .collect(),
                    ),
                ],
            )
            .map_err(|e| NativeBlockProducerError::Encoding(e.to_string()))?;

            let i_u64: u64 = i
                .try_into()
                .map_err(|_| NativeBlockProducerError::Encoding("message index overflow".into()))?;
            let nonce = start_nonce + i_u64;
            let max_priority_fee = 1_000_000_000u64; // 1 gwei
            let max_fee = base_fee + max_priority_fee;

            let inner = EIP1559Transaction {
                chain_id: self.config.chain_id,
                nonce,
                max_priority_fee_per_gas: max_priority_fee,
                max_fee_per_gas: max_fee,
                // processL1Message runs its own body (nonce check, Merkle-proof
                // verification, event) AND forwards `msg.gas_limit` to the recipient
                // subcall. The 63/64 call-gas rule means the tx must carry more than
                // `msg.gas_limit`, or processL1Message runs out of gas at the subcall
                // and the deposit is never credited. `relayer_tx_gas_limit` grants the
                // subcall its full gas_limit (÷63×64) plus a fixed body allowance;
                // `take_l1_messages_for_block` budgets selection against this same value.
                gas_limit: relayer_tx_gas_limit(msg.gas_limit),
                to: TxKind::Call(NATIVE_ROLLUP_L2_BRIDGE),
                value: U256::zero(),
                data: Bytes::from(calldata),
                access_list: vec![],
                ..Default::default()
            };

            let mut tx = Transaction::EIP1559Transaction(inner);
            tx.sign_inplace(&self.config.relayer_signer)
                .await
                .map_err(|e| NativeBlockProducerError::Signer(e.to_string()))?;

            relayer_txs.push_back(HeadTransaction {
                tx: MempoolTransaction::new(tx, relayer_address),
                tip: U256::zero(),
            });
        }

        Ok(relayer_txs)
    }

    /// Fill transactions into the payload context.
    ///
    /// Relayer txs are popped first (before touching the mempool) to guarantee
    /// L1 messages always get included. Once drained, remaining gas is filled
    /// from regular mempool txs.
    ///
    /// Returns the mempool txs included and failed, which stay in the pool until the block is
    /// canonical. With `take_back`, a mempool tx after which the block would end past the
    /// EIP-7928 item cap is taken back, and stays in the pool for a later block.
    async fn fill_transactions(
        &self,
        context: &mut PayloadBuildContext,
        mut relayer_txs: VecDeque<HeadTransaction>,
        take_back: bool,
    ) -> Result<BuiltMempoolTxs, NativeBlockProducerError> {
        let (mut txs, mut blob_txs) = self.blockchain.fetch_mempool_transactions(context)?;
        let mut built = BuiltMempoolTxs::default();

        // Discard blob txs — not supported in native rollup
        while blob_txs.peek().is_some() {
            let blob_hash = blob_txs
                .peek()
                .map(|tx| tx.tx.hash(&ethrex_crypto::NativeCrypto))
                .unwrap_or_default();
            self.blockchain.remove_transaction_from_pool(&blob_hash)?;
            blob_txs.pop();
        }

        loop {
            if context.remaining_gas < ethrex_blockchain::constants::TX_GAS_COST {
                debug!("NativeBlockProducer: no more gas to run transactions");
                break;
            }

            // Relayer txs first, then mempool
            let mut is_relayer_tx = false;
            let head_tx = if let Some(relayer_tx) = relayer_txs.pop_front() {
                is_relayer_tx = true;
                relayer_tx
            } else if let Some(peeked) = txs.peek() {
                peeked
            } else {
                break;
            };

            // Check if we have enough gas for this specific tx
            if context.remaining_gas < head_tx.tx.gas_limit() {
                if is_relayer_tx {
                    return Err(NativeBlockProducerError::Vm(format!(
                        "relayer tx {} failed: not enough gas",
                        head_tx.tx.hash(&ethrex_crypto::NativeCrypto)
                    )));
                }
                debug!(
                    "NativeBlockProducer: skipping tx {}, not enough gas",
                    head_tx.tx.hash(&ethrex_crypto::NativeCrypto)
                );
                txs.pop();
                continue;
            }

            let tx_hash = head_tx.tx.hash(&ethrex_crypto::NativeCrypto);

            // Check whether the tx is replay-protected
            let chain_config = self.store.get_chain_config();
            if head_tx.tx.protected() && !chain_config.is_eip155_activated(context.block_number()) {
                if is_relayer_tx {
                    return Err(NativeBlockProducerError::Vm(format!(
                        "relayer tx {tx_hash} failed: replay protection check"
                    )));
                }
                debug!(
                    "NativeBlockProducer: ignoring replay-protected tx: {}",
                    tx_hash
                );
                txs.pop();
                built.failed.push(tx_hash);
                continue;
            }

            // Execute the tx through the full payload pipeline (apply_tx_to_payload),
            // NOT apply_plain_transaction directly. The pipeline performs the EIP-7928
            // BAL bookkeeping — set_bal_index(tx_index) and recording the sender/recipient
            // as touched addresses — that L1 re-execution (execute_block) also performs.
            // Bypassing it attributes the tx's state changes to the wrong BAL index and
            // omits the sender/recipient touches, so the producer's block_access_list_hash
            // (and therefore its block_hash) diverges from what the EXECUTE precompile
            // recomputes during advance(), making settlement revert with a block_hash
            // mismatch. It also appends the tx + receipt and, on failure, rolls the BAL
            // recorder back so rejected txs leave no trace.
            // A tx cannot be undone on the L1 VM, so taking one back means returning to the
            // context before it.
            let before = (take_back && !is_relayer_tx).then(|| context.clone());
            match self.blockchain.apply_tx_to_payload(head_tx, context) {
                Ok(()) => {
                    if let Some(before) = before
                        && !self.ends_within_access_list_limit(context)?
                    {
                        debug!(
                            "NativeBlockProducer: taking back tx {tx_hash}: the block access list is full"
                        );
                        *context = before;
                        txs.pop();
                        continue;
                    }
                    if !is_relayer_tx {
                        txs.shift()?;
                        built.included.push(tx_hash);
                    }
                }
                Err(e) => {
                    if is_relayer_tx {
                        return Err(NativeBlockProducerError::Vm(format!(
                            "relayer tx {tx_hash} failed: {e}"
                        )));
                    }
                    debug!("NativeBlockProducer: failed to execute tx {}: {e}", tx_hash);
                    txs.pop();
                    built.failed.push(tx_hash);
                }
            }
        }

        Ok(built)
    }
}

#[actor(protocol = NativeBlockProducerProtocol)]
impl NativeBlockProducer {
    pub fn spawn(
        store: Store,
        config: NativeBlockProducerConfig,
        blockchain: Arc<Blockchain>,
    ) -> ActorRef<NativeBlockProducer> {
        let producer = Self::new(store, config, blockchain);
        producer.start()
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        let _ = ctx
            .send(native_block_producer_protocol::Produce)
            .inspect_err(|e| error!("NativeBlockProducer: failed to send initial Produce: {e}"));
    }

    #[send_handler]
    async fn handle_produce(
        &mut self,
        _msg: native_block_producer_protocol::Produce,
        ctx: &Context<Self>,
    ) {
        let _ = self
            .produce_block()
            .await
            .inspect_err(|e| error!("NativeBlockProducer error: {e}"));

        send_after(
            Duration::from_millis(self.config.block_time_ms),
            ctx.clone(),
            native_block_producer_protocol::Produce,
        );
    }

    #[send_handler]
    async fn handle_enqueue_l1_messages(
        &mut self,
        msg: native_block_producer_protocol::EnqueueL1Messages,
        _ctx: &Context<Self>,
    ) {
        for m in &msg.messages {
            debug!(
                "NativeBlockProducer: queued L1 message nonce={} sender={:?} to={:?} value={}",
                m.nonce, m.sender, m.to, m.value
            );
        }
        self.pending_l1_messages.extend(msg.messages);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{L1Message, NATIVE_ROLLUP_L2_BRIDGE};
    use super::{
        NativeBlockProducer, NativeBlockProducerConfig, NativeBlockProducerError,
        RELAYER_GAS_BODY_ALLOWANCE, relayer_tx_gas_limit,
    };
    use bytes::Bytes;
    use ethrex_blockchain::Blockchain;
    use ethrex_blockchain::error::{ChainError, InvalidBlockError};
    use ethrex_common::constants::DEFAULT_REQUESTS_HASH;
    use ethrex_common::types::{
        Block, EIP1559Transaction, Genesis, GenesisAccount, MempoolTransaction, Transaction, TxKind,
    };
    use ethrex_common::{Address, H256, U256};
    use ethrex_crypto::NativeCrypto;
    use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
    use ethrex_storage::{EngineType, Store};
    use ethrex_vm::system_contracts::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS;
    use secp256k1::SecretKey;
    use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

    /// C1 regression: a message sent at the contract's maximum allowed gasLimit
    /// — `(block_gas_limit - RELAYER_GAS_BODY_ALLOWANCE) * 63 / 64`, the cap in
    /// `NativeRollup.sol::sendL1Message` — must produce a relayer tx whose gas
    /// limit still fits in one L2 block. Before the fix, selection budgeted the
    /// raw `msg.gas_limit`, so a message near the ceiling produced a relayer tx
    /// larger than the block, which `fill_transactions` dropped — permanently
    /// wedging the L1→L2 bridge. This ties the on-chain cap to the producer's
    /// `relayer_tx_gas_limit` inflation so they can't silently drift apart.
    #[test]
    fn relayer_tx_for_max_allowed_message_fits_block() {
        for block_gas_limit in [1_000_000u64, 15_000_000, 30_000_000, 100_000_000] {
            let max_msg = (block_gas_limit - RELAYER_GAS_BODY_ALLOWANCE) * 63 / 64;
            let relayer_gas = relayer_tx_gas_limit(max_msg);
            assert!(
                relayer_gas <= block_gas_limit,
                "relayer tx gas ({relayer_gas}) for the max-allowed message ({max_msg}) must fit \
                 block_gas_limit ({block_gas_limit})"
            );
        }
    }

    /// Reads 30 storage slots, for 63_150 gas.
    const READS_SLOTS: Address = Address::repeat_byte(0xb1);
    /// An account without code.
    const RECIPIENT: Address = Address::repeat_byte(0xde);

    fn relayer() -> Signer {
        Signer::Local(LocalSigner::new(SecretKey::from_slice(&[1; 32]).unwrap()))
    }

    /// Reads the storage slots from `first` to `first + count - 1`, or from that much past the
    /// first argument of the call with `from_argument`.
    fn reads(first: u8, count: u8, from_argument: bool) -> Vec<u8> {
        let mut code = Vec::new();
        if from_argument {
            code.extend([0x60, 0x04, 0x35]); // PUSH1 4 CALLDATALOAD
        }
        for slot in first..first + count {
            if from_argument {
                // DUP1 PUSH1 slot ADD SLOAD POP
                code.extend([0x80, 0x60, slot, 0x01, 0x54, 0x50]);
            } else {
                // PUSH1 slot SLOAD POP
                code.extend([0x60, slot, 0x54, 0x50]);
            }
        }
        code.push(0x00); // STOP
        code
    }

    fn account(code: Vec<u8>, storage: BTreeMap<U256, U256>) -> GenesisAccount {
        GenesisAccount {
            code: Bytes::from(code),
            storage,
            balance: U256::from(10_000_000_000_000_000_000u128),
            nonce: 0,
        }
    }

    /// An Amsterdam genesis with a gas limit of `gas_limit`, which allows `gas_limit / 2000`
    /// access list items, the accounts of `alloc`, and the senders of `txs` and the relayer
    /// funded.
    fn genesis(
        gas_limit: u64,
        alloc: Vec<(Address, GenesisAccount)>,
        txs: &[Transaction],
    ) -> Genesis {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        );
        let mut genesis = Genesis::try_from(Path::new(path)).unwrap();
        genesis.config.osaka_time = Some(0);
        genesis.config.amsterdam_time = Some(0);
        genesis.slot_number = Some(0);
        genesis.gas_limit = gas_limit;
        genesis.alloc.extend(alloc);
        let senders = txs.iter().map(|tx| tx.sender(&NativeCrypto).unwrap());
        for sender in senders.chain([relayer().address()]) {
            genesis
                .alloc
                .insert(sender, account(Vec::new(), BTreeMap::new()));
        }
        genesis
    }

    fn user_tx(chain_id: u64, to: Address, gas_limit: u64, tip: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            max_priority_fee_per_gas: tip,
            max_fee_per_gas: 1_000_000_000_000 + tip,
            gas_limit,
            to: TxKind::Call(to),
            signature_r: U256::from(1u64),
            signature_s: U256::from(tip),
            ..Default::default()
        })
    }

    /// A producer on a chain from `genesis` with `txs` in the pool.
    async fn producer(genesis: &Genesis, txs: &[Transaction]) -> (NativeBlockProducer, Store) {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        for tx in txs {
            let sender = tx.sender(&NativeCrypto).unwrap();
            let pooled = MempoolTransaction::new(tx.clone(), sender);
            let hash = tx.hash(&NativeCrypto);
            blockchain
                .mempool
                .add_transaction(hash, sender, pooled, None, None)
                .unwrap();
        }
        let config = NativeBlockProducerConfig {
            block_time_ms: 1_000,
            coinbase: Address::from_low_u64_be(0xfeed),
            block_gas_limit: genesis.gas_limit,
            chain_id: genesis.config.chain_id,
            relayer_signer: relayer(),
        };
        let producer = NativeBlockProducer::new(store.clone(), config, blockchain);
        (producer, store)
    }

    /// Produces the next block, a second after the last one, and returns the head after it.
    async fn produce(producer: &mut NativeBlockProducer, store: &Store) -> Block {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        producer.produce_block().await.expect("a block");
        let number = store.get_latest_block_number().unwrap();
        let header = store.get_block_header(number).unwrap().unwrap();
        let body = store.get_block_body(number).await.unwrap().unwrap();
        Block::new(header, body)
    }

    /// Queues `count` withdrawal requests in the EIP-7002 contract of `genesis`, as earlier
    /// blocks past its 16 requests per block would leave them: the system call that ends the
    /// next block dequeues them, reading 3 slots for each, and writes the queue's tail.
    fn queue_withdrawal_requests(genesis: &mut Genesis, count: u64) {
        let contract = genesis
            .alloc
            .get_mut(&WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address)
            .expect("the EIP-7002 contract in the genesis");
        // Slot 3 is the queue's tail, and the queue starts at slot 4.
        contract.storage.insert(U256::from(3), U256::from(count));
        for index in 0..count {
            let slot = 4 + 3 * index;
            let source = U256::from(0x7002_0000 + index);
            contract.storage.insert(U256::from(slot), source);
            contract
                .storage
                .insert(U256::from(slot + 1), U256::from(index + 1));
            contract.storage.insert(U256::from(slot + 2), U256::from(1));
        }
    }

    /// Asserts that a node that executes the blocks accepts them.
    async fn assert_valid(genesis: Genesis, blocks: &[Block]) {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let validator = Blockchain::default_with_store(store);
        for block in blocks {
            validator.add_block(block.clone()).expect("valid block");
        }
    }

    /// A mempool transaction after which the block would end past the EIP-7928 item cap stays
    /// in the pool, and the blocks go on without it. The chain's gas limit, 100_000, allows 50
    /// items. The transaction reads 30 slots: they fit with the system calls that open the
    /// block, and not with those that end it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_past_the_access_list_limit_waits_in_the_pool() {
        let chain_id = genesis(0, vec![], &[]).config.chain_id;
        let over = user_tx(chain_id, READS_SLOTS, 100_000, 2);
        let transfer = user_tx(chain_id, RECIPIENT, 21_000, 1);
        let txs = [over.clone(), transfer.clone()];
        let alloc = vec![(READS_SLOTS, account(reads(1, 30, false), BTreeMap::new()))];
        let genesis = genesis(100_000, alloc, &txs);
        let (mut producer, store) = producer(&genesis, &txs).await;
        let blockchain = producer.blockchain.clone();
        let in_pool = |tx: &Transaction| {
            let hash = tx.hash(&NativeCrypto);
            blockchain.mempool.contains_tx(hash).unwrap()
        };

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.header.number, 1);
        assert_eq!(first.body.transactions, std::slice::from_ref(&transfer));
        let second = produce(&mut producer, &store).await;
        assert_eq!(second.header.number, 2);
        assert!(second.body.transactions.is_empty());
        assert!(in_pool(&over));
        assert!(!in_pool(&transfer));
        assert_valid(genesis, &[first, second]).await;
    }

    /// While the L1 messages alone take the block past the EIP-7928 item cap, half of them
    /// wait in the queue for the next block. Each message's call reads the balance of every
    /// precompile and 130 slots: the gas limit, 600_000, allows the items of one message, and
    /// not of two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_messages_past_the_access_list_limit_wait_for_the_next_block() {
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        code.extend(reads(1, 130, true));
        let bridge = (NATIVE_ROLLUP_L2_BRIDGE, account(code, BTreeMap::new()));
        let genesis = genesis(600_000, vec![bridge], &[]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let message = |sender| L1Message {
            sender: Address::from_low_u64_be(sender),
            to: RECIPIENT,
            nonce: U256::from(sender),
            value: U256::zero(),
            gas_limit: 0,
            data: Bytes::new(),
            data_hash: H256::zero(),
        };
        producer
            .pending_l1_messages
            .extend([message(0x1000), message(0x2000)]);
        assert_eq!(producer.select_l1_messages_for_block().len(), 2);

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.header.number, 1);
        assert_eq!(first.body.transactions.len(), 1);
        let pending: Vec<_> = producer
            .pending_l1_messages
            .iter()
            .map(|m| m.sender)
            .collect();
        assert_eq!(pending, [Address::from_low_u64_be(0x2000)]);
        let second = produce(&mut producer, &store).await;
        assert_eq!(second.header.number, 2);
        assert_eq!(second.body.transactions.len(), 1);
        assert!(producer.pending_l1_messages.is_empty());
        assert_valid(genesis, &[first, second]).await;
    }

    /// EIP-7928: the calls that end a block take the access list index after its last
    /// transaction. The EIP-7002 queue has a withdrawal request here, so the call that dequeues
    /// it writes the contract's storage after the block's transfer, and a node that executes
    /// the block finds the same access list. A mempool tx that fails on the block, for a nonce
    /// ahead of its sender's, leaves the pool with the one included once the block is
    /// canonical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_that_dequeues_a_withdrawal_request_is_valid() {
        let chain_id = genesis(0, vec![], &[]).config.chain_id;
        let transfer = user_tx(chain_id, RECIPIENT, 21_000, 1);
        let mut nonce_ahead = user_tx(chain_id, RECIPIENT, 21_000, 3);
        if let Transaction::EIP1559Transaction(tx) = &mut nonce_ahead {
            tx.nonce = 5;
        }
        let txs = [transfer.clone(), nonce_ahead.clone()];
        let mut genesis = genesis(100_000, vec![], &txs);
        queue_withdrawal_requests(&mut genesis, 1);
        let (mut producer, store) = producer(&genesis, &txs).await;
        let in_pool = |producer: &NativeBlockProducer, tx: &Transaction| {
            let hash = tx.hash(&NativeCrypto);
            producer.blockchain.mempool.contains_tx(hash).unwrap()
        };

        let block = produce(&mut producer, &store).await;
        assert_eq!(block.header.number, 1);
        assert_eq!(block.body.transactions, std::slice::from_ref(&transfer));
        assert!(!in_pool(&producer, &transfer));
        assert!(!in_pool(&producer, &nonce_ahead));
        let requests_hash = block.header.requests_hash.expect("a Prague header");
        assert_ne!(requests_hash, *DEFAULT_REQUESTS_HASH);
        assert_valid(genesis, &[block]).await;
    }

    /// A mempool tx that fails on a block the producer then builds again, for the EIP-7928
    /// item cap, stays in the pool, and the block built again includes it. The relayer sends
    /// it with nonce 1: it fails on the block with two L1 messages, whose relayer txs take
    /// nonces 0 and 1, and the access list of that block is past the cap, so the block is built
    /// again with one message, where nonce 1 is the relayer's next. The gas limit, 600_000,
    /// allows 300 items. Each message's call reads the balance of every precompile and 115
    /// slots, and the end of the block dequeues 16 withdrawal requests, 48 slots more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_failing_on_a_block_built_again_stays_in_the_pool() {
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        code.extend(reads(1, 115, true));
        let bridge = (NATIVE_ROLLUP_L2_BRIDGE, account(code, BTreeMap::new()));
        let mut genesis = genesis(600_000, vec![bridge], &[]);
        queue_withdrawal_requests(&mut genesis, 16);
        let mut relayer_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: genesis.config.chain_id,
            nonce: 1,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 1_000_000_000_001,
            gas_limit: 21_000,
            to: TxKind::Call(RECIPIENT),
            ..Default::default()
        });
        relayer_tx.sign_inplace(&relayer()).await.unwrap();
        let (mut producer, store) = producer(&genesis, std::slice::from_ref(&relayer_tx)).await;
        let in_pool = |producer: &NativeBlockProducer| {
            let hash = relayer_tx.hash(&NativeCrypto);
            producer.blockchain.mempool.contains_tx(hash).unwrap()
        };
        let message = |sender| L1Message {
            sender: Address::from_low_u64_be(sender),
            to: RECIPIENT,
            nonce: U256::from(sender),
            value: U256::zero(),
            gas_limit: 0,
            data: Bytes::new(),
            data_hash: H256::zero(),
        };
        producer
            .pending_l1_messages
            .extend([message(0x1000), message(0x2000)]);
        let messages = producer.select_l1_messages_for_block();
        assert_eq!(messages.len(), 2);

        // The first build, which the producer discards.
        let build = producer.build_block(&messages, false).await;
        assert!(matches!(
            build,
            Err(NativeBlockProducerError::Chain(ChainError::InvalidBlock(
                InvalidBlockError::BlockAccessListSizeExceeded { .. }
            )))
        ));
        assert!(in_pool(&producer));

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.header.number, 1);
        assert_eq!(first.body.transactions.len(), 2);
        assert_eq!(first.body.transactions.get(1), Some(&relayer_tx));
        assert!(!in_pool(&producer));
        let pending: Vec<_> = producer
            .pending_l1_messages
            .iter()
            .map(|m| m.sender)
            .collect();
        assert_eq!(pending, [Address::from_low_u64_be(0x2000)]);
        let second = produce(&mut producer, &store).await;
        assert_eq!(second.header.number, 2);
        assert_eq!(second.body.transactions.len(), 1);
        assert!(producer.pending_l1_messages.is_empty());
        assert_valid(genesis, &[first, second]).await;
    }
}
