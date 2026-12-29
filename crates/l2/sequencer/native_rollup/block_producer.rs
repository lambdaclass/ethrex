//! NativeBlockProducer actor — produces L2 blocks compatible with the
//! EXECUTE precompile on L1.
//!
//! Follows the same pattern as `payload_builder.rs` in the L2 stack, with one
//! ordering difference: the L1 messages are selected and their relayer txs are
//! built for the header `create_payload` drafts, because their gas and fees follow
//! its fork and base fee, and the L1-messages Merkle root goes into its
//! `parent_beacon_block_root`.
//! 1. `create_payload` drafts the block, whose gas limit has to be the
//!    `l2GasLimit` of `NativeRollup.sol`
//! 2. Select pending L1 messages, build their relayer txs (not via mempool), and set
//!    `parent_beacon_block_root` to the L1-messages Merkle root
//! 3. Relayer txs are executed first to guarantee L1 message inclusion, then
//!    remaining gas is filled from mempool txs
//! 4. `finalize_payload` computes state root and receipts
//! 5. Block is checked against what `NativeRollup.advance()` can settle, and built again with
//!    less in it if it is over
//! 6. The EXECUTE input of the block is stored, for `NativeL1Advancer`
//! 7. Block is stored and fork choice is applied. If that fails, the next ticks go on with the
//!    same block, and there is no other one in its place
//!
//! The key difference from the L2 payload builder: this uses `BlockchainType::L1`
//! (and thus `VMType::L1`), has no blob-size constraints, and handles L1 message
//! relay via Merkle proofs. Relayer txs bypass the mempool to ensure they always
//! get priority over regular transactions.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, SystemTimeError, UNIX_EPOCH};

use bytes::Bytes;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::mempool::transaction_intrinsic_gas;
use ethrex_blockchain::payload::{BuildPayloadArgs, HeadTransaction, PayloadBuildContext};
use ethrex_blockchain::{Blockchain, fork_choice::apply_fork_choice, payload::create_payload};
use ethrex_common::constants::{DEFAULT_REQUESTS_HASH, POST_OSAKA_GAS_LIMIT_CAP};
use ethrex_common::types::block_execution_witness::amsterdam_chain_config;
use ethrex_common::types::requests::is_deposit_event;
use ethrex_common::types::{
    AccountUpdate, Block, BlockHeader, ChainConfig, EIP1559Transaction, ELASTICITY_MULTIPLIER,
    MempoolTransaction, Receipt, Transaction, TxKind,
};
use ethrex_common::{Address, H256, U256, validate_block_pre_execution};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_common::merkle_tree::{compute_merkle_proof, compute_merkle_root};
use ethrex_l2_common::messages::NATIVE_ROLLUP_L2_BRIDGE;
use ethrex_l2_rpc::signer::{Signable, Signer};
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_storage::{Store, error::StoreError};
use ethrex_storage_rollup::{RollupStoreError, StoreRollup};
use ethrex_vm::BlockExecutionResult;
use ethrex_vm::system_contracts::{AMSTERDAM_REQUEST_PREDEPLOYS, PRAGUE_SYSTEM_CONTRACTS};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, send_after},
};
use tracing::{debug, error, info, warn};

use super::l1_advancer::{NativeL1AdvancerError, processed_l1_messages};
use super::settlement::{advance_regular_gas, advance_tx_size, can_settle, execute_input};
use super::types::L1Message;

/// Fixed gas the relayer tx reserves for `processL1Message`'s own body (nonce
/// check, Merkle-proof verification, value transfer, event) on top of its calldata
/// and the forwarded `msg.gas_limit`. Must match `RELAYER_GAS_BODY_ALLOWANCE` in
/// `NativeRollup.sol`, which caps `sendL1Message` so every accepted message stays
/// includable.
pub const RELAYER_GAS_BODY_ALLOWANCE: u64 = 350_000;

/// The most hashes the Merkle proof of an L1 message has: `NativeRollup.advance()` takes the
/// number of messages of a block as a `uint16`.
pub const MAX_L1_MESSAGE_PROOF_LEN: usize = 16;

/// The storage slot of `l1MessageNonce` in `L2Bridge.sol`: the next L1 message it processes.
const L1_MESSAGE_NONCE_SLOT: u64 = 1;

/// The data of the relayer tx that delivers `msg` with `merkle_proof`, or that has the L2 bridge
/// process it without its call.
fn relayer_tx_calldata(
    msg: &L1Message,
    with_call: bool,
    merkle_proof: &[H256],
) -> Result<Bytes, NativeBlockProducerError> {
    let (signature, data) = if with_call {
        (
            "processL1Message(address,address,address,uint256,uint256,bytes,uint256,bytes32[])",
            Value::Bytes(msg.data.clone()),
        )
    } else {
        (
            "processL1MessageWithoutCall(address,address,address,uint256,uint256,bytes32,uint256,bytes32[])",
            Value::FixedBytes(Bytes::from(msg.data_hash.as_bytes().to_vec())),
        )
    };
    let calldata = encode_calldata(
        signature,
        &[
            Value::Address(msg.sender),
            Value::Address(msg.to),
            Value::Address(msg.refund_to),
            Value::Uint(msg.value),
            Value::Uint(U256::from(msg.gas_limit)),
            data,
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
    Ok(Bytes::from(calldata))
}

/// The gas the relayer tx of `msg` needs in the block of `header` without the call of the message:
/// what the tx pays for its calldata before it runs (its intrinsic gas, or the EIP-7623 floor if
/// higher), and the body allowance. `None` if no block can have the tx.
fn least_relayer_tx_gas(
    msg: &L1Message,
    with_call: bool,
    header: &BlockHeader,
    chain_config: &ChainConfig,
) -> Option<u64> {
    // The gas limit goes into the tx before its proof is known, so it is the one for the
    // longest proof, without zero bytes, which cost less.
    let longest_proof = [H256::repeat_byte(0xff); MAX_L1_MESSAGE_PROOF_LEN];
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        to: TxKind::Call(NATIVE_ROLLUP_L2_BRIDGE),
        data: relayer_tx_calldata(msg, with_call, &longest_proof).ok()?,
        ..Default::default()
    });
    let calldata_gas =
        transaction_intrinsic_gas(&tx, Address::zero(), header, chain_config).ok()?;
    calldata_gas
        .checked_add(RELAYER_GAS_BODY_ALLOWANCE)
        .filter(|gas| *gas <= header.gas_limit)
}

/// Gas limit of the relayer tx that delivers `msg` in the block of `header`: what the tx needs
/// by itself, and the gas the message asks for grossed up by the 63/64 call-gas rule. This
/// is what the message actually costs in an L2 block, so message selection must budget against
/// it, and not the raw `gas_limit`.
///
/// It is at most the block's gas limit, which never changes (`NativeRollup.advance()` requires
/// `l2GasLimit`): a message that asks for more would wait forever, and with it every one after
/// it. The L2 bridge then forwards the gas it has. `sendL1Message` accepts no such message.
///
/// `None` if no block can have the tx, whatever gas the message asks for.
pub fn relayer_tx_gas_limit(
    msg: &L1Message,
    header: &BlockHeader,
    chain_config: &ChainConfig,
) -> Option<u64> {
    let least_gas = least_relayer_tx_gas(msg, true, header, chain_config)?;
    let forwarded_gas = msg.gas_limit.checked_mul(64).map(|gas| gas / 63);
    let gas = forwarded_gas.and_then(|gas| gas.checked_add(least_gas));
    Some(gas.map_or(header.gas_limit, |gas| gas.min(header.gas_limit)))
}

/// The mempool txs a block build included, and those that failed in it: both leave the pool
/// once the block is canonical.
#[derive(Debug, Default)]
struct BuiltMempoolTxs {
    included: Vec<H256>,
    failed: Vec<H256>,
}

/// A finalized block that `NativeRollup.advance()` can settle, with the number of L1 messages it
/// processes.
struct BuiltBlock {
    context: PayloadBuildContext,
    mempool_txs: BuiltMempoolTxs,
    l1_messages: usize,
    /// The input that the EXECUTE precompile settles the block with.
    execute_input: Vec<u8>,
}

/// A block that is on its way to be canonical, which can stop at any step: its EXECUTE input is
/// stored, then the block, and then it is made the head.
struct UnpublishedBlock {
    number: u64,
    hash: H256,
    parent_hash: H256,
    mempool_txs: BuiltMempoolTxs,
    /// The number of L1 messages it processes, which are the first ones of the queue.
    l1_messages: usize,
}

/// An L1 message in a block, and whether the L2 bridge makes its call. Without it, the bridge
/// processes the message as one whose call fails.
struct PlannedL1Message {
    message: L1Message,
    with_call: bool,
}

/// What a build of the next block puts in it.
struct BlockPlan {
    l1_messages: Vec<PlannedL1Message>,
    /// Whether to take back a mempool tx after which the block would end past the EIP-7928
    /// item cap.
    take_back: bool,
    /// The most mempool txs the block includes.
    max_mempool_txs: usize,
    /// Mempool txs the block does not include.
    skipped: HashSet<H256>,
}

impl BlockPlan {
    /// A block with the calls of `l1_messages`, and every mempool tx that fits after them.
    fn new(l1_messages: Vec<L1Message>) -> Self {
        let l1_messages = l1_messages.into_iter().map(|message| PlannedL1Message {
            message,
            with_call: true,
        });
        Self {
            l1_messages: l1_messages.collect(),
            take_back: false,
            max_mempool_txs: usize::MAX,
            skipped: HashSet::new(),
        }
    }

    /// Leaves half of the L1 messages for a later block, or, of the only one, first its call and
    /// then the message. Returns `false` if there are none.
    fn leave_out_l1_messages(&mut self) -> bool {
        match self.l1_messages.as_mut_slice() {
            [] => return false,
            [only] if only.with_call => only.with_call = false,
            _ => self.l1_messages.truncate(self.l1_messages.len() / 2),
        }
        true
    }
}

/// Whether the last tx of the block made an EIP-7685 request. The system contracts emit a log for
/// every request they take, and no other. The deposit contract is any contract that the chain
/// config names, so only its deposit events are requests, as when a block's requests are extracted.
///
/// The chain config of the L2 and the one that the EXECUTE precompile takes can name different
/// deposit contracts. An event of either is a request: one of the first goes in the requests of the
/// block, and one of the second in those that the precompile compares them with.
fn last_tx_makes_a_request(context: &PayloadBuildContext) -> bool {
    let chain_config = context.store.get_chain_config();
    let deposit_contracts = [
        chain_config.deposit_contract_address,
        amsterdam_chain_config(chain_config.chain_id).deposit_contract_address,
    ];
    let request_contracts = PRAGUE_SYSTEM_CONTRACTS
        .iter()
        .chain(&AMSTERDAM_REQUEST_PREDEPLOYS)
        .map(|contract| contract.address);
    let mut logs = context.receipts.last().into_iter().flat_map(|r| &r.logs);
    logs.any(|log| {
        deposit_contracts
            .iter()
            .any(|contract| is_deposit_event(log, *contract))
            || request_contracts.clone().any(|c| c == log.address)
    })
}

/// Tells the time since the UNIX epoch.
type Clock = Arc<dyn Fn() -> Result<Duration, SystemTimeError> + Send + Sync>;

/// Configuration for the native block producer.
#[derive(Clone, Debug)]
pub struct NativeBlockProducerConfig {
    pub block_time_ms: u64,
    pub coinbase: Address,
    /// The `l2GasLimit` of `NativeRollup.sol`, the gas limit of every block:
    /// `NativeRollup.advance()` settles no other.
    pub block_gas_limit: u64,
    pub chain_id: u64,
    /// Signer for the relayer that calls L2Bridge.processL1Message().
    pub relayer_signer: Signer,
}

#[derive(Debug, thiserror::Error)]
pub enum NativeBlockProducerError {
    #[error("Store error: {0}")]
    Store(#[from] StoreError),
    #[error("Rollup store error: {0}")]
    RollupStore(#[from] RollupStoreError),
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
    #[error("canonical block {0} not found in store")]
    MissingBlock(u64),
    #[error("Encoding error: {0}")]
    Encoding(String),
    #[error("Internal error: {0}")]
    Internal(#[from] spawned_concurrency::error::ActorError),
    #[error("System time error: {0}")]
    SystemTime(#[from] SystemTimeError),
    #[error("Signer error: {0}")]
    Signer(String),
    #[error("Mempool error: {0}")]
    Mempool(String),
    #[error("relayer tx of the selected L1 message {index} failed: {reason}")]
    RelayerTx { index: usize, reason: String },
    #[error("the selected L1 message {index} makes an execution request")]
    L1MessageMakesARequest { index: usize },
    #[error("NativeRollup.advance() cannot settle block {number}: {reason}")]
    NotSettleable {
        number: u64,
        reason: String,
        /// The mempool txs of the block, in order.
        mempool_txs: Vec<H256>,
    },
    #[error("EXECUTE input error: {0}")]
    ExecuteInput(#[from] NativeL1AdvancerError),
    #[error(
        "the L2 processed {processed:?} as its L1 message {nonce}, and the L1 has {recorded:#x}: \
         NativeRollup.advance() cannot settle the L2 block that processed it"
    )]
    L1MessageMismatch {
        nonce: U256,
        recorded: H256,
        /// `None` if no canonical block has it.
        processed: Option<H256>,
    },
    #[error(
        "the gas limit of block {number} can only be {gas_limit}, and NativeRollup.advance() \
         settles only blocks with a gas limit of {required}"
    )]
    GasLimitNotSettleable {
        number: u64,
        gas_limit: u64,
        required: u64,
    },
}

#[protocol]
pub trait NativeBlockProducerProtocol: Send + Sync {
    fn produce(&self) -> Result<(), ActorError>;
    fn enqueue_l1_messages(&self, messages: Vec<L1Message>) -> Result<(), ActorError>;
    /// Stops the actor after what it is doing.
    fn abort(&self) -> Result<(), ActorError>;
}

pub struct NativeBlockProducer {
    store: Store,
    /// Has the EXECUTE input of each block until the block is settled.
    rollup_store: StoreRollup,
    config: NativeBlockProducerConfig,
    blockchain: Arc<Blockchain>,
    /// Queue of L1 messages waiting to be included in the next L2 block.
    /// Populated by the L1 watcher via `EnqueueL1Messages` messages.
    pending_l1_messages: VecDeque<L1Message>,
    /// The block of an earlier tick that is not canonical yet. No other block is made while there
    /// is one.
    unpublished: Option<UnpublishedBlock>,
    /// Gives each block its timestamp. The tests have one that they set.
    clock: Clock,
}

impl NativeBlockProducer {
    pub fn new(
        store: Store,
        rollup_store: StoreRollup,
        config: NativeBlockProducerConfig,
        blockchain: Arc<Blockchain>,
    ) -> Self {
        Self {
            store,
            rollup_store,
            config,
            blockchain,
            pending_l1_messages: VecDeque::new(),
            unpublished: None,
            clock: Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH)),
        }
    }

    /// Produces the next L2 block with the current time, once the clock is past the head's.
    ///
    /// A block's timestamp, in seconds, has to be greater than its parent's, and the clock may
    /// not be: with a block time under a second, right after a restart, or if it was set back.
    /// Then there is no block yet, and the next tick tries again.
    async fn produce_block(&mut self) -> Result<(), NativeBlockProducerError> {
        let now = (self.clock)()?.as_secs();
        let head_timestamp = self.head_header()?.timestamp;
        if now < head_timestamp {
            warn!(
                "NativeBlockProducer: the clock is {} seconds behind the last block, waiting for it",
                head_timestamp - now
            );
        }
        if now <= head_timestamp {
            return Ok(());
        }
        self.produce_block_at(now).await
    }

    /// Produce a single L2 block with `timestamp`, following the payload_builder.rs pattern. If the
    /// block of an earlier tick is not canonical yet, make that one canonical instead.
    async fn produce_block_at(&mut self, timestamp: u64) -> Result<(), NativeBlockProducerError> {
        if self.resume_publication().await? {
            return Ok(());
        }

        // 1. Draft the block, then select (without dequeuing) the L1 messages that fit
        //    within its gas limit. They are removed from the queue only after the block
        //    is stored and made canonical (step 10), so a failure in any intermediate
        //    step retries them instead of dropping them.
        self.drop_processed_l1_messages().await?;
        let draft = self.draft_block(timestamp)?;
        let l1_messages = self.select_l1_messages_for_block(&draft.header);

        // 2.-7. Build the block.
        let built = self.build_settleable_block(draft, l1_messages).await?;
        let block = &built.context.payload;
        let block_number = block.header.number;
        let block_hash = block.hash();
        let transactions_count = block.body.transactions.len();
        let gas_used = built.context.cumulative_gas_spent;
        if self.store.is_inline_merkle_v2() {
            return Err(NativeBlockProducerError::Store(
                ethrex_storage::error::StoreError::Custom(
                    "NativeBlockProducer requires MPT state trie storage; EthrexDB hybrid backend is currently supported for L1 nodes only"
                        .to_string(),
                ),
            ));
        }

        // 8.-11. Store the block, make it canonical and take what it has off the queues.
        self.publish_block(built).await?;

        info!(
            "NativeBlockProducer: produced block {} ({:?}) with {} txs, gas_used={}",
            block_number, block_hash, transactions_count, gas_used
        );

        Ok(())
    }

    /// Steps 8 to 11 of `produce_block_at`: stores the EXECUTE input of the block, and then the block,
    /// as the head of the canonical chain. If one of them fails, the next tick goes on from there
    /// with `resume_publication`.
    async fn publish_block(&mut self, built: BuiltBlock) -> Result<(), NativeBlockProducerError> {
        let BuiltBlock {
            context,
            mempool_txs,
            l1_messages,
            execute_input,
        } = built;
        let block = context.payload;
        let block_number = block.header.number;
        let block_hash = block.hash();
        self.unpublished = Some(UnpublishedBlock {
            number: block_number,
            hash: block_hash,
            parent_hash: block.header.parent_hash,
            mempool_txs,
            l1_messages,
        });
        // The input is stored before the block is canonical, so that every canonical block has
        // it: the advancer can make it again only while the node has the state of the parent,
        // which is only for the last blocks.
        self.rollup_store
            .store_execute_input(block_number, block_hash, execute_input)
            .await?;
        self.make_canonical(block, &context.account_updates, context.receipts)
            .await?;
        self.finish_publication()
    }

    /// Goes on with the block of an earlier tick that is not canonical yet, and returns whether it is
    /// now. A block made in its place would have a later timestamp, and so another hash: with one for
    /// each tick, the blocks and their EXECUTE inputs, of up to 128 KB, would pile up for as long as
    /// the failure lasts.
    ///
    /// If the block was never stored, or the head is no longer its parent, it cannot be canonical. Nor
    /// may it be while its input is not stored: the node can have the block from an earlier attempt,
    /// and only the write of the input failed. In all of these cases its input, if there is one, is
    /// removed, and there can be another block only after that.
    async fn resume_publication(&mut self) -> Result<bool, NativeBlockProducerError> {
        let Some(block) = &self.unpublished else {
            return Ok(false);
        };
        let (number, hash) = (block.number, block.hash);
        // It can be canonical already, if the failure came after that.
        if self.store.get_canonical_block_hash(number).await? != Some(hash) {
            let is_stored = self.store.get_block_header_by_hash(hash)?.is_some();
            let has_input = self.rollup_store.get_execute_input(hash).await?.is_some();
            if !is_stored || !has_input || self.head_header()?.hash() != block.parent_hash {
                self.rollup_store.remove_execute_input(hash).await?;
                self.unpublished = None;
                return Ok(false);
            }
            apply_fork_choice(&self.store, hash, hash, hash, None).await?;
        }
        self.finish_publication()?;
        info!("NativeBlockProducer: block {number} ({hash:?}) of an earlier attempt is canonical");
        Ok(true)
    }

    /// Steps 10 and 11 of `produce_block_at`, once the block is canonical.
    fn finish_publication(&mut self) -> Result<(), NativeBlockProducerError> {
        let Some(block) = self.unpublished.take() else {
            return Ok(());
        };
        // 10. The block is stored and canonical, so the L1 messages it consumed are
        //     now settled — remove exactly those (the front `n` we selected in step 1)
        //     from the queue. Draining only here, not at selection time, means any
        //     failure in the steps above leaves the messages queued for retry rather
        //     than dropping them; dropping would desync the producer from the
        //     contract's sequential `l1MessageIndex` and wedge the L1→L2 bridge.
        self.pending_l1_messages.drain(..block.l1_messages);

        // 11. The mempool txs of the block, and those that failed in it, leave the pool only
        //     now: a block built again with less in it, or one that fails before it
        //     is canonical, leaves them in. A tx can fail on a block that is built again only
        //     because of a tx or L1 message the next build leaves out.
        let BuiltMempoolTxs { included, failed } = block.mempool_txs;
        for tx_hash in included.iter().chain(&failed) {
            self.blockchain.remove_transaction_from_pool(tx_hash)?;
        }
        Ok(())
    }

    /// Stores `block` and makes it the head of the canonical chain.
    async fn make_canonical(
        &self,
        block: Block,
        account_updates: &[AccountUpdate],
        receipts: Vec<Receipt>,
    ) -> Result<(), NativeBlockProducerError> {
        let block_number = block.header.number;
        let block_hash = block.hash();
        let execution_result = BlockExecutionResult {
            receipts,
            requests: Vec::new(),
            block_gas_used: block.header.gas_used,
            burned_fees: None,
            tx_gas_breakdowns: Vec::new(),
            precomputed_receipts_root_and_bloom: None,
        };
        let block_state_root = block.header.state_root;
        let v2_gen_before = self.store.inline_merkle_v2_generation();
        self.blockchain
            .apply_and_store_block(block, account_updates, execution_result)?;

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

        apply_fork_choice(&self.store, block_hash, block_hash, block_hash, None).await?;
        v2_publish_guard.disarmed = true;
        Ok(())
    }

    /// The header of the last canonical block.
    fn head_header(&self) -> Result<BlockHeader, NativeBlockProducerError> {
        let head = self.store.get_latest_block_number()?;
        self.store
            .get_block_header(head)?
            .ok_or(NativeBlockProducerError::MissingParentHeader)
    }

    /// Drops the queued L1 messages that the L2 bridge has already processed on the canonical
    /// chain. After a restart, the watcher queues every message the L1 contract does not have as
    /// consumed, and the blocks that processed the first of them may not be settled yet: the
    /// bridge would refuse those, and with them every later one.
    ///
    /// Fails if the L2 processed another message with the nonce of a queued one. The block that
    /// did can never be settled, so no block is produced after it.
    async fn drop_processed_l1_messages(&mut self) -> Result<(), NativeBlockProducerError> {
        let head = self.store.get_latest_block_number()?;
        let slot = H256::from_low_u64_be(L1_MESSAGE_NONCE_SLOT);
        let next = self
            .store
            .get_storage_at(head, NATIVE_ROLLUP_L2_BRIDGE, slot)?
            .unwrap_or_default();
        let queued_and_processed = || {
            let messages = self.pending_l1_messages.iter();
            messages.filter(|msg| msg.nonce < next)
        };
        let Some(first) = queued_and_processed().map(|msg| msg.nonce).min() else {
            return Ok(());
        };
        let processed = self.processed_l1_message_hashes(head, first).await?;
        for msg in queued_and_processed() {
            let (recorded, processed) = (msg.compute_hash(), processed.get(&msg.nonce).copied());
            if processed != Some(recorded) {
                return Err(NativeBlockProducerError::L1MessageMismatch {
                    nonce: msg.nonce,
                    recorded,
                    processed,
                });
            }
        }
        let queued = self.pending_l1_messages.len();
        self.pending_l1_messages.retain(|msg| msg.nonce >= next);
        let dropped = queued - self.pending_l1_messages.len();
        if dropped > 0 {
            info!(
                "NativeBlockProducer: dropped {dropped} queued L1 messages that the L2 already \
                 processed, the next one is {next}"
            );
        }
        Ok(())
    }

    /// The hashes, by nonce, of the L1 messages that the canonical chain up to `head` processed,
    /// from the one with nonce `first` on. The bridge takes messages in order, so the blocks from
    /// the one that has `first` have the rest.
    async fn processed_l1_message_hashes(
        &self,
        head: u64,
        first: U256,
    ) -> Result<BTreeMap<U256, H256>, NativeBlockProducerError> {
        let mut processed = BTreeMap::new();
        for number in (1..=head).rev() {
            if processed.contains_key(&first) {
                break;
            }
            let header = self.store.get_block_header(number)?;
            // The Merkle root of the messages of the block, zero if it has none.
            let messages_root = header.as_ref().and_then(|h| h.parent_beacon_block_root);
            if messages_root == Some(H256::zero()) {
                continue;
            }
            let body = self.store.get_block_body(number).await?;
            let (Some(header), Some(body)) = (header, body) else {
                return Err(NativeBlockProducerError::MissingBlock(number));
            };
            let block = Block::new(header, body);
            processed.extend(processed_l1_messages(&self.store, &block).await?);
        }
        Ok(processed)
    }

    /// Steps 2 to 7 of `produce_block_at`: completes `draft` with as many of `l1_messages`, and
    /// after them of the mempool txs, as a block can have. It builds the block with all of them,
    /// and again with less while it is one that the chain or `NativeRollup.advance()` refuses:
    ///
    /// - The L2 bridge takes the messages in order, so the ones after a message whose relayer tx
    ///   fails wait with it. The block goes on without them: failing it would stop the chain for
    ///   as long as the message fails.
    /// - If the access list goes past the EIP-7928 item cap, each mempool tx that would take it
    ///   there is taken back, and while the L1 messages alone do, half of them wait.
    /// - If the block costs too much to settle, it has the most mempool txs with which it does
    ///   not, and while the L1 messages alone do, half of them wait. A tx that costs too much
    ///   alone in the block leaves the pool.
    /// - An L1 message whose call makes an execution request, or costs too much with no other
    ///   message in the block, is processed without the call.
    async fn build_settleable_block(
        &self,
        draft: Block,
        l1_messages: Vec<L1Message>,
    ) -> Result<BuiltBlock, NativeBlockProducerError> {
        let deadline = Instant::now() + Duration::from_millis(self.config.block_time_ms);
        let mut plan = BlockPlan::new(l1_messages);
        // The last block that can be settled, and the most mempool txs known to fit in one.
        let mut settleable: Option<BuiltBlock> = None;
        let mut fits = 0;
        // The mempool txs of the smallest block over what can be settled.
        let mut over = Vec::new();
        // The mempool txs that no block can have.
        let mut never_fit = Vec::new();

        let mut block = loop {
            match self.build_block(draft.clone(), &plan).await {
                Ok(block) if over.is_empty() => break block,
                Ok(block) => {
                    fits = plan.max_mempool_txs;
                    settleable = Some(block);
                }
                Err(NativeBlockProducerError::RelayerTx { index, reason })
                    if index < plan.l1_messages.len() =>
                {
                    warn!(
                        "NativeBlockProducer: relayer tx failed ({reason}), deferring {} of {} \
                         selected L1 messages",
                        plan.l1_messages.len() - index,
                        plan.l1_messages.len()
                    );
                    plan.l1_messages.truncate(index);
                    continue;
                }
                Err(NativeBlockProducerError::L1MessageMakesARequest { index }) => {
                    let planned = plan.l1_messages.get_mut(index).filter(|m| m.with_call);
                    let Some(planned) = planned else {
                        return Err(NativeBlockProducerError::L1MessageMakesARequest { index });
                    };
                    warn!(
                        "NativeBlockProducer: L1 message {} makes an execution request, \
                         processing it without its call",
                        planned.message.nonce
                    );
                    planned.with_call = false;
                    continue;
                }
                Err(NativeBlockProducerError::Chain(ChainError::InvalidBlock(
                    InvalidBlockError::BlockAccessListSizeExceeded { items, max_items },
                ))) if !plan.take_back || plan.leave_out_l1_messages() => {
                    plan.take_back = true;
                    warn!(
                        "NativeBlockProducer: block access list of {items} items is past the \
                         limit of {max_items}, building the block again with {} L1 messages",
                        plan.l1_messages.len()
                    );
                    continue;
                }
                Err(NativeBlockProducerError::NotSettleable {
                    reason,
                    mempool_txs,
                    ..
                }) if !mempool_txs.is_empty() || plan.leave_out_l1_messages() => {
                    warn!(
                        "NativeBlockProducer: a block with {} L1 messages and {} mempool txs \
                         cannot be settled ({reason}), building it again with less",
                        plan.l1_messages.len(),
                        mempool_txs.len()
                    );
                    // Without any mempool tx, it is the L1 messages that do not fit. The next
                    // block they leave has them alone, as `over` was found with more of them.
                    if mempool_txs.is_empty() {
                        over.clear();
                        continue;
                    }
                    over = mempool_txs;
                }
                Err(error) => return Err(error),
            }

            // Some mempool txs do not fit. The L1 messages have to without any, and then the
            // number of txs that do is between `fits` and that of `over`.
            let Some(block) = settleable.take() else {
                plan.max_mempool_txs = 0;
                continue;
            };
            let left = over.len().saturating_sub(fits);
            if left > 1 {
                plan.max_mempool_txs = fits + left / 2;
                settleable = Some(block);
                continue;
            }
            // The last tx of `over` is the one that does not fit. If it is the first of the
            // block, it cannot be in the way of the others.
            if fits > 0 {
                break block;
            }
            let Some(tx) = over.pop() else { break block };
            if plan.l1_messages.is_empty() {
                warn!("NativeBlockProducer: no block with tx {tx} can be settled, dropping it");
                never_fit.push(tx);
            }
            if Instant::now() >= deadline {
                break block;
            }
            plan.skipped.insert(tx);
            plan.max_mempool_txs = usize::MAX;
            over.clear();
            settleable = Some(block);
        };
        block.mempool_txs.failed.extend(never_fit);
        Ok(block)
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

    /// The access list items that ending the block adds to it. Txs before the end can only
    /// lower the number: the request contracts dequeue the oldest requests first, and the
    /// slots of a request from this block are already in the list, as its tx wrote them.
    fn closing_access_list_items(
        &self,
        context: &PayloadBuildContext,
    ) -> Result<u64, NativeBlockProducerError> {
        let mut ended = context.clone();
        self.close_block(&mut ended)?;
        Ok(ended
            .block_access_list_items()
            .saturating_sub(context.block_access_list_items()))
    }

    /// The next block, with `timestamp`, without its L1 messages: `build_block` completes it.
    ///
    /// Fails if the block cannot have the gas limit `NativeRollup.advance()` requires of every
    /// block, which it moves towards by less than a 1024th of its parent's: such a block, and
    /// every one after it, could never be settled.
    fn draft_block(&self, timestamp: u64) -> Result<Block, NativeBlockProducerError> {
        let head_header = self.head_header()?;
        let chain_config = self.store.get_chain_config();

        let args = BuildPayloadArgs {
            parent: head_header.hash(),
            timestamp,
            fee_recipient: self.config.coinbase,
            random: H256::zero(),
            withdrawals: Some(vec![]),
            // `build_block` sets the Merkle root of the L1 messages.
            beacon_root: Some(H256::zero()),
            // EIP-7843: the L2 provides its own slot number (there is no CL), from
            // Amsterdam on, as an earlier header has none. This
            // defaults to the block number — a monotonic value always available and
            // consistent with the RLP `Some` invariant on LStar blocks. The value is
            // an L2 policy choice; a rollup may substitute any provided/arbitrary u64.
            slot_number: chain_config
                .is_amsterdam_activated(timestamp)
                .then_some(head_header.number.saturating_add(1)),
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: self.config.block_gas_limit,
        };
        let draft = create_payload(&args, &self.store, Bytes::new())?;
        if draft.header.gas_limit != self.config.block_gas_limit {
            return Err(NativeBlockProducerError::GasLimitNotSettleable {
                number: draft.header.number,
                gas_limit: draft.header.gas_limit,
                required: self.config.block_gas_limit,
            });
        }
        Ok(draft)
    }

    /// Checks `block` against its parent, before it is executed again, by the rules that the
    /// EXECUTE precompile takes: every fork up to Amsterdam is active from the genesis on, and
    /// only the chain id is the L2's. `NativeRollup.advance()` cannot settle a block that breaks
    /// them, whatever the L2's own chain config allows.
    fn validate_for_execute(&self, block: &Block) -> Result<(), NativeBlockProducerError> {
        let parent_header = self
            .store
            .get_block_header_by_hash(block.header.parent_hash)?
            .ok_or(NativeBlockProducerError::MissingParentHeader)?;
        let chain_config = amsterdam_chain_config(self.store.get_chain_config().chain_id);
        validate_block_pre_execution(block, &parent_header, &chain_config, ELASTICITY_MULTIPLIER)
            .map_err(ChainError::from)?;
        Ok(())
    }

    /// One build of steps 2 to 7 of `produce_block_at`: `payload` with what `plan` has, finalized.
    /// Fails if `NativeRollup.advance()` cannot settle it.
    async fn build_block(
        &self,
        mut payload: Block,
        plan: &BlockPlan,
    ) -> Result<BuiltBlock, NativeBlockProducerError> {
        let l1_messages = &plan.l1_messages;
        // 2. Build the relayer txs of the L1 messages, and commit to the messages.
        let relayer_txs = if !l1_messages.is_empty() {
            debug!(
                "NativeBlockProducer: building relayer txs for {} L1 messages",
                l1_messages.len()
            );
            self.build_relayer_transactions(l1_messages, &payload.header)
                .await?
        } else {
            VecDeque::new()
        };
        // Compute L1 messages Merkle root for parent_beacon_block_root.
        // This value will be stored by the EIP-4788 system contract during
        // block processing, making it accessible to L2 contracts via
        // BEACON_ROOTS_ADDRESS.
        let message_hashes: Vec<H256> = l1_messages
            .iter()
            .map(|planned| planned.message.compute_hash())
            .collect();
        payload.header.parent_beacon_block_root = Some(compute_merkle_root(&message_hashes));

        // 3. Build PayloadBuildContext with BlockchainType::L1 (VMType::L1)
        let mut context =
            PayloadBuildContext::new(payload, &self.store, &self.blockchain.options.r#type)?;

        // 4. Apply system operations (beacon root, block hash history)
        self.blockchain.apply_system_operations(&mut context)?;

        // 5. Fill transactions: relayer txs first, then mempool, which can be taken back
        context.vm.db.keep_tx_backup = true;
        let closing_items = if plan.take_back {
            Some(self.closing_access_list_items(&context)?)
        } else {
            None
        };
        let mempool_txs = self
            .fill_transactions(&mut context, relayer_txs, closing_items, plan)
            .await?;

        // 6. Apply withdrawals and extract requests (match L1 execute_block order)
        self.close_block(&mut context)?;

        // 7. Finalize payload (compute state root, receipts root, etc.)
        self.blockchain.finalize_payload(&mut context)?;
        self.validate_for_execute(&context.payload)?;

        let input = self
            .settleable_input(&context.payload, l1_messages.len())
            .await?;
        match input {
            Ok(execute_input) => Ok(BuiltBlock {
                context,
                mempool_txs,
                l1_messages: l1_messages.len(),
                execute_input,
            }),
            Err(reason) => Err(NativeBlockProducerError::NotSettleable {
                number: context.payload.header.number,
                reason,
                mempool_txs: mempool_txs.included,
            }),
        }
    }

    /// The input that the EXECUTE precompile settles `block` with, which processes `l1_messages`
    /// L1 messages, or why `NativeRollup.advance()` cannot settle it: the precompile rejects
    /// execution requests, and one L1 transaction has to carry the input, and to pay for it and
    /// for the block's gas limit.
    async fn settleable_input(
        &self,
        block: &Block,
        l1_messages: usize,
    ) -> Result<Result<Vec<u8>, String>, NativeBlockProducerError> {
        if block
            .header
            .requests_hash
            .is_some_and(|hash| hash != *DEFAULT_REQUESTS_HASH)
        {
            return Ok(Err("it has execution requests".to_string()));
        }
        let input = execute_input(&self.blockchain, block).await?;
        let gas_limit = block.header.gas_limit;
        if !can_settle(gas_limit, input.len(), l1_messages) {
            return Ok(Err(format!(
                "with a gas limit of {gas_limit} and an EXECUTE input of {} bytes, it takes an L1 \
                 transaction with {} regular gas and up to {} bytes",
                input.len(),
                advance_regular_gas(gas_limit, input.len(), l1_messages),
                advance_tx_size(input.len())
            )));
        }
        Ok(Ok(input))
    }

    // -- Helpers --

    /// Select (without removing) the L1 messages at the front of the queue that
    /// fit within the gas limit of the block of `header`.
    ///
    /// Budgets each message against the gas its *relayer tx* consumes
    /// (`relayer_tx_gas_limit`), not the raw `msg.gas_limit`: the relayer tx is what
    /// actually lands in the block, and `fill_transactions` checks each relayer tx's
    /// full gas limit against the remaining block gas. Budgeting the raw `gas_limit`
    /// would select a message whose relayer tx then can't fit, which
    /// defers the message after a wasted build. Once adding another message would
    /// exceed the block's gas limit, selection stops, and the message waits for the next
    /// block. From Osaka until Amsterdam it also stops at a
    /// relayer tx over the EIP-7825 gas limit cap, which no block can include: with less
    /// gas the L2 bridge would take the message and fail its call.
    ///
    /// Messages are peeked (cloned), not popped. `produce_block_at` removes them from
    /// the queue only after the block is stored and made canonical (the `drain` at
    /// the end of `produce_block_at`). If block production fails at any of its many
    /// fallible steps, the selected messages stay queued and are retried on the next
    /// tick instead of being silently dropped — which, given `processL1Message`'s
    /// sequential-nonce requirement on L2, would otherwise wedge the bridge
    /// permanently.
    fn select_l1_messages_for_block(&self, header: &BlockHeader) -> Vec<L1Message> {
        let mut selected = Vec::new();
        let mut cumulative_gas: u64 = 0;
        let chain_config = self.store.get_chain_config();
        let max_tx_gas = if chain_config.is_osaka_activated(header.timestamp)
            && !chain_config.is_amsterdam_activated(header.timestamp)
        {
            POST_OSAKA_GAS_LIMIT_CAP
        } else {
            u64::MAX
        };

        for msg in &self.pending_l1_messages {
            let Some(tx_gas) = relayer_tx_gas_limit(msg, header, &chain_config) else {
                error!(
                    "NativeBlockProducer: no block with a gas limit of {} can include the \
                     relayer tx of L1 message {}, deferring {} remaining messages",
                    header.gas_limit,
                    msg.nonce,
                    self.pending_l1_messages.len() - selected.len()
                );
                break;
            };
            let next_gas = cumulative_gas.saturating_add(tx_gas);
            if tx_gas > max_tx_gas || next_gas > header.gas_limit {
                warn!(
                    "NativeBlockProducer: a relayer tx with {tx_gas} gas would exceed the \
                     transaction gas limit ({max_tx_gas}) or, with {next_gas} gas in total, the \
                     block gas limit ({}), deferring {} remaining messages",
                    header.gas_limit,
                    self.pending_l1_messages.len() - selected.len()
                );
                break;
            }
            cumulative_gas = next_gas;
            selected.push(msg.clone());
        }

        selected
    }

    /// Build signed EIP-1559 relayer transactions for each L1 message, for the block of
    /// `header`.
    ///
    /// Returns `HeadTransaction`s to be executed before mempool txs,
    /// guaranteeing L1 messages get priority in the block.
    async fn build_relayer_transactions(
        &self,
        messages: &[PlannedL1Message],
        header: &BlockHeader,
    ) -> Result<VecDeque<HeadTransaction>, NativeBlockProducerError> {
        let relayer_address = self.config.relayer_signer.address();
        let chain_config = self.store.get_chain_config();
        let base_fee = header.base_fee_per_gas.unwrap_or_default();

        // Get relayer nonce from store
        let latest_block_number = self.store.get_latest_block_number()?;
        let start_nonce = self
            .store
            .get_account_state(latest_block_number, relayer_address)
            .await?
            .map(|a| a.nonce)
            .unwrap_or(0);

        // Compute Merkle root and individual proofs
        let message_hashes: Vec<H256> = messages
            .iter()
            .map(|planned| planned.message.compute_hash())
            .collect();

        let mut relayer_txs = VecDeque::with_capacity(messages.len());

        for (i, planned) in messages.iter().enumerate() {
            let PlannedL1Message {
                message: msg,
                with_call,
            } = planned;
            let merkle_proof = compute_merkle_proof(&message_hashes, i).ok_or_else(|| {
                NativeBlockProducerError::Encoding(format!(
                    "failed to build merkle proof for L1 message index {i}"
                ))
            })?;

            let calldata = relayer_tx_calldata(msg, *with_call, &merkle_proof)?;
            let gas_limit = if *with_call {
                relayer_tx_gas_limit(msg, header, &chain_config)
            } else {
                least_relayer_tx_gas(msg, false, header, &chain_config)
            }
            .ok_or_else(|| NativeBlockProducerError::RelayerTx {
                index: i,
                reason: "no block can include it".to_string(),
            })?;

            let i_u64: u64 = i
                .try_into()
                .map_err(|_| NativeBlockProducerError::Encoding("message index overflow".into()))?;
            let nonce = start_nonce + i_u64;
            let max_priority_fee = 1_000_000_000u64; // 1 gwei
            let max_fee = base_fee.saturating_add(max_priority_fee);

            let inner = EIP1559Transaction {
                chain_id: self.config.chain_id,
                nonce,
                max_priority_fee_per_gas: U256::from(max_priority_fee),
                max_fee_per_gas: U256::from(max_fee),
                // The tx pays for its calldata, processL1Message runs its own body (nonce
                // check, Merkle-proof verification, event) AND forwards `msg.gas_limit` to
                // the recipient subcall. With less than all three, processL1Message runs out
                // of gas and the deposit is never credited.
                // `select_l1_messages_for_block` budgets selection against this same value.
                gas_limit,
                to: TxKind::Call(NATIVE_ROLLUP_L2_BRIDGE),
                value: U256::zero(),
                data: calldata,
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
    /// canonical. A mempool tx that makes an execution request is taken back, and counts as
    /// failed: no block can have it. With `closing_items`, one after which the access list, with
    /// that many items more, would be past the EIP-7928 item cap is taken back too, and stays in
    /// the pool for a later block.
    async fn fill_transactions(
        &self,
        context: &mut PayloadBuildContext,
        mut relayer_txs: VecDeque<HeadTransaction>,
        closing_items: Option<u64>,
        plan: &BlockPlan,
    ) -> Result<BuiltMempoolTxs, NativeBlockProducerError> {
        let (mut txs, mut blob_txs) = self.blockchain.fetch_mempool_transactions(context)?;
        let mut built = BuiltMempoolTxs::default();
        let relayer_txs_count = relayer_txs.len();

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
            // The block commits to every selected L1 message, so one left without gas for its
            // relayer tx is an error below, and not the end of the block.
            if relayer_txs.is_empty()
                && context.remaining_gas < ethrex_blockchain::constants::TX_GAS_COST
            {
                debug!("NativeBlockProducer: no more gas to run transactions");
                break;
            }
            if relayer_txs.is_empty() && built.included.len() >= plan.max_mempool_txs {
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
            let relayer_tx_error = |reason: String| NativeBlockProducerError::RelayerTx {
                index: relayer_txs_count.saturating_sub(relayer_txs.len() + 1),
                reason,
            };

            // Check if we have enough gas for this specific tx
            if context.remaining_gas < head_tx.tx.gas_limit() {
                if is_relayer_tx {
                    return Err(relayer_tx_error("not enough gas in the block".to_string()));
                }
                debug!(
                    "NativeBlockProducer: skipping tx {}, not enough gas",
                    head_tx.tx.hash(&ethrex_crypto::NativeCrypto)
                );
                txs.pop();
                continue;
            }

            let tx_hash = head_tx.tx.hash(&ethrex_crypto::NativeCrypto);
            if !is_relayer_tx && plan.skipped.contains(&tx_hash) {
                txs.pop();
                continue;
            }

            // Check whether the tx is replay-protected
            let chain_config = self.store.get_chain_config();
            if head_tx.tx.protected() && !chain_config.is_eip155_activated(context.block_number()) {
                if is_relayer_tx {
                    return Err(relayer_tx_error("replay protection check".to_string()));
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
            let mut makes_a_request = false;
            let applied = if is_relayer_tx {
                self.blockchain
                    .apply_tx_to_payload(head_tx, context)
                    .map(|()| true)
            } else {
                self.blockchain
                    .apply_tx_to_payload_if(head_tx, context, |context| {
                        makes_a_request = last_tx_makes_a_request(context);
                        !makes_a_request
                            && !closing_items.is_some_and(|items| {
                                context.exceeds_block_access_list_limit_with(items)
                            })
                    })
            };
            match applied {
                // The L2 bridge takes a message whose own call fails, in a relayer tx that
                // succeeds. If the relayer tx itself reverts, the bridge's nonce has not moved:
                // the message is not processed, and the bridge would refuse every later one.
                Ok(true) if is_relayer_tx => {
                    if !context.receipts.last().is_some_and(|r| r.succeeded) {
                        return Err(relayer_tx_error(format!("tx {tx_hash} reverted")));
                    }
                    if last_tx_makes_a_request(context) {
                        return Err(NativeBlockProducerError::L1MessageMakesARequest {
                            index: relayer_txs_count.saturating_sub(relayer_txs.len() + 1),
                        });
                    }
                }
                Ok(true) => {
                    txs.shift()?;
                    built.included.push(tx_hash);
                }
                Ok(false) if makes_a_request => {
                    debug!("NativeBlockProducer: tx {tx_hash} makes an execution request");
                    txs.pop();
                    built.failed.push(tx_hash);
                }
                Ok(false) => {
                    debug!(
                        "NativeBlockProducer: taking back tx {tx_hash}: the block access list is full"
                    );
                    txs.pop();
                }
                Err(e) => {
                    if is_relayer_tx {
                        return Err(relayer_tx_error(format!("tx {tx_hash}: {e}")));
                    }
                    if context.is_vm_poisoned() {
                        return Err(e.into());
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
        rollup_store: StoreRollup,
        config: NativeBlockProducerConfig,
        blockchain: Arc<Blockchain>,
    ) -> ActorRef<NativeBlockProducer> {
        let producer = Self::new(store, rollup_store, config, blockchain);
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
    async fn handle_abort(
        &mut self,
        _msg: native_block_producer_protocol::Abort,
        ctx: &Context<Self>,
    ) {
        ctx.stop();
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
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::{
        BlockPlan, BuiltBlock, NativeBlockProducer, NativeBlockProducerConfig,
        NativeBlockProducerError, RELAYER_GAS_BODY_ALLOWANCE, relayer_tx_gas_limit,
    };
    use super::{L1Message, NATIVE_ROLLUP_L2_BRIDGE};
    use crate::sequencer::native_rollup::l1_advancer::{
        L1_MESSAGE_PROCESSED_TOPIC, NativeL1Advancer, NativeL1AdvancerError, l1_messages_count,
    };
    use crate::sequencer::native_rollup::l1_watcher::{NativeL1Watcher, filter_unconsumed};
    use crate::sequencer::native_rollup::mock_l1::{CONTRACT, L1_CHAIN_ID, L1State, MockL1};
    use crate::sequencer::native_rollup::settlement::{
        advance_calldata, advance_regular_gas, advance_tx_size, execute_input,
    };
    use bytes::Bytes;
    use ethrex_blockchain::Blockchain;
    use ethrex_blockchain::error::{
        ChainError, InvalidBlockError, InvalidForkChoice, MempoolError,
    };
    use ethrex_blockchain::stateless::StatelessExecutor;
    use ethrex_common::constants::{
        DEFAULT_REQUESTS_HASH, DEPOSIT_TOPIC, POST_OSAKA_GAS_LIMIT_CAP, TX_MAX_GAS_LIMIT_AMSTERDAM,
    };
    use ethrex_common::types::block_execution_witness::amsterdam_chain_config;
    use ethrex_common::types::{
        Block, EIP1559Transaction, Genesis, GenesisAccount, InvalidBlockHeaderError, MAX_TX_SIZE,
        MempoolTransaction, Transaction, TxKind,
    };
    use ethrex_common::{Address, H256, U256};
    use ethrex_crypto::NativeCrypto;
    use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
    use ethrex_l2_sdk::calldata::encode_calldata;
    use ethrex_storage::{DB_COMMIT_THRESHOLD, EngineType, Store};
    use ethrex_storage_rollup::{EngineTypeRollup, SQLStore, StoreRollup};
    use ethrex_vm::system_contracts::{
        CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    };
    use ethrex_vm::{StatelessValidator, intrinsic_gas_dimensions};
    use secp256k1::SecretKey;
    use spawned_concurrency::tasks::ActorStart as _;
    use std::{
        collections::BTreeMap,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };

    /// Reads 30 storage slots, for 63_150 gas.
    const READS_SLOTS: Address = Address::repeat_byte(0xb1);
    /// An account without code.
    const RECIPIENT: Address = Address::repeat_byte(0xde);

    fn relayer() -> Signer {
        Signer::Local(LocalSigner::new(SecretKey::from_slice(&[1; 32]).unwrap()))
    }

    /// Who can reclaim the value of the L1 messages.
    fn beneficiary() -> Signer {
        Signer::Local(LocalSigner::new(SecretKey::from_slice(&[2; 32]).unwrap()))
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
            max_priority_fee_per_gas: U256::from(tip),
            max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
            gas_limit,
            to: TxKind::Call(to),
            signature_r: U256::from(1u64),
            signature_s: U256::from(tip),
            ..Default::default()
        })
    }

    /// The genesis of a native rollup with a gas limit of 15_000_000, as the deployer writes it:
    /// the L2 bridge has its code, and takes messages from [`relayer`]. It has the accounts of
    /// `alloc` too.
    fn native_genesis(alloc: Vec<(Address, GenesisAccount)>) -> Genesis {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/native_l2.json"
        );
        let mut genesis = Genesis::try_from(Path::new(path)).unwrap();
        let bridge = genesis
            .alloc
            .get_mut(&NATIVE_ROLLUP_L2_BRIDGE)
            .expect("the L2 bridge in the genesis");
        let relayer = relayer().address();
        bridge
            .storage
            .insert(U256::zero(), U256::from_big_endian(relayer.as_bytes()));
        genesis
            .alloc
            .insert(relayer, account(Vec::new(), BTreeMap::new()));
        genesis.alloc.extend(alloc);
        genesis
    }

    /// The value of a storage slot after the last block.
    fn storage_at(store: &Store, address: Address, slot: H256) -> U256 {
        let number = store.get_latest_block_number().unwrap();
        let value = store.get_storage_at(number, address, slot).unwrap();
        value.unwrap_or_default()
    }

    /// The next L1 message the L2 bridge takes: its `l1MessageNonce`, in slot 1.
    fn next_l1_message(store: &Store) -> u64 {
        storage_at(store, NATIVE_ROLLUP_L2_BRIDGE, H256::from_low_u64_be(1)).low_u64()
    }

    /// The ether the L2 bridge keeps for `address` from the messages that failed and have it as
    /// their beneficiary: `recoverableBalance[address]`, whose mapping is in slot 4.
    fn recoverable_balance(store: &Store, address: Address) -> U256 {
        let mut preimage = H256::from(address).as_bytes().to_vec();
        preimage.extend(U256::from(4).to_big_endian());
        let slot = H256(ethrex_crypto::keccak::keccak_hash(&preimage));
        storage_at(store, NATIVE_ROLLUP_L2_BRIDGE, slot)
    }

    /// The balance of `address` after the last block.
    async fn balance(store: &Store, address: Address) -> U256 {
        let number = store.get_latest_block_number().unwrap();
        let account = store.get_account_info(number, address).await.unwrap();
        account.unwrap_or_default().balance
    }

    /// The draft of the next block, a second after the last one.
    fn draft(producer: &NativeBlockProducer) -> Block {
        let timestamp = producer.head_header().unwrap().timestamp + 1;
        producer.draft_block(timestamp).unwrap()
    }

    /// The gas limit of the relayer tx of `message` in the next block of `producer`.
    fn relayer_gas(producer: &NativeBlockProducer, message: &L1Message) -> Option<u64> {
        let draft = draft(producer);
        relayer_tx_gas_limit(message, &draft.header, &producer.store.get_chain_config())
    }

    /// A producer on a chain from `genesis` with `txs` in the pool.
    async fn producer(genesis: &Genesis, txs: &[Transaction]) -> (NativeBlockProducer, Store) {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        for tx in txs {
            add_to_pool(&blockchain, tx);
        }
        let rollup_store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
        let config = config(genesis);
        let producer = NativeBlockProducer::new(store.clone(), rollup_store, config, blockchain);
        (producer, store)
    }

    fn config(genesis: &Genesis) -> NativeBlockProducerConfig {
        NativeBlockProducerConfig {
            block_time_ms: 1_000,
            coinbase: Address::from_low_u64_be(0xfeed),
            block_gas_limit: genesis.gas_limit,
            chain_id: genesis.config.chain_id,
            relayer_signer: relayer(),
        }
    }

    fn add_to_pool(blockchain: &Blockchain, tx: &Transaction) {
        let sender = tx.sender(&NativeCrypto).unwrap();
        let pooled = MempoolTransaction::new(tx.clone(), sender);
        let hash = tx.hash(&NativeCrypto);
        blockchain
            .mempool
            .add_transaction(hash, sender, pooled, None, None)
            .unwrap();
    }

    /// The last block.
    async fn head(store: &Store) -> Block {
        let number = store.get_latest_block_number().unwrap();
        let header = store.get_block_header(number).unwrap().unwrap();
        let body = store.get_block_body(number).await.unwrap().unwrap();
        Block::new(header, body)
    }

    /// Whether the EXECUTE precompile accepts the block of `input`.
    fn execute_accepts(input: &[u8]) -> bool {
        let input = ethrex_guest_program::l1::decode_stateless_input(input).unwrap();
        let executor = StatelessExecutor {
            crypto: Arc::new(NativeCrypto),
        };
        // The result starts with a hash, and then has whether the block is valid.
        executor.verify(&input).unwrap().get(32) == Some(&1)
    }

    /// The head, which the EXECUTE precompile accepts by the input that is stored for it.
    async fn settleable_head(producer: &NativeBlockProducer, store: &Store) -> Block {
        let block = head(store).await;
        let input = producer.rollup_store.get_execute_input(block.hash()).await;
        assert!(execute_accepts(&input.unwrap().expect("the input")));
        block
    }

    /// Produces the next block, a second after the last one, and returns the head after it. The
    /// EXECUTE precompile accepts the block, by the input that is stored for it.
    async fn produce(producer: &mut NativeBlockProducer, store: &Store) -> Block {
        let timestamp = producer.head_header().unwrap().timestamp + 1;
        producer.produce_block_at(timestamp).await.expect("a block");
        settleable_head(producer, store).await
    }

    /// Gives `producer` a clock that only the test moves. It has the milliseconds since the UNIX
    /// epoch.
    fn set_clock(producer: &mut NativeBlockProducer) -> Arc<AtomicU64> {
        let clock = Arc::new(AtomicU64::new(0));
        let time = clock.clone();
        producer.clock = Arc::new(move || Ok(Duration::from_millis(time.load(Ordering::SeqCst))));
        clock
    }

    /// Makes `code` the EIP-7002 contract of `genesis`, which the system calls that end a block
    /// run.
    fn run_at_the_end_of_blocks(genesis: &mut Genesis, code: Vec<u8>) {
        let contract = genesis
            .alloc
            .get_mut(&WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address)
            .expect("the EIP-7002 contract in the genesis");
        contract.code = Bytes::from(code);
    }

    /// Queues `count` withdrawal requests in the EIP-7002 contract of `genesis`: the system call
    /// that ends the next block dequeues them.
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

    /// A producer told to stop SHALL end, and produce no block after it did: the store is shut down
    /// then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_producer_ends_and_produces_no_more() {
        let (producer, store) = producer(&genesis(840_000, vec![], &[]), &[]).await;
        let block_time = Duration::from_millis(producer.config.block_time_ms);
        let actor = producer.start();
        let wait = Duration::from_secs(20);
        let produced = async {
            while store.get_latest_block_number().unwrap() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(wait, produced).await.expect("a block");

        actor
            .send(super::native_block_producer_protocol::Abort)
            .unwrap();
        tokio::time::timeout(wait, actor.join())
            .await
            .expect("ended");
        let head = store.get_latest_block_number().unwrap();
        tokio::time::sleep(block_time * 2).await;
        assert_eq!(store.get_latest_block_number().unwrap(), head);
        store.shutdown().await.unwrap();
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
    /// wait in the queue for the next block. The gas limit, 840_000, allows 420 items. Each
    /// message's call reads the balance of every precompile and 175 slots, and the end of the
    /// block reads 52 slots more: the items of one message fit, and not those of two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_messages_past_the_access_list_limit_wait_for_the_next_block() {
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        code.extend(reads(1, 175, true));
        let bridge = (NATIVE_ROLLUP_L2_BRIDGE, account(code, BTreeMap::new()));
        let mut genesis = genesis(840_000, vec![bridge], &[]);
        run_at_the_end_of_blocks(&mut genesis, reads(1, 52, false));
        let (mut producer, store) = producer(&genesis, &[]).await;
        let message = |sender| L1Message {
            sender: Address::from_low_u64_be(sender),
            to: RECIPIENT,
            refund_to: beneficiary().address(),
            nonce: U256::from(sender),
            value: U256::zero(),
            gas_limit: 0,
            data: Bytes::new(),
            data_hash: H256::zero(),
        };
        producer
            .pending_l1_messages
            .extend([message(0x1000), message(0x2000)]);
        let draft = draft(&producer);
        assert_eq!(
            producer.select_l1_messages_for_block(&draft.header).len(),
            2
        );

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
    /// transaction. One of them writes to storage here, after the block's transfer, and a node
    /// that executes the block finds the same access list. A mempool tx that fails on the block,
    /// for a nonce ahead of its sender's, leaves the pool with the one included once the block
    /// is canonical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_whose_closing_calls_write_to_storage_is_valid() {
        let chain_id = genesis(0, vec![], &[]).config.chain_id;
        let transfer = user_tx(chain_id, RECIPIENT, 21_000, 1);
        let mut nonce_ahead = user_tx(chain_id, RECIPIENT, 21_000, 3);
        if let Transaction::EIP1559Transaction(tx) = &mut nonce_ahead {
            tx.nonce = 5;
        }
        let txs = [transfer.clone(), nonce_ahead.clone()];
        let mut genesis = genesis(100_000, vec![], &txs);
        // NUMBER PUSH0 SSTORE
        run_at_the_end_of_blocks(&mut genesis, vec![0x43, 0x5f, 0x55]);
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
        let address = WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address;
        assert_eq!(storage_at(&store, address, H256::zero()), U256::one());
        assert_valid(genesis, &[block]).await;
    }

    /// A mempool tx that fails on a block the producer then builds again, for the EIP-7928
    /// item cap, stays in the pool, and the block built again includes it. The relayer sends
    /// it with nonce 1: it fails on the block with two L1 messages, whose relayer txs take
    /// nonces 0 and 1, and the access list of that block is past the cap, so the block is built
    /// again with one message, where nonce 1 is the relayer's next. The gas limit, 840_000,
    /// allows 420 items. Each message's call reads the balance of every precompile and 175
    /// slots, and the end of the block reads 52 slots more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_failing_on_a_block_built_again_stays_in_the_pool() {
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        code.extend(reads(1, 175, true));
        let bridge = (NATIVE_ROLLUP_L2_BRIDGE, account(code, BTreeMap::new()));
        let mut genesis = genesis(840_000, vec![bridge], &[]);
        run_at_the_end_of_blocks(&mut genesis, reads(1, 52, false));
        let mut relayer_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: genesis.config.chain_id,
            nonce: 1,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(1_000_000_000_001u64),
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
            refund_to: beneficiary().address(),
            nonce: U256::from(sender),
            value: U256::zero(),
            gas_limit: 0,
            data: Bytes::new(),
            data_hash: H256::zero(),
        };
        producer
            .pending_l1_messages
            .extend([message(0x1000), message(0x2000)]);
        let draft = draft(&producer);
        let messages = producer.select_l1_messages_for_block(&draft.header);
        assert_eq!(messages.len(), 2);

        // The first build, which the producer discards.
        let build = producer.build_block(draft, &BlockPlan::new(messages)).await;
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

    fn message(nonce: u64, gas_limit: u64, data: Bytes) -> L1Message {
        L1Message {
            sender: Address::from_low_u64_be(0x1000 + nonce),
            to: RECIPIENT,
            refund_to: beneficiary().address(),
            nonce: U256::from(nonce),
            value: U256::zero(),
            gas_limit,
            data_hash: H256(ethrex_crypto::keccak::keccak_hash(&data)),
            data,
        }
    }

    fn nonces<'a>(messages: impl IntoIterator<Item = &'a L1Message>) -> Vec<u64> {
        let messages = messages.into_iter();
        messages.map(|message| message.nonce.low_u64()).collect()
    }

    fn pending_nonces(producer: &NativeBlockProducer) -> Vec<u64> {
        nonces(&producer.pending_l1_messages)
    }

    /// The messages the next block starts with, before any whose relayer tx fails waits.
    fn selected_nonces(producer: &NativeBlockProducer) -> Vec<u64> {
        let draft = draft(producer);
        nonces(&producer.select_l1_messages_for_block(&draft.header))
    }

    /// `NativeRollup.advance()` settles a block only if its gas limit is the rollup's
    /// `l2GasLimit`. While the parent's gas limit is too far from it for that, no block is
    /// produced: the head, the pool and the L1 messages stay as they are.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_has_the_gas_limit_the_rollup_settles() {
        let l2_gas_limit = 15_000_000;
        let chain_id = genesis(0, vec![], &[]).config.chain_id;
        let transfer = user_tx(chain_id, RECIPIENT, 21_000, 1);
        let txs = std::slice::from_ref(&transfer);
        let bridge = (
            NATIVE_ROLLUP_L2_BRIDGE,
            account(vec![0x00], BTreeMap::new()),
        );
        // A block's gas limit is less than a 1024th of its parent's away from it.
        for (parent_gas_limit, reaches) in [
            (l2_gas_limit, true),
            (14_985_367, true),
            (14_985_366, false),
            (15_014_661, true),
            (15_014_662, false),
            (1_000_000, false),
            (30_000_000, false),
        ] {
            let case = format!("parent gas limit {parent_gas_limit}");
            let genesis = genesis(parent_gas_limit, vec![bridge.clone()], txs);
            let (mut producer, store) = producer(&genesis, txs).await;
            producer.config.block_gas_limit = l2_gas_limit;
            producer
                .pending_l1_messages
                .push_back(message(0, 1_000, Bytes::new()));

            if reaches {
                let block = produce(&mut producer, &store).await;
                assert_eq!(block.header.gas_limit, l2_gas_limit, "{case}");
                assert_eq!(block.body.transactions.len(), 2, "{case}");
                assert!(pending_nonces(&producer).is_empty(), "{case}");
                assert_valid(genesis, &[block]).await;
                continue;
            }
            for _ in 0..2 {
                let result = producer.produce_block_at(1).await;
                assert!(
                    matches!(
                        result,
                        Err(NativeBlockProducerError::GasLimitNotSettleable {
                            number: 1,
                            required,
                            ..
                        }) if required == l2_gas_limit
                    ),
                    "{case}: {result:?}"
                );
            }
            assert_eq!(store.get_latest_block_number().unwrap(), 0, "{case}");
            assert_eq!(pending_nonces(&producer), [0], "{case}");
            let hash = transfer.hash(&NativeCrypto);
            assert!(producer.blockchain.mempool.contains_tx(hash).unwrap());
        }
    }

    /// An L1 message whose relayer tx does not fit in the gas the ones before it leave waits,
    /// with the ones after it, for the next block.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_over_the_remaining_gas_waits_for_the_next_block() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        producer.pending_l1_messages.extend([
            message(0, 8_000_000, Bytes::new()),
            message(1, 8_000_000, Bytes::new()),
            message(2, 1_000, Bytes::new()),
        ]);

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions.len(), 1);
        assert_eq!(pending_nonces(&producer), [1, 2]);
        let second = produce(&mut producer, &store).await;
        assert_eq!(second.body.transactions.len(), 2);
        assert!(pending_nonces(&producer).is_empty());
        assert_eq!(next_l1_message(&store), 3);
        assert_valid(genesis, &[first, second]).await;
    }

    /// From Osaka until Amsterdam, no block can have a relayer tx over the EIP-7825 cap: its
    /// message waits, with the ones after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_over_the_transaction_gas_limit_cap_waits() {
        let cap = POST_OSAKA_GAS_LIMIT_CAP;
        let mut genesis = genesis(60_000_000, vec![], &[]);
        for amsterdam in [false, true] {
            genesis.config.amsterdam_time = amsterdam.then_some(0);
            genesis.slot_number = amsterdam.then_some(0);
            let (mut producer, _) = producer(&genesis, &[]).await;
            let under = message(0, cap / 2, Bytes::new());
            let over = message(1, cap, Bytes::new());
            assert!(relayer_gas(&producer, &under).unwrap() <= cap);
            assert!(relayer_gas(&producer, &over).unwrap() > cap);
            producer
                .pending_l1_messages
                .extend([under, over, message(2, 0, Bytes::new())]);
            // At Amsterdam, EIP-8037 bounds only the regular gas, and the messages go in.
            let selected: &[u64] = if amsterdam { &[0, 1, 2] } else { &[0] };
            assert_eq!(selected_nonces(&producer), selected);
        }
    }

    /// The relayer tx of a message has the gas for its calldata (EIP-7623, EIP-7976) on top of
    /// what the L2 bridge uses and of what the message asks for: messages with 5 KB of data are
    /// in the next block, whether they ask for a lot of gas or next to none, and the recipient
    /// gets all of it. The first one creates the bridge's nonce slot, and they come with another,
    /// so that they have Merkle proofs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_with_large_calldata_gets_the_gas_it_asked_for() {
        // GAS PUSH0 SSTORE CALLDATASIZE PUSH1 1 SSTORE: the gas the call has after GAS, and the
        // size of its data.
        let recorder = Address::repeat_byte(0xb3);
        let code = vec![0x5a, 0x5f, 0x55, 0x36, 0x60, 0x01, 0x55];
        let genesis = native_genesis(vec![(recorder, account(code, BTreeMap::new()))]);
        for byte in [0x00, 0xff] {
            let (mut producer, store) = producer(&genesis, &[]).await;
            let gas_limit = 400_000;
            let data = Bytes::from(vec![byte; 5_000]);
            let mut large = message(0, gas_limit, data.clone());
            large.to = recorder;
            producer.pending_l1_messages.extend([
                large,
                message(1, 1_000, data),
                message(2, 1_000, Bytes::new()),
            ]);

            let block = produce(&mut producer, &store).await;
            assert_eq!(block.body.transactions.len(), 3);
            assert!(pending_nonces(&producer).is_empty());
            assert_eq!(next_l1_message(&store), 3);
            let recorded = storage_at(&store, recorder, H256::zero());
            assert_eq!(recorded, U256::from(gas_limit - 2));
            let size = storage_at(&store, recorder, H256::from_low_u64_be(1));
            assert_eq!(size, U256::from(5_000));
            assert_valid(genesis.clone(), &[block]).await;
        }
    }

    /// The body allowance covers the most the L2 bridge does for a message, whatever its relayer
    /// tx has left of the gas for its calldata. That is on the first message, which creates the
    /// slot of the bridge's nonce: the bridge sends the value to a new account, or keeps it for
    /// the beneficiary in a new slot after a call that used all its gas.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn body_allowance_covers_the_bridge() {
        // JUMPDEST PUSH0 JUMP: uses all its gas.
        let burner = Address::repeat_byte(0xb2);
        let alloc = vec![(burner, account(vec![0x5b, 0x5f, 0x56], BTreeMap::new()))];
        let genesis = native_genesis(alloc);
        let value = U256::from(7);
        let new_account = Address::repeat_byte(0xc1);
        // The point evaluation precompile, which is no account yet, fails on empty data.
        let failing_precompile = Address::from_low_u64_be(0x0a);
        for (to, fails) in [
            (new_account, false),
            (burner, true),
            (failing_precompile, true),
        ] {
            for gas_limit in [1, 21_000, 1_000_000] {
                let case = format!("to {to:?}, gas limit {gas_limit}");
                let (mut producer, store) = producer(&genesis, &[]).await;
                let mut message = message(0, gas_limit, Bytes::new());
                message.to = to;
                message.value = value;
                producer.pending_l1_messages.push_back(message);
                let block = produce(&mut producer, &store).await;
                assert_eq!(block.body.transactions.len(), 1, "{case}");
                assert!(pending_nonces(&producer).is_empty(), "{case}");
                assert_eq!(next_l1_message(&store), 1, "{case}");
                let kept = if fails { value } else { U256::zero() };
                let beneficiary = beneficiary().address();
                assert_eq!(recoverable_balance(&store, beneficiary), kept, "{case}");
                let tx = block.body.transactions.first().expect("the relayer tx");
                let config = &genesis.config;
                let calldata_gas =
                    intrinsic_gas_dimensions(tx, relayer().address(), config.fork(0), 0).unwrap();
                let receipt = store.get_receipt(1, 0).await.unwrap().expect("a receipt");
                let used = receipt.cumulative_gas_used - calldata_gas.0;
                let reserved = RELAYER_GAS_BODY_ALLOWANCE + gas_limit * 64 / 63;
                assert!(used <= reserved, "{case}: {used} over {reserved}");
                assert_valid(genesis.clone(), &[block]).await;
            }
        }
    }

    /// The recipient of a message chooses how much data its call returns, or reverts with. The L2
    /// bridge does not copy it: the copy would cost the bridge as much gas as the message asked
    /// for, and the relayer tx would revert on every block.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recipient_cannot_make_the_relayer_tx_revert_with_its_return_data() {
        for (end, fails) in [(0xf3, false), (0xfd, true)] {
            // PUSH3 655_360 PUSH0 RETURN or REVERT: 880_640 gas of memory.
            let recipient = Address::repeat_byte(0xb5);
            let code = vec![0x62, 0x0a, 0x00, 0x00, 0x5f, end];
            let genesis = native_genesis(vec![(recipient, account(code, BTreeMap::new()))]);
            let (mut producer, store) = producer(&genesis, &[]).await;
            let value = U256::from(7);
            let mut large = message(0, 1_000_000, Bytes::new());
            large.to = recipient;
            large.value = value;
            producer
                .pending_l1_messages
                .extend([large, message(1, 1_000, Bytes::new())]);

            let block = produce(&mut producer, &store).await;
            assert_eq!(block.body.transactions.len(), 2, "ends with {end:#x}");
            assert!(pending_nonces(&producer).is_empty());
            assert_eq!(next_l1_message(&store), 2);
            let kept = if fails { value } else { U256::zero() };
            assert_eq!(recoverable_balance(&store, beneficiary().address()), kept);
            assert_valid(genesis, &[block]).await;
        }
    }

    /// The L2 bridge takes a message whose own call fails: its relayer tx succeeds, the bridge
    /// keeps the value for the beneficiary, and the message leaves the queue. A message whose
    /// relayer tx reverts, here for a nonce that is not the bridge's next, is not processed: it
    /// waits with the ones after it, no block has its relayer tx, and the blocks go on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_whose_relayer_tx_reverts_stays_in_the_queue() {
        // PUSH0 PUSH0 REVERT
        let reverter = Address::repeat_byte(0xb4);
        let alloc = vec![(reverter, account(vec![0x5f, 0x5f, 0xfd], BTreeMap::new()))];
        let genesis = native_genesis(alloc);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let value = U256::from(7);
        let mut failing = message(0, 50_000, Bytes::new());
        failing.to = reverter;
        failing.value = value;
        producer.pending_l1_messages.extend([
            failing,
            message(5, 1_000, Bytes::new()),
            message(6, 1_000, Bytes::new()),
        ]);
        assert_eq!(selected_nonces(&producer), [0, 5, 6]);

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions.len(), 1);
        assert_eq!(pending_nonces(&producer), [5, 6]);
        assert_eq!(next_l1_message(&store), 1);
        assert_eq!(recoverable_balance(&store, beneficiary().address()), value);
        let second = produce(&mut producer, &store).await;
        assert!(second.body.transactions.is_empty());
        assert_eq!(second.header.parent_beacon_block_root, Some(H256::zero()));
        assert_eq!(pending_nonces(&producer), [5, 6]);
        assert_eq!(next_l1_message(&store), 1);

        // Once the message the bridge expects is there, the queue moves again.
        producer.pending_l1_messages.clear();
        producer
            .pending_l1_messages
            .push_back(message(1, 1_000, Bytes::new()));
        let third = produce(&mut producer, &store).await;
        assert_eq!(third.body.transactions.len(), 1);
        assert!(pending_nonces(&producer).is_empty());
        assert_eq!(next_l1_message(&store), 2);
        assert_valid(genesis, &[first, second, third]).await;
    }

    /// A message that asks for more gas than a block can give it, which `sendL1Message` does
    /// not accept, takes a whole block, and does not hold up the ones after it. One whose data
    /// alone costs more than a block has waits, with the ones after it, and the blocks go on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_over_the_gas_of_a_block_does_not_stop_the_chain() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let block_gas = genesis.gas_limit;
        for gas_limit in [block_gas, u64::MAX] {
            let over = message(0, gas_limit, Bytes::from(vec![0xff; 5_000]));
            assert_eq!(relayer_gas(&producer, &over), Some(block_gas));
        }
        // At 64 gas for each byte (EIP-7976), 15_360_000.
        let too_large = message(1, 1, Bytes::from(vec![0xff; 240_000]));
        assert_eq!(relayer_gas(&producer, &too_large), None);
        producer.pending_l1_messages.extend([
            message(0, block_gas, Bytes::from(vec![0xff; 5_000])),
            too_large,
            message(2, 1_000, Bytes::new()),
        ]);

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions.len(), 1);
        assert_eq!(pending_nonces(&producer), [1, 2]);
        assert_eq!(next_l1_message(&store), 1);
        let second = produce(&mut producer, &store).await;
        assert!(second.body.transactions.is_empty());
        assert_eq!(pending_nonces(&producer), [1, 2]);
        assert_valid(genesis, &[first, second]).await;
    }

    /// A relayer tx pays the base fee of the block it goes in, which after a full block is an
    /// eighth over its parent's: more than the parent's and the tip from 8 gwei on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relayer_tx_pays_the_base_fee_of_its_block() {
        let chain_id = genesis(0, vec![], &[]).config.chain_id;
        // JUMPDEST PUSH0 JUMP: uses all its gas.
        let burner = Address::repeat_byte(0xb2);
        let burn = user_tx(chain_id, burner, 990_000, 1);
        let txs = std::slice::from_ref(&burn);
        let alloc = vec![
            (
                NATIVE_ROLLUP_L2_BRIDGE,
                account(vec![0x00], BTreeMap::new()),
            ),
            (burner, account(vec![0x5b, 0x5f, 0x56], BTreeMap::new())),
        ];
        let mut genesis = genesis(1_000_000, alloc, txs);
        genesis.base_fee_per_gas = Some(100_000_000_000);
        let (mut producer, store) = producer(&genesis, txs).await;

        let full = produce(&mut producer, &store).await;
        assert_eq!(full.header.gas_used, 990_000);
        producer
            .pending_l1_messages
            .push_back(message(0, 1_000, Bytes::new()));
        let block = produce(&mut producer, &store).await;
        let parent_base_fee = full.header.base_fee_per_gas.unwrap();
        let base_fee = block.header.base_fee_per_gas.unwrap();
        assert!(base_fee > parent_base_fee + 1_000_000_000);
        assert_eq!(block.body.transactions.len(), 1);
        assert!(pending_nonces(&producer).is_empty());
        assert_valid(genesis, &[full, block]).await;
    }

    /// `tx` with `value` and `data`.
    fn with_call(mut tx: Transaction, value: u64, data: Vec<u8>) -> Transaction {
        if let Transaction::EIP1559Transaction(tx) = &mut tx {
            tx.value = U256::from(value);
            tx.data = Bytes::from(data);
        }
        tx
    }

    /// The senders of `txs`, funded.
    fn senders(txs: &[Transaction]) -> impl Iterator<Item = (Address, GenesisAccount)> + '_ {
        txs.iter().map(|tx| {
            let sender = tx.sender(&NativeCrypto).unwrap();
            (sender, account(Vec::new(), BTreeMap::new()))
        })
    }

    fn in_pool(producer: &NativeBlockProducer, tx: &Transaction) -> bool {
        let hash = tx.hash(&NativeCrypto);
        producer.blockchain.mempool.contains_tx(hash).unwrap()
    }

    /// Code that calls each of `contracts` without data.
    fn calls(contracts: &[Address]) -> Vec<u8> {
        let mut code = Vec::new();
        for contract in contracts {
            // PUSH0 PUSH0 PUSH0 PUSH0 PUSH20 contract GAS STATICCALL POP
            code.extend([0x5f, 0x5f, 0x5f, 0x5f, 0x73]);
            code.extend(contract.as_bytes());
            code.extend([0x5a, 0xfa, 0x50]);
        }
        code
    }

    /// Accounts with 20_000 bytes of code each: with a gas limit of 15_000_000, the EXECUTE
    /// input of a block has room for one, and not for two.
    fn large_contracts() -> [(Address, GenesisAccount); 2] {
        [0xe1, 0xe2].map(|byte| {
            // STOP, and what follows is never run.
            let code = [vec![0x00], vec![byte; 19_999]].concat();
            (Address::repeat_byte(byte), account(code, BTreeMap::new()))
        })
    }

    /// `NativeRollup.advance()` settles no block with execution requests, so none is made
    /// canonical. Here the EIP-7002 queue has one from before the first block, which every block
    /// would dequeue: the producer stops with an error, and the pool and the L1 messages stay as
    /// they are.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_with_execution_requests_is_never_canonical() {
        let transfer = user_tx(1, RECIPIENT, 21_000, 1);
        let txs = std::slice::from_ref(&transfer);
        let mut genesis = native_genesis(senders(txs).collect());
        queue_withdrawal_requests(&mut genesis, 1);
        let (mut producer, store) = producer(&genesis, txs).await;
        let messages = [message(0, 1_000, Bytes::new()), message(1, 0, Bytes::new())];
        producer.pending_l1_messages.extend(messages);
        for _ in 0..2 {
            let result = producer.produce_block_at(1).await;
            assert!(
                matches!(
                    result,
                    Err(NativeBlockProducerError::NotSettleable { number: 1, .. })
                ),
                "{result:?}"
            );
            assert_eq!(store.get_latest_block_number().unwrap(), 0);
            assert_eq!(pending_nonces(&producer), [0, 1]);
            assert!(in_pool(&producer, &transfer));
        }
    }

    /// A mempool tx that makes an execution request, itself or through a contract, is in no
    /// block, and leaves the pool. The other txs of the block are not held up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_that_makes_an_execution_request_leaves_the_pool() {
        // CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY, and a call with that data and the tx's value:
        // PUSH0 PUSH0 CALLDATASIZE PUSH0 CALLVALUE PUSH20 contract GAS CALL
        let forwarder = Address::repeat_byte(0xf0);
        let mut code = vec![0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x5f, 0x36, 0x5f, 0x34, 0x73];
        code.extend(CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address.as_bytes());
        code.extend([0x5a, 0xf1]);
        let withdrawals = WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address;
        let requests = [
            with_call(user_tx(1, withdrawals, 1_000_000, 9), 1, vec![1; 56]),
            with_call(user_tx(1, forwarder, 1_500_000, 8), 1, vec![1; 96]),
        ];
        let transfer = user_tx(1, RECIPIENT, 21_000, 1);
        // Fails, and so makes no request: it pays no fee.
        let no_fee = with_call(user_tx(1, withdrawals, 1_000_000, 7), 0, vec![1; 56]);
        let txs = [&requests[..], &[transfer.clone(), no_fee.clone()]].concat();
        let mut alloc: Vec<_> = senders(&txs).collect();
        alloc.push((forwarder, account(code, BTreeMap::new())));
        let genesis = native_genesis(alloc);
        let (mut producer, store) = producer(&genesis, &txs).await;

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions, [no_fee, transfer]);
        assert_eq!(first.header.requests_hash, Some(*DEFAULT_REQUESTS_HASH));
        for tx in &requests {
            assert!(!in_pool(&producer, tx));
        }
        let second = produce(&mut producer, &store).await;
        assert!(second.body.transactions.is_empty());
        assert_valid(genesis, &[first, second]).await;
    }

    /// An L1 message that makes an execution request is processed without its call: the bridge
    /// keeps its value for the beneficiary, and the messages after it are not held up. The
    /// recipient, a system contract, could never reclaim it. The beneficiary does, once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_that_makes_an_execution_request_is_processed_without_its_call() {
        let withdrawals = WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address;
        let refund_to = beneficiary().address();
        let genesis = native_genesis(vec![(refund_to, account(Vec::new(), BTreeMap::new()))]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let mut request = message(1, 2_000_000, Bytes::from(vec![1; 56]));
        request.to = withdrawals;
        let one_ether = U256::from(1_000_000_000_000_000_000u64);
        request.value = one_ether;
        let mut transfers = [0, 2].map(|nonce| message(nonce, 100_000, Bytes::new()));
        for transfer in &mut transfers {
            transfer.value = U256::from(5);
        }
        let [before, after] = transfers;
        producer
            .pending_l1_messages
            .extend([before, request, after]);

        let block = produce(&mut producer, &store).await;
        assert_eq!(block.body.transactions.len(), 3);
        assert_eq!(block.header.requests_hash, Some(*DEFAULT_REQUESTS_HASH));
        assert!(pending_nonces(&producer).is_empty());
        assert_eq!(next_l1_message(&store), 3);
        assert_eq!(recoverable_balance(&store, withdrawals), U256::zero());
        assert_eq!(recoverable_balance(&store, refund_to), one_ether);
        assert_eq!(balance(&store, RECIPIENT).await, U256::from(10));
        assert_eq!(l1_messages_count(&store, &block).await.unwrap(), 3);

        let mut blocks = vec![block];
        for (nonce, claimed) in [(0, one_ether), (1, U256::zero())] {
            let bridge_before = balance(&store, NATIVE_ROLLUP_L2_BRIDGE).await;
            let before = balance(&store, refund_to).await;
            let mut claim = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: genesis.config.chain_id,
                nonce,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(10_000_000_000u64),
                gas_limit: 200_000,
                to: TxKind::Call(NATIVE_ROLLUP_L2_BRIDGE),
                data: Bytes::from(encode_calldata("claimRecoverable()", &[]).unwrap()),
                ..Default::default()
            });
            claim.sign_inplace(&beneficiary()).await.unwrap();
            add_to_pool(&producer.blockchain, &claim);
            blocks.push(produce(&mut producer, &store).await);

            let number = store.get_latest_block_number().unwrap();
            let receipt = store.get_receipt(number, 0).await.unwrap().unwrap();
            assert_eq!(receipt.succeeded, !claimed.is_zero());
            assert_eq!(recoverable_balance(&store, refund_to), U256::zero());
            let bridge = balance(&store, NATIVE_ROLLUP_L2_BRIDGE).await;
            assert_eq!(bridge_before - bridge, claimed);
            // Besides the ether it gets, the beneficiary pays the fee of its transaction.
            let fee = before + claimed - balance(&store, refund_to).await;
            assert!(!fee.is_zero() && fee <= U256::from(200_000 * 10_000_000_000u64));
        }
        assert_valid(genesis, &blocks).await;
    }

    /// Only the deposit events of the deposit contract are execution requests (EIP-6110), as when
    /// the requests of a block are extracted. The contract can emit others: the tx that makes it
    /// is in the block, and the call of the L1 message that does is made.
    ///
    /// The EXECUTE precompile has its own deposit contract, whatever the chain config of the L2
    /// says, so the events of a contract there are requests too. The L2 would extract none from
    /// them, and make a block that the precompile refuses.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_deposit_events_of_a_deposit_contract_are_execution_requests() {
        // PUSH0 CALLDATALOAD PUSH0 PUSH0 LOG1: an event whose topic is the data of the call.
        let code = vec![0x5f, 0x35, 0x5f, 0x5f, 0xa1];
        let value = U256::from(7);
        let of_execute = amsterdam_chain_config(1).deposit_contract_address;
        let other = Address::repeat_byte(0xd0);
        // A contract, the deposit contract in the chain config of the L2, and an event of the
        // first.
        let cases = [
            (other, other, H256::repeat_byte(0x11), false),
            (other, other, *DEPOSIT_TOPIC, true),
            (other, Address::zero(), *DEPOSIT_TOPIC, false),
            (of_execute, Address::zero(), H256::repeat_byte(0x11), false),
            (of_execute, Address::zero(), *DEPOSIT_TOPIC, true),
            (of_execute, other, *DEPOSIT_TOPIC, true),
        ];
        for (deposit_contract, in_config, topic, request) in cases {
            let topic = topic.as_bytes().to_vec();
            let tx = with_call(user_tx(1, deposit_contract, 100_000, 1), 0, topic.clone());
            let txs = std::slice::from_ref(&tx);
            let mut alloc: Vec<_> = senders(txs).collect();
            alloc.push((deposit_contract, account(code.clone(), BTreeMap::new())));
            let mut genesis = native_genesis(alloc);
            genesis.config.deposit_contract_address = in_config;
            let (mut producer, store) = producer(&genesis, txs).await;
            let mut message = message(0, 100_000, Bytes::from(topic));
            message.to = deposit_contract;
            message.value = value;
            producer.pending_l1_messages.push_back(message);
            let before = balance(&store, deposit_contract).await;

            let block = produce(&mut producer, &store).await;
            assert_eq!(block.body.transactions.contains(&tx), !request);
            assert!(!in_pool(&producer, &tx));
            assert_eq!(next_l1_message(&store), 1);
            let received = balance(&store, deposit_contract).await - before;
            let kept = recoverable_balance(&store, beneficiary().address());
            let expected = if request {
                (U256::zero(), value)
            } else {
                (value, U256::zero())
            };
            assert_eq!((received, kept), expected);
            assert_eq!(block.header.requests_hash, Some(*DEFAULT_REQUESTS_HASH));
            assert_valid(genesis, &[block]).await;
        }
    }

    /// A block has no more txs than `NativeRollup.advance()` can settle with the witness of what
    /// they read. The tx that reads two large contracts is in no block, so it leaves the pool,
    /// once a block without L1 messages shows that it is not for them. The ones that read one
    /// each are in two blocks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transactions_past_the_settlement_gas_wait_or_leave_the_pool() {
        let reader = Address::repeat_byte(0xe0);
        let large = large_contracts();
        let [one, other] = large.each_ref().map(|(address, _)| *address);
        let reads_both = user_tx(1, reader, 100_000, 9);
        let reads_one = user_tx(1, one, 100_000, 8);
        let reads_other = user_tx(1, other, 100_000, 7);
        let transfer = user_tx(1, RECIPIENT, 21_000, 6);
        let txs = [
            reads_both.clone(),
            reads_one.clone(),
            reads_other.clone(),
            transfer.clone(),
        ];
        let mut alloc: Vec<_> = senders(&txs).chain(large).collect();
        alloc.push((reader, account(calls(&[one, other]), BTreeMap::new())));
        let genesis = native_genesis(alloc);
        let (mut producer, store) = producer(&genesis, &txs).await;
        producer
            .pending_l1_messages
            .push_back(message(0, 1_000, Bytes::new()));

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions.len(), 2);
        assert_eq!(first.body.transactions.get(1), Some(&reads_one));
        assert!(pending_nonces(&producer).is_empty());
        for (tx, waits) in txs.iter().zip([true, false, true, true]) {
            assert_eq!(in_pool(&producer, tx), waits);
        }
        let second = produce(&mut producer, &store).await;
        assert_eq!(second.body.transactions, [reads_other, transfer]);
        assert!(!in_pool(&producer, &reads_both));
        assert_valid(genesis, &[first, second]).await;
    }

    /// An L1 message whose call reads more state than a block that `NativeRollup.advance()`
    /// settles can have is processed without its call, and the bridge goes on. Messages that fit
    /// only apart are in two blocks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_messages_past_the_settlement_gas_do_not_stop_the_bridge() {
        let reader = Address::repeat_byte(0xe0);
        let large = large_contracts();
        let [one, other] = large.each_ref().map(|(address, _)| *address);
        let mut alloc = Vec::from(large);
        alloc.push((reader, account(calls(&[one, other]), BTreeMap::new())));
        let genesis = native_genesis(alloc);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let to = |nonce, to| {
            let mut message = message(nonce, 100_000, Bytes::new());
            message.to = to;
            message.value = U256::from(7);
            message
        };
        producer.pending_l1_messages.extend([
            to(0, one),
            to(1, other),
            to(2, reader),
            to(3, RECIPIENT),
        ]);

        let mut blocks = Vec::new();
        for pending in [&[1, 2, 3][..], &[2, 3], &[3], &[]] {
            blocks.push(produce(&mut producer, &store).await);
            assert_eq!(pending_nonces(&producer), pending);
        }
        assert_eq!(next_l1_message(&store), 4);
        // Only the call to the contract that reads both is not made.
        for (address, received) in [(one, 7), (other, 7), (reader, 0), (RECIPIENT, 7)] {
            let before = genesis.alloc.get(&address).map(|account| account.balance);
            let after = balance(&store, address).await;
            assert_eq!(after - before.unwrap_or_default(), U256::from(received));
        }
        let kept = recoverable_balance(&store, beneficiary().address());
        assert_eq!(kept, U256::from(7));
        assert_valid(genesis, &blocks).await;
    }

    /// After a restart, the watcher queues every message that the L1 contract does not have as
    /// consumed. The L2 has processed two of them here, in blocks that are not settled yet: the
    /// producer drops those, and the bridge goes on with the next one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_ahead_of_the_l1_does_not_process_messages_again() {
        let genesis = native_genesis(vec![]);
        let (mut before, store) = producer(&genesis, &[]).await;
        let recorded: Vec<_> = (0..4)
            .map(|nonce| message(nonce, 1_000, Bytes::new()))
            .collect();
        before
            .pending_l1_messages
            .extend(recorded.iter().take(2).cloned());
        let first = produce(&mut before, &store).await;
        assert_eq!(first.body.transactions.len(), 2);

        let mut after = NativeBlockProducer::new(
            store.clone(),
            before.rollup_store.clone(),
            before.config.clone(),
            before.blockchain.clone(),
        );
        // `advance()` has settled no block.
        after
            .pending_l1_messages
            .extend(filter_unconsumed(recorded, 0));
        assert_eq!(pending_nonces(&after), [0, 1, 2, 3]);
        let second = produce(&mut after, &store).await;
        assert_eq!(second.body.transactions.len(), 2);
        assert!(pending_nonces(&after).is_empty());
        assert_eq!(next_l1_message(&store), 4);
        assert_eq!(l1_messages_count(&store, &second).await.unwrap(), 2);
        assert_valid(genesis, &[first, second]).await;
    }

    /// `advance()` takes off the queue the messages the L2 bridge processed, and not one for
    /// each tx of the relayer: its account can send others, here a transfer and a call that the
    /// bridge refuses. An event of another contract does not count either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_messages_the_bridge_processed_count_as_settled() {
        // PUSH32 topic PUSH0 PUSH0 LOG1
        let imitator = Address::repeat_byte(0xe3);
        let mut code = vec![0x7f];
        code.extend(L1_MESSAGE_PROCESSED_TOPIC.as_bytes());
        code.extend([0x5f, 0x5f, 0xa1]);
        let genesis = native_genesis(vec![(imitator, account(code, BTreeMap::new()))]);
        let messages = [
            message(0, 1_000, Bytes::new()),
            message(1, 1_000, Bytes::new()),
        ];
        let refused = super::relayer_tx_calldata(&messages[0], true, &[]).unwrap();
        let mut txs = Vec::new();
        for (nonce, to, data) in [
            (2, RECIPIENT, Bytes::new()),
            (3, NATIVE_ROLLUP_L2_BRIDGE, refused),
            (4, imitator, Bytes::new()),
        ] {
            let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: genesis.config.chain_id,
                nonce,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(1_000_000_000_001u64),
                gas_limit: 200_000,
                to: TxKind::Call(to),
                data,
                ..Default::default()
            });
            tx.sign_inplace(&relayer()).await.unwrap();
            txs.push(tx);
        }
        let (mut producer, store) = producer(&genesis, &txs).await;
        producer.pending_l1_messages.extend(messages);

        let block = produce(&mut producer, &store).await;
        assert_eq!(block.body.transactions.len(), 5);
        assert!(
            block
                .body
                .transactions
                .iter()
                .all(|tx| tx.sender(&NativeCrypto).unwrap() == relayer().address())
        );
        let receipts = store.get_receipts_for_block(&block.hash()).await.unwrap();
        let succeeded: Vec<_> = receipts.iter().map(|receipt| receipt.succeeded).collect();
        assert_eq!(succeeded, [true, true, true, false, true]);
        assert_eq!(next_l1_message(&store), 2);
        assert_eq!(l1_messages_count(&store, &block).await.unwrap(), 2);
        assert_valid(genesis, &[block]).await;
    }

    /// A block does not go on if the L2 processed another message with the nonce of a queued one,
    /// as when the L1 replaced it: `advance()` cannot settle the block that processed it. The
    /// queued message is not dropped as if it were the processed one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_message_other_than_the_processed_one_stops_the_chain() {
        let genesis = native_genesis(vec![]);
        let (mut before, store) = producer(&genesis, &[]).await;
        let processed: Vec<_> = (0..3)
            .map(|nonce| message(nonce, 1_000, Bytes::new()))
            .collect();
        for message in &processed {
            before.pending_l1_messages.push_back(message.clone());
            produce(&mut before, &store).await;
            // A block without messages between those that have them.
            produce(&mut before, &store).await;
        }
        let last = head(&store).await;

        for replaced in 0..3 {
            let mut recorded = processed.clone();
            recorded[replaced].refund_to = Address::repeat_byte(0x0b);
            recorded.push(message(3, 1_000, Bytes::new()));
            let mut after = NativeBlockProducer::new(
                store.clone(),
                before.rollup_store.clone(),
                before.config.clone(),
                before.blockchain.clone(),
            );
            after.pending_l1_messages.extend(recorded.clone());
            for _ in 0..2 {
                let result = after.produce_block_at(last.header.timestamp + 1).await;
                let Err(NativeBlockProducerError::L1MessageMismatch {
                    nonce,
                    recorded: on_l1,
                    processed: on_l2,
                }) = result
                else {
                    panic!("{result:?}");
                };
                assert_eq!(nonce, U256::from(replaced));
                assert_eq!(on_l1, recorded[replaced].compute_hash());
                assert_eq!(on_l2, Some(processed[replaced].compute_hash()));
                assert_eq!(head(&store).await.hash(), last.hash());
                assert_eq!(pending_nonces(&after), [0, 1, 2, 3]);
            }
        }
    }

    /// No canonical block has a timestamp that is not past its parent's, which the EXECUTE
    /// precompile refuses. While the clock is not past the last block's, there is no block, and no
    /// two blocks of the same second.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_timestamp_is_past_the_one_of_its_parent() {
        let mut genesis = native_genesis(vec![]);
        genesis.timestamp = 1_000;
        let (mut producer, store) = producer(&genesis, &[]).await;
        let queued = message(0, 1_000, Bytes::new());
        producer.pending_l1_messages.push_back(queued);
        for timestamp in [0, 999, 1_000] {
            let result = producer.produce_block_at(timestamp).await;
            assert!(
                matches!(
                    result,
                    Err(NativeBlockProducerError::Chain(ChainError::InvalidBlock(
                        InvalidBlockError::InvalidHeader(
                            InvalidBlockHeaderError::TimestampNotGreaterThanParent
                        )
                    )))
                ),
                "{timestamp}: {result:?}"
            );
            assert_eq!(store.get_latest_block_number().unwrap(), 0);
            assert_eq!(pending_nonces(&producer), [0]);
        }

        let clock = set_clock(&mut producer);
        let mut blocks: Vec<Block> = Vec::new();
        // The clock at each tick, in milliseconds, and the timestamp of the block it makes.
        for (time, timestamp) in [
            // Behind the genesis, and in its second.
            (0, None),
            (999_999, None),
            (1_000_000, None),
            (1_000_999, None),
            (1_001_000, Some(1_001)),
            // Ticks closer than a second to each other.
            (1_001_050, None),
            (1_001_999, None),
            (1_002_000, Some(1_002)),
            (1_002_001, None),
            // Set back, and past the last block again some seconds later.
            (1_001_500, None),
            (1_002_999, None),
            (1_007_300, Some(1_007)),
            (1_008_299, Some(1_008)),
        ] {
            clock.store(time, Ordering::SeqCst);
            producer.produce_block().await.expect("a block or none yet");
            if let Some(timestamp) = timestamp {
                let block = settleable_head(&producer, &store).await;
                assert_eq!(block.header.timestamp, timestamp);
                blocks.push(block);
                assert!(pending_nonces(&producer).is_empty());
            }
            let head = store.get_latest_block_number().unwrap();
            assert_eq!(head, u64::try_from(blocks.len()).unwrap(), "{time}");
        }
        assert_valid(genesis, &blocks).await;
    }

    /// The block that `producer` would make with `timestamp`, if none is on its way.
    async fn next_block(producer: &NativeBlockProducer, timestamp: u64) -> BuiltBlock {
        let draft = producer.draft_block(timestamp).unwrap();
        let messages = producer.select_l1_messages_for_block(&draft.header);
        let built = producer.build_settleable_block(draft, messages).await;
        built.expect("a block")
    }

    /// Whether the node has the block with `hash`, and whether it has its EXECUTE input.
    async fn is_stored(producer: &NativeBlockProducer, hash: H256) -> (bool, bool) {
        let header = producer.store.get_block_header_by_hash(hash).unwrap();
        let input = producer.rollup_store.get_execute_input(hash).await.unwrap();
        (header.is_some(), input.is_some())
    }

    /// While fork choice fails, every tick tries again with the same block. A block for each of them
    /// would leave as many blocks and EXECUTE inputs at the same height. What comes in the meantime
    /// is for the block after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_that_fork_choice_refuses_is_the_only_one_at_its_height() {
        let chain_id = native_genesis(vec![]).config.chain_id;
        let [first, second] = [1, 2].map(|tip| user_tx(chain_id, RECIPIENT, 21_000, tip));
        let txs = [first.clone(), second.clone()];
        let genesis = native_genesis(senders(&txs).collect());
        let (mut producer, store) = producer(&genesis, &[]).await;
        add_to_pool(&producer.blockchain, &first);
        let message = |nonce| message(nonce, 1_000, Bytes::new());
        producer.pending_l1_messages.push_back(message(0));
        // Fork choice takes no block while the node gets its state from other nodes.
        store.set_snap_sync_active(true);
        let mut attempts = Vec::new();
        for timestamp in 1..=10 {
            // Another block than those of the ticks before.
            let hash = next_block(&producer, timestamp)
                .await
                .context
                .payload
                .hash();
            assert!(!attempts.contains(&hash));
            attempts.push(hash);
            let result = producer.produce_block_at(timestamp).await;
            assert!(
                matches!(
                    result,
                    Err(NativeBlockProducerError::ForkChoice(
                        InvalidForkChoice::Syncing
                    ))
                ),
                "{result:?}"
            );
            assert_eq!(store.get_latest_block_number().unwrap(), 0);
            if timestamp == 5 {
                add_to_pool(&producer.blockchain, &second);
                producer.pending_l1_messages.push_back(message(1));
            }
        }
        assert_eq!(is_stored(&producer, attempts[0]).await, (true, true));
        for hash in &attempts[1..] {
            assert_eq!(is_stored(&producer, *hash).await, (false, false));
        }
        assert_eq!(pending_nonces(&producer), [0, 1]);
        assert!(in_pool(&producer, &first));

        store.set_snap_sync_active(false);
        producer.produce_block_at(11).await.expect("the same block");
        let block = settleable_head(&producer, &store).await;
        assert_eq!((block.hash(), block.header.number), (attempts[0], 1));
        assert_eq!(pending_nonces(&producer), [1]);
        assert!(!in_pool(&producer, &first));
        assert!(in_pool(&producer, &second));
        let next = produce(&mut producer, &store).await;
        assert_eq!(next.header.number, 2);
        assert!(next.body.transactions.contains(&second));
        assert!(pending_nonces(&producer).is_empty());
        assert_valid(genesis, &[block, next]).await;
    }

    /// The EXECUTE input of a block that could not be stored is removed before there is another
    /// block, and there is none for as long as it cannot be removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_waits_for_the_input_of_a_failed_one_to_be_removed() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollup");
        producer.rollup_store = StoreRollup::new(&path, EngineTypeRollup::SQL).unwrap();
        let sql = SQLStore::new(&path).unwrap();
        let run = async |statement| {
            let mut rows = sql.query(statement, ()).await.unwrap();
            while rows.next().await.unwrap().is_some() {}
        };
        run("CREATE TRIGGER keep BEFORE DELETE ON execute_inputs BEGIN SELECT RAISE(ABORT, 'kept'); END")
            .await;

        // The node does not store a block with another state root than the one it computes.
        let mut wrong = next_block(&producer, 1).await;
        let header = &mut wrong.context.payload.header;
        header.state_root = H256::repeat_byte(0xee);
        header.hash = Default::default();
        let failed = wrong.context.payload.hash();
        let result = producer.publish_block(wrong).await;
        assert!(
            matches!(
                result,
                Err(NativeBlockProducerError::Chain(ChainError::InvalidBlock(
                    InvalidBlockError::StateRootMismatch
                )))
            ),
            "{result:?}"
        );
        assert_eq!(is_stored(&producer, failed).await, (false, true));
        for timestamp in 1..=3 {
            let hash = next_block(&producer, timestamp)
                .await
                .context
                .payload
                .hash();
            let result = producer.produce_block_at(timestamp).await;
            assert!(
                matches!(result, Err(NativeBlockProducerError::RollupStore(_))),
                "{result:?}"
            );
            assert_eq!(is_stored(&producer, hash).await, (false, false));
            assert_eq!(is_stored(&producer, failed).await, (false, true));
        }

        run("DROP TRIGGER keep").await;
        let block = produce(&mut producer, &store).await;
        assert_eq!(block.header.number, 1);
        assert_eq!(is_stored(&producer, failed).await, (false, false));
        assert_valid(genesis, &[block]).await;
    }

    /// The node can have a block without its EXECUTE input: when a block is given up, its input is
    /// removed and the block stays. If the same block is made again and its input cannot be stored,
    /// no later tick makes the block canonical. It could not be settled once the node no longer has
    /// the state of its parent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_block_is_not_canonical_until_its_input_is_stored() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollup");
        producer.rollup_store = StoreRollup::new(&path, EngineTypeRollup::SQL).unwrap();
        let sql = SQLStore::new(&path).unwrap();
        let run = async |statement| {
            let mut rows = sql.query(statement, ()).await.unwrap();
            while rows.next().await.unwrap().is_some() {}
        };
        producer
            .pending_l1_messages
            .push_back(message(0, 1_000, Bytes::new()));
        store.set_snap_sync_active(true);
        let hash = next_block(&producer, 1).await.context.payload.hash();
        producer.produce_block_at(1).await.unwrap_err();
        store.set_snap_sync_active(false);
        producer.unpublished = None;
        let removed = producer.rollup_store.remove_execute_input(hash).await;
        removed.unwrap();
        assert_eq!(is_stored(&producer, hash).await, (true, false));

        run("CREATE TRIGGER refuse BEFORE INSERT ON execute_inputs BEGIN SELECT RAISE(ABORT, 'refused'); END")
            .await;
        // The same block, by its timestamp, and then others.
        for timestamp in [1, 1, 1, 2, 3] {
            let result = producer.produce_block_at(timestamp).await;
            assert!(
                matches!(result, Err(NativeBlockProducerError::RollupStore(_))),
                "{timestamp}: {result:?}"
            );
            assert_eq!(store.get_latest_block_number().unwrap(), 0);
            assert_eq!(pending_nonces(&producer), [0]);
            assert_eq!(is_stored(&producer, hash).await, (true, false));
        }

        run("DROP TRIGGER refuse").await;
        producer.produce_block_at(1).await.expect("the same block");
        let block = settleable_head(&producer, &store).await;
        assert_eq!((block.hash(), block.header.number), (hash, 1));
        assert!(pending_nonces(&producer).is_empty());
        let next = produce(&mut producer, &store).await;
        assert_valid(genesis, &[block, next]).await;
    }

    /// A stored block whose parent is no longer the head is given up, with its EXECUTE input. The
    /// next one is on the head.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpublished_block_is_given_up_once_the_head_is_another() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let mut other = NativeBlockProducer::new(
            store.clone(),
            producer.rollup_store.clone(),
            config(&genesis),
            producer.blockchain.clone(),
        );
        store.set_snap_sync_active(true);
        let given_up = next_block(&producer, 1).await.context.payload.hash();
        producer.produce_block_at(1).await.unwrap_err();
        assert_eq!(is_stored(&producer, given_up).await, (true, true));
        store.set_snap_sync_active(false);
        other.produce_block_at(2).await.unwrap();
        let first = settleable_head(&other, &store).await;
        assert_ne!(first.hash(), given_up);

        let second = produce(&mut producer, &store).await;
        assert_eq!(second.header.parent_hash, first.hash());
        assert_eq!(is_stored(&producer, given_up).await, (true, false));
        assert_eq!(is_stored(&producer, first.hash()).await, (true, true));
        assert_valid(genesis, &[first, second]).await;
    }

    /// If the publication of a block fails with the block canonical, here from before, the next tick
    /// only takes what the block has off the queues. Its EXECUTE input stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_block_keeps_its_input_if_publishing_it_fails() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        producer
            .pending_l1_messages
            .push_back(message(0, 1_000, Bytes::new()));
        let built = next_block(&producer, 1).await;
        let again = next_block(&producer, 1).await;
        let hash = built.context.payload.hash();
        assert_eq!(again.context.payload.hash(), hash);
        producer.publish_block(built).await.unwrap();
        assert!(pending_nonces(&producer).is_empty());
        produce(&mut producer, &store).await;

        producer
            .pending_l1_messages
            .push_back(message(0, 1_000, Bytes::new()));
        let result = producer.publish_block(again).await;
        assert!(
            matches!(
                result,
                Err(NativeBlockProducerError::ForkChoice(
                    InvalidForkChoice::NewHeadAlreadyCanonical
                ))
            ),
            "{result:?}"
        );
        assert_eq!(pending_nonces(&producer), [0]);
        producer.produce_block_at(3).await.unwrap();
        assert_eq!(store.get_latest_block_number().unwrap(), 2);
        assert!(pending_nonces(&producer).is_empty());
        assert_eq!(is_stored(&producer, hash).await, (true, true));
        assert_eq!(produce(&mut producer, &store).await.header.number, 3);
        assert_eq!(is_stored(&producer, hash).await, (true, true));
    }

    /// The EXECUTE precompile takes London as active from the genesis on. A block that is valid
    /// only by the L2's own chain config, here because it activates London and so can have twice
    /// the gas limit of its parent, could not be settled, and is not canonical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_that_only_the_config_of_the_l2_allows_is_never_canonical() {
        let mut genesis = native_genesis(vec![]);
        genesis.config.london_block = Some(1);
        genesis.gas_limit = 7_500_000;
        let (mut producer, store) = producer(&genesis, &[]).await;
        producer.config.block_gas_limit = 15_000_000;
        assert_eq!(draft(&producer).header.gas_limit, 15_000_000);
        let result = producer.produce_block_at(1).await;
        assert!(
            matches!(
                result,
                Err(NativeBlockProducerError::Chain(ChainError::InvalidBlock(
                    InvalidBlockError::InvalidHeader(
                        InvalidBlockHeaderError::GasLimitTooFarFromParent
                    )
                )))
            ),
            "{result:?}"
        );
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
    }

    /// An advancer for the blocks of `producer`, whose transactions go to `l1`.
    fn advancer(producer: &NativeBlockProducer, l1: &MockL1) -> NativeL1Advancer {
        NativeL1Advancer::new(
            l1.client.clone(),
            CONTRACT,
            relayer(),
            producer.store.clone(),
            producer.rollup_store.clone(),
            producer.blockchain.clone(),
            1_000,
        )
    }

    /// An L1 node that has no block yet, where the advancer has funds.
    async fn l1_blockchain() -> Blockchain {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/l1_native.json"
        );
        let mut genesis = Genesis::try_from(Path::new(path)).unwrap();
        assert_eq!(genesis.config.chain_id, L1_CHAIN_ID);
        genesis
            .alloc
            .insert(relayer().address(), account(Vec::new(), BTreeMap::new()));
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        Blockchain::default_with_store(store)
    }

    /// L1 nodes take no transaction over 128 KiB in their mempools. With a gas limit of
    /// 12_000_000, that is what bounds the EXECUTE input of a block, and not the L1 gas. The
    /// transaction of the advancer for the largest block goes into the mempool of an L1 node. A
    /// block whose transaction would not is never canonical, and the tx that makes it so large
    /// leaves the pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_node_takes_the_transaction_that_settles_the_largest_block() {
        // The largest EXECUTE input: with the 244 bytes of the rest of the transaction, padded to
        // 32 bytes, it has 131_060.
        const MOST_INPUT: usize = 130_816;
        let gas_limit = 12_000_000;
        let call = |data_len: usize| {
            let tx = user_tx(1, RECIPIENT, 9_000_000, 1);
            with_call(tx, 0, vec![0xff; data_len])
        };
        let genesis_for = |tx: &Transaction| {
            let mut genesis = native_genesis(senders(std::slice::from_ref(tx)).collect());
            genesis.gas_limit = gas_limit;
            genesis
        };
        // Each byte of the data of a tx is one more of the input.
        let probe = call(100_000);
        let (mut probed, store) =
            producer(&genesis_for(&probe), std::slice::from_ref(&probe)).await;
        let block = produce(&mut probed, &store).await;
        assert_eq!(block.body.transactions, std::slice::from_ref(&probe));
        let input = probed.rollup_store.get_execute_input(block.hash()).await;
        let other_input = input.unwrap().unwrap().len() - 100_000;
        let l1_node = l1_blockchain().await;

        let largest = call(MOST_INPUT - other_input);
        let genesis = genesis_for(&largest);
        let (mut producer_of_largest, store) =
            producer(&genesis, std::slice::from_ref(&largest)).await;
        let block = produce(&mut producer_of_largest, &store).await;
        assert_eq!(block.body.transactions, std::slice::from_ref(&largest));
        let l1 = MockL1::start(L1State::default()).await;
        let mut advancer = advancer(&producer_of_largest, &l1);
        advancer.advance_next_block().await.unwrap();
        let sent = l1.state().transactions.first().cloned().unwrap();
        assert!(sent.encode_canonical_len() > MAX_TX_SIZE - 100);
        l1_node.add_transaction_to_pool(sent).await.unwrap();

        // Its gas would let it settle, and its transaction is too large.
        const OVER_INPUT: usize = MAX_TX_SIZE;
        let gas = advance_regular_gas(gas_limit, OVER_INPUT, 0);
        assert!(gas <= TX_MAX_GAS_LIMIT_AMSTERDAM);
        let over = call(OVER_INPUT - other_input);
        let genesis = genesis_for(&over);
        let (mut producer_of_over, store) = producer(&genesis, std::slice::from_ref(&over)).await;
        let plan = BlockPlan::new(vec![]);
        let refused = producer_of_over
            .build_block(draft(&producer_of_over), &plan)
            .await;
        assert!(matches!(
            refused,
            Err(NativeBlockProducerError::NotSettleable { .. })
        ));
        let block = produce(&mut producer_of_over, &store).await;
        assert!(block.body.transactions.is_empty());
        assert!(!in_pool(&producer_of_over, &over));
        let mut too_large = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: L1_CHAIN_ID,
            nonce: 1,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(1_000_000_000u64),
            gas_limit: gas,
            to: TxKind::Call(CONTRACT),
            data: advance_calldata(Bytes::from(vec![0xff; OVER_INPUT]), 0).unwrap(),
            ..Default::default()
        });
        too_large.sign_inplace(&relayer()).await.unwrap();
        let result = l1_node.add_transaction_to_pool(too_large).await;
        assert!(
            matches!(result, Err(MempoolError::TxSizeExceeded { .. })),
            "{result:?}"
        );
    }

    /// The size that a block is checked by is that of the largest transaction that can settle it.
    #[tokio::test]
    async fn advance_transaction_is_not_over_the_size_it_is_checked_by() {
        for input_len in [0, 1, 31, 32, 33, 65_000, 65_536, 100_001, 130_816, 130_817] {
            let input = Bytes::from(vec![0xff; input_len]);
            let mut tx = EIP1559Transaction {
                chain_id: u64::MAX,
                nonce: u64::MAX,
                max_priority_fee_per_gas: U256::from(u64::MAX),
                max_fee_per_gas: U256::from(u64::MAX),
                gas_limit: u64::MAX,
                to: TxKind::Call(Address::repeat_byte(0xff)),
                data: advance_calldata(input, u16::MAX).unwrap(),
                ..Default::default()
            };
            tx.signature_r = U256::MAX;
            tx.signature_s = U256::MAX;
            tx.signature_y_parity = U256::one();
            let size = Transaction::EIP1559Transaction(tx).encode_canonical_len();
            assert!(size <= advance_tx_size(input_len), "{input_len}: {size}");
            if input_len >= 65_536 {
                assert_eq!(size, advance_tx_size(input_len), "{input_len}");
            }
        }
    }

    /// The advancer settles a block however far the L2 is ahead of the L1, also after a restart:
    /// it has the EXECUTE input that the producer made. The node has the state of the last
    /// [`DB_COMMIT_THRESHOLD`] blocks or so, without which the input cannot be made again. An
    /// input stays until its block is settled in a finalized L1 block.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocks_settle_after_the_state_of_their_parents_is_gone() {
        let genesis = native_genesis(vec![]);
        let dir = tempfile::tempdir().unwrap();
        let start = async || {
            let mut store = Store::new(dir.path().join("chain"), EngineType::RocksDB).unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            let rollup_store =
                StoreRollup::new(&dir.path().join("rollup"), EngineTypeRollup::SQL).unwrap();
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            NativeBlockProducer::new(store, rollup_store, config(&genesis), blockchain)
        };
        let mut producer = start().await;
        let store = producer.store.clone();
        let deposit = message(0, 1_000, Bytes::from_static(b"data"));
        producer.pending_l1_messages.push_back(deposit);
        let mut blocks = Vec::new();
        for _ in 0..DB_COMMIT_THRESHOLD + 8 {
            blocks.push(produce(&mut producer, &store).await);
        }
        let mut inputs = Vec::new();
        for block in &blocks {
            let input = producer.rollup_store.get_execute_input(block.hash()).await;
            inputs.push(input.unwrap().unwrap());
        }
        let has_input = async |producer: &NativeBlockProducer, block: &Block| {
            let input = producer.rollup_store.get_execute_input(block.hash()).await;
            input.unwrap().is_some()
        };
        let calldata = |index: usize, l1_messages| {
            advance_calldata(Bytes::from(inputs[index].clone()), l1_messages).unwrap()
        };

        let l1 = MockL1::start(L1State::default()).await;
        execute_input(&producer.blockchain, &blocks[0])
            .await
            .expect_err("the state of the genesis is gone");
        advancer(&producer, &l1).advance_next_block().await.unwrap();
        assert_eq!(*l1.state().transactions[0].data(), calldata(0, 1));

        store.shutdown().await.unwrap();
        drop((producer, store));
        let producer = start().await;
        let head = producer.store.get_latest_block_number().unwrap();
        assert!(head >= 2);
        execute_input(&producer.blockchain, &blocks[1])
            .await
            .expect_err("the state of block 1 is gone");
        let mut advancer = advancer(&producer, &l1);
        advancer.advance_next_block().await.unwrap();
        assert_eq!(*l1.state().transactions[1].data(), calldata(1, 0));

        // The L1 has two blocks settled, and a reorg can undo both.
        assert!(has_input(&producer, &blocks[0]).await);
        l1.state().settled_block = 0;
        advancer.advance_next_block().await.unwrap();
        assert_eq!(*l1.state().transactions[2].data(), calldata(0, 1));
        // Once the first is final, only its input is gone.
        l1.state().finalized_settled_block = 1;
        advancer.advance_next_block().await.unwrap();
        assert!(!has_input(&producer, &blocks[0]).await);
        assert!(has_input(&producer, &blocks[1]).await);
        assert!(has_input(&producer, &blocks[2]).await);
    }

    /// A block from before the producer stored the inputs settles with the one made again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_without_a_stored_input_settles() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let block = produce(&mut producer, &store).await;
        let rollup_store = producer.rollup_store.clone();
        let input = rollup_store.get_execute_input(block.hash()).await;
        rollup_store.prune_execute_inputs(1).await.unwrap();
        let l1 = MockL1::start(L1State::default()).await;
        advancer(&producer, &l1).advance_next_block().await.unwrap();
        let expected = advance_calldata(Bytes::from(input.unwrap().unwrap()), 0).unwrap();
        assert_eq!(*l1.state().transactions[0].data(), expected);
    }

    /// A number of settled blocks that no contract can have stops the settlement with an error, and
    /// removes no input: the largest number, which no block comes after, and one of the finalized
    /// L1 chain that is past the one of the latest block.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impossible_number_of_settled_blocks_settles_and_removes_nothing() {
        let genesis = native_genesis(vec![]);
        let (mut producer, store) = producer(&genesis, &[]).await;
        let mut blocks = Vec::new();
        for _ in 0..2 {
            blocks.push(produce(&mut producer, &store).await.hash());
        }
        let inputs = async || {
            let mut stored = Vec::new();
            for hash in &blocks {
                let input = producer.rollup_store.get_execute_input(*hash).await;
                stored.push(input.unwrap().is_some());
            }
            stored
        };
        let l1 = MockL1::start(L1State {
            settled_block: u64::MAX,
            finalized_settled_block: u64::MAX,
            ..Default::default()
        })
        .await;
        let mut advancer = advancer(&producer, &l1);
        let error = advancer.advance_next_block().await.unwrap_err();
        assert!(
            matches!(
                error,
                NativeL1AdvancerError::InvalidSettledBlock {
                    number: u64::MAX,
                    ..
                }
            ),
            "{error}"
        );
        assert!(l1.state().transactions.is_empty());
        assert_eq!(inputs().await, [true, true]);

        // With the latest number right, the next block settles, and the inputs stay until the
        // finalized one is right too.
        l1.state().settled_block = 1;
        advancer.advance_next_block().await.unwrap();
        assert_eq!(l1.state().transactions.len(), 1);
        assert_eq!(inputs().await, [true, true]);
        l1.state().finalized_settled_block = 1;
        advancer.advance_next_block().await.unwrap();
        assert_eq!(inputs().await, [false, true]);
        l1.state().finalized_settled_block = 2;
        advancer.advance_next_block().await.unwrap();
        assert_eq!(inputs().await, [false, false]);
    }

    /// Waits until the L2 bridge has processed `count` messages.
    async fn wait_for_l1_messages(store: &Store, count: u64) {
        for _ in 0..200 {
            if next_l1_message(store) >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(next_l1_message(store), count);
    }

    /// The L2 processes the messages of the L1 blocks from the one that has the contract, included,
    /// to the last finalized one. A message of a later block can still be replaced by a reorg:
    /// the L2 processes the one that the finalized block has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l2_processes_the_messages_of_the_finalized_l1_blocks() {
        let genesis = native_genesis(vec![]);
        let to = |nonce, to| {
            let mut message = message(nonce, 100_000, Bytes::new());
            message.to = to;
            message.value = U256::from(7);
            message
        };
        let [first, orphaned, replacement] = [0xa1, 0xa2, 0xa3].map(Address::repeat_byte);
        for max_block_step in [1, 1_000] {
            let l1 = MockL1::start(L1State {
                deploy_block: 10,
                latest_block: 11,
                messages: vec![(10, to(0, first)), (11, to(1, orphaned))],
                ..Default::default()
            })
            .await;
            let (producer, store) = producer(&genesis, &[]).await;
            let producer = NativeBlockProducer::spawn(
                store.clone(),
                producer.rollup_store.clone(),
                NativeBlockProducerConfig {
                    block_time_ms: 50,
                    ..config(&genesis)
                },
                producer.blockchain.clone(),
            );
            let _watcher =
                NativeL1Watcher::spawn(l1.client.clone(), CONTRACT, producer, 10, max_block_step);

            // No finalized block yet, and then one before the contract's.
            for finalized_block in [None, Some(9)] {
                l1.state().finalized_block = finalized_block;
                tokio::time::sleep(Duration::from_millis(1_200)).await;
                assert_eq!(next_l1_message(&store), 0);
            }
            {
                let mut l1 = l1.state();
                l1.finalized_block = Some(10);
                l1.finalized_deploy_block = Some(10);
            }
            wait_for_l1_messages(&store, 1).await;
            assert_eq!(balance(&store, first).await, U256::from(7));
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            assert_eq!(next_l1_message(&store), 1);

            {
                let mut l1 = l1.state();
                l1.messages[1] = (12, to(1, replacement));
                l1.latest_block = 13;
                l1.finalized_block = Some(12);
            }
            wait_for_l1_messages(&store, 2).await;
            assert_eq!(balance(&store, orphaned).await, U256::zero());
            assert_eq!(balance(&store, replacement).await, U256::from(7));
        }
    }

    /// The watcher starts at the block that has the contract in the finalized L1 chain, and not in
    /// the latest one: a reorg can move the deployment to an earlier block. The L2 processes the
    /// messages from that block on, included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn l1_reorg_of_the_deployment_does_not_skip_messages() {
        let genesis = native_genesis(vec![]);
        let l1 = MockL1::start(L1State {
            deploy_block: 20,
            latest_block: 21,
            finalized_block: Some(15),
            messages: vec![(20, message(0, 1_000, Bytes::new()))],
            ..Default::default()
        })
        .await;
        let (mut producer, store) = producer(&genesis, &[]).await;
        // Every tick of the producer is a second after the one before.
        let ticks = AtomicU64::new(1);
        producer.config.block_time_ms = 10;
        producer.clock =
            Arc::new(move || Ok(Duration::from_secs(ticks.fetch_add(1, Ordering::SeqCst))));
        let mut watcher =
            NativeL1Watcher::new(l1.client.clone(), CONTRACT, producer.start(), 10, 1_000);

        // The contract is only in blocks that a reorg can replace.
        watcher.poll_l1_messages().await;
        assert_eq!(watcher.next_block, None);

        {
            let mut l1 = l1.state();
            l1.deploy_block = 17;
            l1.finalized_deploy_block = Some(17);
            l1.latest_block = 31;
            l1.finalized_block = Some(30);
            l1.messages = [17, 18, 20, 30]
                .into_iter()
                .zip(0..)
                .map(|(block, nonce)| (block, message(nonce, 1_000, Bytes::new())))
                .collect();
        }
        watcher.poll_l1_messages().await;
        assert_eq!(watcher.next_block, Some(U256::from(31)));
        wait_for_l1_messages(&store, 4).await;
    }

    /// A block past the last finalized one cannot be the one that has the contract in the finalized L1
    /// chain. The watcher does not keep it, or it would skip the messages up to it once it is
    /// finalized. It asks again instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deployment_block_that_is_not_finalized_does_not_start_the_watcher() {
        let genesis = native_genesis(vec![]);
        let messages = [17, 30, 39, 40, 45].into_iter().zip(0..);
        let l1 = MockL1::start(L1State {
            deploy_block: 17,
            finalized_deploy_block: Some(17),
            latest_block: 50,
            finalized_block: Some(30),
            messages: messages
                .map(|(block, nonce)| (block, message(nonce, 1_000, Bytes::new())))
                .collect(),
            ..Default::default()
        })
        .await;
        let (mut producer, store) = producer(&genesis, &[]).await;
        // Every tick of the producer is a second after the one before.
        let ticks = AtomicU64::new(1);
        producer.config.block_time_ms = 10;
        producer.clock =
            Arc::new(move || Ok(Duration::from_secs(ticks.fetch_add(1, Ordering::SeqCst))));
        let mut watcher =
            NativeL1Watcher::new(l1.client.clone(), CONTRACT, producer.start(), 10, 1_000);

        for wrong in [40, 31] {
            let returned = format!("{wrong:#066x}");
            l1.state().returned.insert("lastFetchedL1Block()", returned);
            watcher.poll_l1_messages().await;
            assert_eq!(watcher.next_block, None, "{wrong}");
        }
        {
            let mut l1 = l1.state();
            l1.returned.clear();
            l1.finalized_block = Some(45);
        }
        watcher.poll_l1_messages().await;
        assert_eq!(watcher.next_block, Some(U256::from(46)));
        wait_for_l1_messages(&store, 5).await;
    }

    /// The watcher starts only at a block that the contract returned: 32 bytes. With part of them it
    /// would skip the messages up to another block, or read from one long before. It asks again
    /// instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_deployment_block_does_not_start_the_watcher() {
        let genesis = native_genesis(vec![]);
        let l1 = MockL1::start(L1State {
            deploy_block: 17,
            finalized_deploy_block: Some(17),
            latest_block: 31,
            finalized_block: Some(30),
            messages: vec![(17, message(0, 1_000, Bytes::new()))],
            ..Default::default()
        })
        .await;
        let (producer, store) = producer(&genesis, &[]).await;
        let config = NativeBlockProducerConfig {
            block_time_ms: 10,
            ..config(&genesis)
        };
        let producer = NativeBlockProducer::spawn(
            store.clone(),
            producer.rollup_store.clone(),
            config,
            producer.blockchain.clone(),
        );
        let mut watcher = NativeL1Watcher::new(l1.client.clone(), CONTRACT, producer, 10, 1_000);

        let word = format!("{:064x}", 17);
        for returned in [
            "0x01".to_string(),
            "0x1234".to_string(),
            "0x123".to_string(),
            format!("0x{}", &word[2..]),
            format!("0x00{word}"),
            format!("0x{word}{word}"),
            format!("0x{:064x}", U256::from(u64::MAX) + 1),
        ] {
            let getter = "lastFetchedL1Block()";
            l1.state().returned.insert(getter, returned.clone());
            watcher.poll_l1_messages().await;
            assert_eq!(watcher.next_block, None, "{returned}");
        }

        l1.state().returned.clear();
        watcher.poll_l1_messages().await;
        assert_eq!(watcher.next_block, Some(U256::from(31)));
        wait_for_l1_messages(&store, 1).await;
    }
}
