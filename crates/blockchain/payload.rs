use std::{
    cmp::{Ordering, max},
    collections::BTreeMap,
    ops::Div,
    sync::Arc,
    time::{Duration, Instant},
};

use ethrex_common::{
    Address, Bloom, Bytes, H256, U256,
    constants::{
        DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, GAS_PER_BLOB, MAX_RLP_BLOCK_SIZE,
        TX_MAX_GAS_LIMIT_AMSTERDAM,
    },
    types::{
        AccountUpdate, BlobsBundle, Block, BlockBody, BlockHash, BlockHeader, BlockNumber,
        ChainConfig, Fork, MempoolTransaction, Receipt, Transaction, TxType, Withdrawal,
        block_access_list::BlockAccessList,
        bloom_from_logs, calc_excess_blob_gas, calculate_base_fee_per_blob_gas,
        calculate_base_fee_per_gas, compute_receipts_root, compute_transactions_root,
        compute_transactions_root_and_encoded, compute_withdrawals_root,
        requests::{EncodedRequests, compute_requests_hash},
    },
};

use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_crypto::NativeCrypto;
use ethrex_crypto::keccak::Keccak256;
use ethrex_vm::{Evm, EvmError, check_2d_gas_allowance, compute_burned_fees};

use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, error::StoreError};

use ethrex_metrics::metrics;

#[cfg(feature = "metrics")]
use ethrex_metrics::blocks::METRICS_BLOCKS;
#[cfg(feature = "metrics")]
use ethrex_metrics::transactions::{METRICS_TX, MetricsTxType};
use tokio_util::sync::CancellationToken;

use crate::{
    Blockchain, BlockchainType, FcuPoolMaintenance, MAX_PAYLOADS,
    constants::{GAS_LIMIT_BOUND_DIVISOR, MIN_GAS_LIMIT, TX_GAS_COST},
    error::{ChainError, InvalidBlockError},
    mempool::PendingTxFilter,
    new_evm,
    vm::StoreVmDatabase,
};
use ethrex_vm::TX_BASE_COST_AMSTERDAM;

use thiserror::Error;
use tracing::{debug, warn};

pub struct PayloadBuildTask {
    task: Option<tokio::task::JoinHandle<Result<PayloadBuildResult, ChainError>>>,
    /// Signalled on both `finish()` (`get_payload` claims best-so-far) and `Drop` (eviction).
    cancel: CancellationToken,
    /// Signalled ONLY on `Drop` (eviction / shutdown) so an evicted build stops cooperatively
    /// inside `spawn_blocking` and releases its permit without aborting a first build claimed by
    /// `get_payload`.
    abort: CancellationToken,
    /// Used to wake a blocking builder immediately if it is parked on `commit_condvar` inside
    /// `remove_transaction_from_pool_for_parent_head` when evicted.
    fcu_maintenance: Arc<FcuPoolMaintenance>,
    /// Set to `true` once the background build task exits with an error or panic so a retried
    /// identical FCU replaces a failed unclaimed task with a fresh build instead of reusing it.
    failed: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for PayloadBuildTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PayloadBuildTask")
            .field("task", &self.task)
            .field("cancel", &self.cancel)
            .field("abort", &self.abort)
            .finish()
    }
}

static NEXT_FINISHING_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

type FinishingPayloadOutcome = Result<(Arc<PayloadBuildResult>, Option<Arc<[Bytes]>>), String>;

/// Cancels a `Finishing` payload build's cooperative `abort` token if the entry is evicted from
/// `Blockchain::payloads` (or dropped on shutdown) before completing, preventing detached
/// finishers from outliving eviction or accumulating beyond `MAX_PAYLOADS`.
pub struct FinishingEvictGuard(Option<(CancellationToken, Arc<FcuPoolMaintenance>)>);

impl std::fmt::Debug for FinishingEvictGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FinishingEvictGuard")
            .field(&self.0.as_ref().map(|(tok, _)| tok))
            .finish()
    }
}

impl FinishingEvictGuard {
    fn new(abort: CancellationToken, fcu_maintenance: Arc<FcuPoolMaintenance>) -> Self {
        Self(Some((abort, fcu_maintenance)))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for FinishingEvictGuard {
    fn drop(&mut self) {
        if let Some((abort, fcu_maintenance)) = self.0.take() {
            abort.cancel();
            fcu_maintenance.wake_commit_waiters();
        }
    }
}

#[derive(Debug)]
pub enum PayloadOrTask {
    Payload(Arc<PayloadBuildResult>),
    Task(PayloadBuildTask),
    /// Another `get_payload` caller is currently awaiting the build task's completion.
    /// Waiters clone this watch receiver and await it outside `Blockchain::payloads` lock.
    Finishing {
        token: u64,
        rx: tokio::sync::watch::Receiver<Option<FinishingPayloadOutcome>>,
        evict_abort: FinishingEvictGuard,
        failed: Arc<std::sync::atomic::AtomicBool>,
    },
}

impl PayloadBuildTask {
    /// Finishes the current payload build process and returns its result.
    ///
    /// Keeps `self.task` in place until `await` resolves so dropping a cancelled `finish()`
    /// future still runs `Drop`'s cooperative abort + task abort path instead of detaching an
    /// in-flight build holding a semaphore permit.
    pub async fn finish(mut self) -> Result<PayloadBuildResult, ChainError> {
        self.cancel.cancel();
        let task = self
            .task
            .as_mut()
            .ok_or_else(|| ChainError::Custom("Payload build task already consumed".to_string()))?;
        let res = task
            .await
            .map_err(|_| ChainError::Custom("Failed to join task".to_string()))?;
        self.task = None;
        res
    }
}

impl Drop for PayloadBuildTask {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            self.abort.cancel();
            self.fcu_maintenance.wake_commit_waiters();
            task.abort();
        }
    }
}

impl PayloadOrTask {
    /// Converts self into a `PayloadOrTask::Payload` by finishing the current build task
    /// If self is already a `PayloadOrTask::Payload` this is a NoOp
    pub async fn to_payload(self) -> Result<Self, ChainError> {
        Ok(match self {
            PayloadOrTask::Payload(_) => self,
            PayloadOrTask::Task(task) => {
                let mut finished = task.finish().await?;
                finished.encoded_transactions = None;
                PayloadOrTask::Payload(Arc::new(finished))
            }
            PayloadOrTask::Finishing {
                mut rx,
                mut evict_abort,
                ..
            } => {
                evict_abort.disarm();
                loop {
                    if let Some(res) = rx.borrow().clone() {
                        return res
                            .map(|(p, _)| PayloadOrTask::Payload(p))
                            .map_err(ChainError::Custom);
                    }
                    if rx.changed().await.is_err() {
                        return Err(ChainError::UnknownPayload);
                    }
                }
            }
        })
    }
}

/// Outcome of [`Blockchain::spawn_bounded_payload_build`], keeping blocking-task panics distinct
/// from normal `ChainError`s and eviction aborts so the rebuild loop can preserve an already-built
/// payload if a subsequent rebuild panics.
enum BoundedPayloadBuildOutcome {
    Built(Result<Box<PayloadBuildResult>, ChainError>),
    Panicked(tokio::task::JoinError),
    Aborted,
}

pub struct BuildPayloadArgs {
    pub parent: BlockHash,
    pub timestamp: u64,
    pub fee_recipient: Address,
    pub random: H256,
    pub withdrawals: Option<Vec<Withdrawal>>,
    pub beacon_root: Option<H256>,
    pub slot_number: Option<u64>,
    pub version: u8,
    pub elasticity_multiplier: u64,
    pub gas_ceil: u64,
}

#[derive(Debug, Error)]
pub enum BuildPayloadArgsError {
    #[error("Payload hashed has wrong size")]
    FailedToConvertPayload,
}

impl BuildPayloadArgs {
    /// Computes an 8-byte identifier by hashing the components of the payload arguments.
    pub fn id(&self) -> Result<u64, BuildPayloadArgsError> {
        let mut hasher = Keccak256::new();
        hasher.update(self.parent);
        hasher.update(self.timestamp.to_be_bytes());
        hasher.update(self.random);
        hasher.update(self.fee_recipient);
        if let Some(withdrawals) = &self.withdrawals {
            hasher.update(withdrawals.encode_to_vec());
        }
        if let Some(beacon_root) = self.beacon_root {
            hasher.update(beacon_root);
        }
        // execution-apis#796 / glamsterdam-devnet-4: hash slot_number and
        // gas_ceil so two FCUv4 calls that differ only in CL-supplied
        // targetGasLimit (or in slot_number) do not collide on payload_id.
        // Scoped to V4: for V1/V2/V3 gas_ceil is always the static
        // --builder.gas-limit (no collision to disambiguate), so hashing it
        // there would change those IDs without fixing anything.
        if self.version >= 4 {
            if let Some(slot_number) = self.slot_number {
                hasher.update(slot_number.to_be_bytes());
            }
            hasher.update(self.gas_ceil.to_be_bytes());
        }
        let res = &mut hasher.finalize()[..8];
        res[0] = self.version;
        Ok(u64::from_be_bytes(res.try_into().map_err(|_| {
            BuildPayloadArgsError::FailedToConvertPayload
        })?))
    }
}

/// Creates a new payload based on the payload arguments
// Basic payload block building, can and should be improved
pub fn create_payload(
    args: &BuildPayloadArgs,
    storage: &Store,
    extra_data: Bytes,
) -> Result<Block, ChainError> {
    let parent_block = storage
        .get_block_header_by_hash(args.parent)?
        .ok_or_else(|| ChainError::ParentNotFound)?;
    let chain_config = storage.get_chain_config();
    let fork = chain_config.fork(args.timestamp);
    let gas_limit = calc_gas_limit(parent_block.gas_limit, args.gas_ceil);
    let excess_blob_gas = chain_config
        .get_fork_blob_schedule(args.timestamp)
        .map(|schedule| calc_excess_blob_gas(&parent_block, schedule, fork));

    let header = BlockHeader {
        parent_hash: args.parent,
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: args.fee_recipient,
        state_root: parent_block.state_root,
        transactions_root: compute_transactions_root(&[], &NativeCrypto),
        receipts_root: compute_receipts_root(&[], &NativeCrypto),
        logs_bloom: Bloom::default(),
        difficulty: U256::zero(),
        number: parent_block.number.saturating_add(1),
        gas_limit,
        gas_used: 0,
        timestamp: args.timestamp,
        extra_data,
        prev_randao: args.random,
        nonce: 0,
        base_fee_per_gas: calculate_base_fee_per_gas(
            gas_limit,
            parent_block.gas_limit,
            parent_block.gas_used,
            parent_block.base_fee_per_gas.unwrap_or_default(),
            args.elasticity_multiplier,
        ),
        withdrawals_root: chain_config
            .is_shanghai_activated(args.timestamp)
            .then_some(compute_withdrawals_root(
                args.withdrawals.as_ref().unwrap_or(&Vec::new()),
                &NativeCrypto,
            )),
        blob_gas_used: chain_config
            .is_cancun_activated(args.timestamp)
            .then_some(0),
        excess_blob_gas,
        parent_beacon_block_root: args.beacon_root,
        requests_hash: chain_config
            .is_prague_activated(args.timestamp)
            .then_some(*DEFAULT_REQUESTS_HASH),
        slot_number: args.slot_number,
        ..Default::default()
    };

    let body = BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        // Post-Shanghai the withdrawals field is part of the body schema: emit
        // an explicit (possibly empty) list, matching the header's
        // withdrawals_root above, instead of omitting the field. Omitting it
        // produces blocks that fail `validate_block_body` — the L2 block
        // producer passes `withdrawals: None`, which previously leaked through
        // as a body without the field under an empty-root header.
        withdrawals: chain_config
            .is_shanghai_activated(args.timestamp)
            .then(|| args.withdrawals.clone().unwrap_or_default()),
    };

    // Delay applying withdrawals until the payload is requested and built
    Ok(Block::new(header, body))
}

pub fn calc_gas_limit(parent_gas_limit: u64, builder_gas_ceil: u64) -> u64 {
    let delta = parent_gas_limit / GAS_LIMIT_BOUND_DIVISOR - 1;
    let mut limit = parent_gas_limit;
    let desired_limit = max(builder_gas_ceil, MIN_GAS_LIMIT);
    if limit < desired_limit {
        limit = parent_gas_limit + delta;
        if limit > desired_limit {
            limit = desired_limit
        }
        return limit;
    }
    if limit > desired_limit {
        limit = parent_gas_limit - delta;
        if limit < desired_limit {
            limit = desired_limit
        }
    }
    limit
}

#[derive(Clone)]
pub struct PayloadBuildContext {
    pub payload: Block,
    pub remaining_gas: u64,
    /// Cumulative gas spent (post-refund) for receipt tracking.
    /// Per EIP-7778 this differs from `remaining_gas` which tracks pre-refund gas.
    pub cumulative_gas_spent: u64,
    /// EIP-8037 (Amsterdam+): cumulative regular (non-state) gas used.
    pub block_regular_gas_used: u64,
    /// EIP-8037 (Amsterdam+): cumulative state gas used.
    pub block_state_gas_used: u64,
    /// Whether Amsterdam fork is active for this block.
    pub is_amsterdam: bool,
    pub receipts: Vec<Receipt>,
    pub requests: Option<Vec<EncodedRequests>>,
    pub block_value: U256,
    base_fee_per_blob_gas: U256,
    pub blobs_bundle: BlobsBundle,
    pub store: Store,
    pub vm: Evm,
    pub account_updates: Vec<AccountUpdate>,
    pub payload_size: u64,
    /// Block Access List for EIP-7928
    pub block_access_list: Option<BlockAccessList>,
    /// Verified canonical transaction encodings produced during `finalize_payload` alongside
    /// `transactions_root` so `engine_getPayload*` avoids re-encoding block transactions.
    encoded_transactions: Option<Arc<[Bytes]>>,
    /// Cooperative abort token signalled only when an unclaimed or superseded payload build is
    /// evicted/discarded so blocking workers stop immediately without finishing an unused block.
    abort_token: Option<CancellationToken>,
    /// Set when building from an explicit transaction list (`testing_buildBlockV1`),
    /// which carries no blob sidecars. Lets the blob path derive blob gas from the
    /// tx's versioned hashes instead of a mempool bundle.
    pub explicit_build: bool,
}

impl PayloadBuildContext {
    pub fn new(
        payload: Block,
        storage: &Store,
        blockchain_type: &BlockchainType,
    ) -> Result<Self, EvmError> {
        Self::new_with_block_hash_cache(payload, storage, blockchain_type, BTreeMap::new())
    }

    /// Same as `new`, but pre-seeds the vm database's BLOCKHASH cache.
    /// Used by the t8n tool, where ancestor hashes come from the test's
    /// environment rather than from stored canonical headers.
    pub fn new_with_block_hash_cache(
        payload: Block,
        storage: &Store,
        blockchain_type: &BlockchainType,
        block_hash_cache: BTreeMap<BlockNumber, BlockHash>,
    ) -> Result<Self, EvmError> {
        let config = storage.get_chain_config();
        let base_fee_per_blob_gas = calculate_base_fee_per_blob_gas(
            payload.header.excess_blob_gas.unwrap_or_default(),
            config
                .get_fork_blob_schedule(payload.header.timestamp)
                .map(|schedule| schedule.base_fee_update_fraction)
                .unwrap_or_default(),
        );

        let parent_header = storage
            .get_block_header_by_hash(payload.header.parent_hash)
            .map_err(|e| EvmError::DB(e.to_string()))?
            .ok_or_else(|| EvmError::DB("parent header not found".to_string()))?;
        let vm_db = StoreVmDatabase::new_with_block_hash_cache(
            storage.clone(),
            parent_header,
            block_hash_cache,
        )?;
        let mut vm = new_evm(blockchain_type, vm_db)?;

        // Enable BAL recording for Amsterdam and later forks (EIP-7928)
        if config.is_amsterdam_activated(payload.header.timestamp) {
            vm.enable_bal_recording();
            // Set index 0 for pre-execution phase (system contracts)
            vm.set_bal_index(0);
        }

        let is_amsterdam = config.is_amsterdam_activated(payload.header.timestamp);
        let blobs_bundle_version = if config.is_osaka_activated(payload.header.timestamp) {
            1
        } else {
            0
        };
        let payload_size = payload.length() as u64;
        Ok(PayloadBuildContext {
            remaining_gas: payload.header.gas_limit,
            cumulative_gas_spent: 0,
            block_regular_gas_used: 0,
            block_state_gas_used: 0,
            is_amsterdam,
            receipts: vec![],
            requests: config
                .is_prague_activated(payload.header.timestamp)
                .then_some(Vec::new()),
            block_value: U256::zero(),
            base_fee_per_blob_gas,
            payload,
            blobs_bundle: BlobsBundle {
                version: blobs_bundle_version,
                ..BlobsBundle::default()
            },
            store: storage.clone(),
            vm,
            account_updates: Vec::new(),
            payload_size,
            block_access_list: None,
            encoded_transactions: None,
            abort_token: None,
            explicit_build: false,
        })
    }

    pub fn gas_used(&self) -> u64 {
        if self.is_amsterdam {
            // EIP-8037: block gas = max(sum_regular, sum_state)
            self.block_regular_gas_used.max(self.block_state_gas_used)
        } else {
            self.payload.header.gas_limit - self.remaining_gas
        }
    }
}

impl PayloadBuildContext {
    fn parent_hash(&self) -> BlockHash {
        self.payload.header.parent_hash
    }

    pub fn block_number(&self) -> BlockNumber {
        self.payload.header.number
    }

    fn chain_config(&self) -> ChainConfig {
        self.store.get_chain_config()
    }

    fn base_fee_per_gas(&self) -> Option<u64> {
        self.payload.header.base_fee_per_gas
    }
}

/// A transaction skipped by `build_payload_t8n`, with the reason string
/// reported in the t8n `rejected` output.
#[derive(Debug, Clone)]
pub struct T8nRejectedTransaction {
    pub index: usize,
    pub hash: H256,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct PayloadBuildResult {
    pub blobs_bundle: BlobsBundle,
    pub block_value: U256,
    pub receipts: Vec<Receipt>,
    pub requests: Vec<EncodedRequests>,
    pub account_updates: Vec<AccountUpdate>,
    pub payload: Block,
    /// Block Access List for EIP-7928
    pub block_access_list: Option<BlockAccessList>,
    /// Pre-encoded verified canonical transaction bytes captured when `finalize_payload` computed
    /// `payload.header.transactions_root`, reused by `engine_getPayload*` without re-encoding.
    encoded_transactions: Option<Arc<[Bytes]>>,
}

impl PayloadBuildResult {
    /// Returns the pre-encoded canonical EIP-2718 bytes for `self.payload.body.transactions` when
    /// captured during `finalize_payload`.
    pub fn encoded_transactions(&self) -> Option<&Arc<[Bytes]>> {
        self.encoded_transactions.as_ref()
    }
}

impl From<PayloadBuildContext> for PayloadBuildResult {
    fn from(value: PayloadBuildContext) -> Self {
        let PayloadBuildContext {
            blobs_bundle,
            block_value,
            requests,
            receipts,
            account_updates,
            payload,
            block_access_list,
            encoded_transactions,
            ..
        } = value;

        Self {
            blobs_bundle,
            block_value,
            requests: requests.unwrap_or_default(),
            receipts,
            account_updates,
            payload,
            block_access_list,
            encoded_transactions,
        }
    }
}

impl Blockchain {
    /// Attempts to fetch a payload given it's id. If the payload is still being built, it will be finished.
    /// Fails if there is no payload or active payload build task for the given id.
    ///
    /// Releases the `payloads` registry lock before awaiting build completion so concurrent
    /// `engine_forkchoiceUpdated` calls with payload attributes are never blocked behind a
    /// finishing `engine_getPayload`.
    pub async fn get_payload(&self, payload_id: u64) -> Result<PayloadBuildResult, ChainError> {
        let payloads = self.payloads.clone();
        tokio::spawn(async move {
            let (task_to_finish, notify_tx, my_token, mut waiter_rx) = {
                let mut guard = payloads.lock().await;
                let idx = guard
                    .iter()
                    .position(|(id, _)| id == &payload_id)
                    .ok_or(ChainError::UnknownPayload)?;
                match &guard[idx].1 {
                    PayloadOrTask::Payload(payload) => return Ok((**payload).clone()),
                    PayloadOrTask::Finishing { rx, .. } => (None, None, 0, Some(rx.clone())),
                    PayloadOrTask::Task(task) => {
                        let token =
                            NEXT_FINISHING_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let (tx, rx) = tokio::sync::watch::channel(None);
                        let evict_abort = FinishingEvictGuard::new(
                            task.abort.clone(),
                            Arc::clone(&task.fcu_maintenance),
                        );
                        let failed = Arc::clone(&task.failed);
                        let prev = std::mem::replace(
                            &mut guard[idx].1,
                            PayloadOrTask::Finishing {
                                token,
                                rx,
                                evict_abort,
                                failed,
                            },
                        );
                        let PayloadOrTask::Task(task) = prev else {
                            unreachable!("matched PayloadOrTask::Task above")
                        };
                        (Some(task), Some(tx), token, None)
                    }
                }
            };

            if let Some(mut rx) = waiter_rx.take() {
                loop {
                    if let Some(res) = rx.borrow().clone() {
                        return res
                            .map(|(p, encoded)| {
                                let mut out = (*p).clone();
                                out.encoded_transactions = encoded;
                                out
                            })
                            .map_err(ChainError::Custom);
                    }
                    if rx.changed().await.is_err() {
                        return Err(ChainError::UnknownPayload);
                    }
                }
            }

            let task = task_to_finish.expect("either waiter or task");
            let tx = notify_tx.expect("notifier accompanies task");
            match task.finish().await {
                Ok(mut finished) => {
                    // Hand the pre-encoded canonical tx bytes to the immediate `get_payload`
                    // caller (and any concurrent waiters joining this same finish), then strip
                    // them from the long-lived `PayloadOrTask::Payload` cache entry so completed
                    // payloads never retain a duplicate serialized copy until cache eviction.
                    let encoded_for_response = finished.encoded_transactions.take();
                    let cached = Arc::new(finished);
                    {
                        let mut guard = payloads.lock().await;
                        if let Some((_, entry)) = guard.iter_mut().find(|(id, entry)| {
                            *id == payload_id
                                && matches!(entry, PayloadOrTask::Finishing { token, .. } if *token == my_token)
                        }) {
                            if let PayloadOrTask::Finishing { evict_abort, .. } = entry {
                                evict_abort.disarm();
                            }
                            *entry = PayloadOrTask::Payload(Arc::clone(&cached));
                        }
                    }
                    if tx.receiver_count() > 0 {
                        let _ = tx.send(Some(Ok((
                            Arc::clone(&cached),
                            encoded_for_response.clone(),
                        ))));
                    }
                    let mut response = match Arc::try_unwrap(cached) {
                        Ok(owned) => owned,
                        Err(shared) => (*shared).clone(),
                    };
                    response.encoded_transactions = encoded_for_response;
                    Ok(response)
                }
                Err(err) => {
                    {
                        let mut guard = payloads.lock().await;
                        if let Some(idx) = guard.iter().position(|(id, entry)| {
                            *id == payload_id
                                && matches!(entry, PayloadOrTask::Finishing { token, .. } if *token == my_token)
                        }) {
                            if let PayloadOrTask::Finishing { evict_abort, .. } = &mut guard[idx].1
                            {
                                evict_abort.disarm();
                            }
                            guard.remove(idx);
                        }
                    }
                    let _ = tx.send(Some(Err(err.to_string())));
                    Err(err)
                }
            }
        })
        .await
        .map_err(|_| ChainError::Custom("Failed to join get_payload task".to_string()))?
    }

    /// Starts a payload build process. The built payload can be retrieved by calling `get_payload`.
    /// The build process will run for the full block building timeslot or until `get_payload` is called
    pub async fn initiate_payload_build(self: Arc<Blockchain>, payload: Block, payload_id: u64) {
        let _ = self
            .initiate_payload_build_inner(payload, payload_id, None)
            .await;
    }

    /// Starts a payload build process only if `expected_generation` (or a same-head refresh on
    /// `payload.header.parent_hash`) is still the active canonical head. Returns `false` without
    /// spawning a builder or touching the bounded payload registry if a newer fork choice
    /// superseded this request.
    pub async fn initiate_payload_build_for_generation(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        expected_generation: u64,
    ) -> bool {
        self.initiate_payload_build_inner(payload, payload_id, Some(expected_generation))
            .await
    }

    async fn initiate_payload_build_inner(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        expected_generation: Option<u64>,
    ) -> bool {
        enum RegisterOutcome {
            CommitInFlight,
            Superseded,
            Registered(Vec<(u64, PayloadOrTask)>),
        }
        // Keep `fcu_maintenance.state` strictly inside a synchronous closure so the returned
        // `Future` remains `Send` while still serializing the final committed-head check and
        // registry insertion atomically with FCU commit transitions.
        let try_register_locked = |payloads: &mut Vec<(u64, PayloadOrTask)>,
                                   payload_slot: &mut Option<Block>|
         -> RegisterOutcome {
            let state_guard = if let Some(expected_generation) = expected_generation {
                let state = self.fcu_maintenance.lock_state();
                if state.is_committing() {
                    return RegisterOutcome::CommitInFlight;
                }
                let parent_hash = payload_slot
                    .as_ref()
                    .expect("payload present before registration")
                    .header
                    .parent_hash;
                if !state.matches_generation_or_head(parent_hash, expected_generation)
                    || self.storage.get_latest_block_header().hash() != parent_hash
                {
                    return RegisterOutcome::Superseded;
                }
                Some(state)
            } else {
                None
            };
            // EIP-8070: a node that builds payloads SHOULD permanently act as an eager
            // provider, so it holds complete blob data for every blob tx it may include.
            // Inert unless blob sampling is enabled.
            self.mempool.latch_eager_provider();
            // Defer dropping any evicted `PayloadOrTask` until AFTER `state_guard` and `payloads`
            // are released: `PayloadBuildTask::drop` calls `fcu_maintenance.wake_commit_waiters()`,
            // which locks `fcu_maintenance.state`.
            let mut evicted_entries = Vec::new();
            // Per Engine API, identical `(parent, attributes)` produce the same deterministic
            // `payload_id`: reuse any existing in-progress, finishing, or completed entry rather
            // than appending duplicates that could evict and abort an active `getPayload` for the
            // same ID. If an earlier unclaimed task already exited with an error or panic
            // (`failed == true`), replace it so a retried FCU can recover from a transient build
            // failure.
            if let Some(pos) = payloads.iter().position(|(id, _)| *id == payload_id) {
                let replace_failed = match &payloads[pos].1 {
                    PayloadOrTask::Task(task) => {
                        task.failed.load(std::sync::atomic::Ordering::Acquire)
                    }
                    PayloadOrTask::Finishing { rx, failed, .. } => {
                        failed.load(std::sync::atomic::Ordering::Acquire)
                            || rx.borrow().as_ref().is_some_and(Result::is_err)
                    }
                    PayloadOrTask::Payload(_) => false,
                };
                if !replace_failed {
                    drop(state_guard);
                    return RegisterOutcome::Registered(evicted_entries);
                }
                evicted_entries.push(payloads.remove(pos));
            }
            let payload = payload_slot
                .take()
                .expect("payload present before spawning build task");
            let self_clone = self.clone();
            let cancel_token = CancellationToken::new();
            let cancel_token_clone = cancel_token.clone();
            let abort_token = CancellationToken::new();
            let abort_token_clone = abort_token.clone();
            let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let failed_for_task = Arc::clone(&failed);
            let payload_build_task = tokio::task::spawn(async move {
                struct MarkFailedOnExit {
                    failed: Arc<std::sync::atomic::AtomicBool>,
                    succeeded: bool,
                }
                impl Drop for MarkFailedOnExit {
                    fn drop(&mut self) {
                        if !self.succeeded {
                            self.failed
                                .store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
                let mut exit_guard = MarkFailedOnExit {
                    failed: failed_for_task,
                    succeeded: false,
                };
                // The first build runs on the blocking pool like every rebuild, so a
                // forkchoiceUpdated with payload attributes never holds an async worker
                // thread for a whole block build. Race against parent supersession so a head
                // change immediately cancels a queued/running initial build and frees its permit
                // for the new head.
                let start = Instant::now();
                let last_built_seq = self_clone.mempool.tx_seq();
                let parent_hash = payload.header.parent_hash;
                let initial_build = self_clone
                    .spawn_bounded_payload_build(payload.clone(), abort_token_clone.clone());
                let initial_outcome = if let Some(generation) = expected_generation {
                    tokio::select! {
                        biased;
                        // Poll the completed build first so an already-finished first build is
                        // never discarded if supersession became ready concurrently.
                        outcome = initial_build => outcome,
                        _ = self_clone.wait_until_payload_parent_superseded(
                            parent_hash,
                            generation,
                        ) => BoundedPayloadBuildOutcome::Aborted,
                    }
                } else {
                    initial_build.await
                };
                let res = match initial_outcome {
                    BoundedPayloadBuildOutcome::Built(res) => *res?,
                    BoundedPayloadBuildOutcome::Panicked(err) => {
                        return Err(ChainError::Custom(format!(
                            "Payload-building task panicked: {err}"
                        )));
                    }
                    BoundedPayloadBuildOutcome::Aborted => {
                        return Err(ChainError::Custom("Payload build aborted".to_string()));
                    }
                };
                let built = self_clone
                    .rebuild_payload_until_done(
                        payload,
                        cancel_token_clone,
                        abort_token_clone,
                        start,
                        last_built_seq,
                        res,
                        expected_generation,
                    )
                    .await?;
                exit_guard.succeeded = true;
                Ok(built)
            });
            if payloads.len() >= MAX_PAYLOADS {
                // Prefer evicting the oldest non-`Finishing` entry (completed `Payload` or
                // unclaimed `Task`) so a new FCU never aborts an active `engine_getPayload` while
                // reclaimable slots exist; only fall back to index 0 if every slot is actively
                // `Finishing`.
                let evict_idx = payloads
                    .iter()
                    .position(|(_, entry)| !matches!(entry, PayloadOrTask::Finishing { .. }))
                    .unwrap_or(0);
                evicted_entries.push(payloads.remove(evict_idx));
            }
            payloads.push((
                payload_id,
                PayloadOrTask::Task(PayloadBuildTask {
                    task: Some(payload_build_task),
                    cancel: cancel_token,
                    abort: abort_token,
                    fcu_maintenance: self.fcu_pool_maintenance_handle(),
                    failed,
                }),
            ));
            drop(state_guard);
            RegisterOutcome::Registered(evicted_entries)
        };

        let mut payload_slot = Some(payload);
        loop {
            let commit_notified = self.fcu_maintenance.commit_notify().notified();
            tokio::pin!(commit_notified);
            commit_notified.as_mut().enable();

            // Acquire the payload registry lock BEFORE spawning the build task so cancelling this
            // async FCU caller while awaiting the lock can never detach an unregistered payload
            // builder outside `MAX_PAYLOADS`.
            let outcome = {
                let mut payloads = self.payloads.lock().await;
                try_register_locked(&mut payloads, &mut payload_slot)
            };
            match outcome {
                RegisterOutcome::CommitInFlight => {
                    commit_notified.await;
                }
                RegisterOutcome::Superseded => return false,
                RegisterOutcome::Registered(evicted_entries) => {
                    drop(evicted_entries);
                    return true;
                }
            }
        }
    }

    /// Runs one blocking payload build under `self.payload_build_permits` (capped at
    /// `MAX_PAYLOADS`) and `self.payload_blocking_submissions` (capped at `2 * MAX_PAYLOADS`),
    /// aborting immediately without touching the blocking pool or EVM when `abort_token` is
    /// cancelled on eviction.
    ///
    /// Moves the entire job (`Arc<Blockchain>`, `Block`, per-job `CancellationToken`, and active
    /// `OwnedSemaphorePermit`) through a shared `QueuedBuildJob` slot paired with a per-job child
    /// cancellation token (`job_abort`). If `abort_token` cancels OR the outer future is dropped
    /// (e.g. `run_until_cancelled` or Auth-RPC runtime teardown):
    /// - `ReleaseQueuedJob::drop` cancels `job_abort`, cooperatively stopping even a blocking
    ///   worker that already claimed the job so it releases its permit and `Arc<Blockchain>`
    ///   promptly, AND
    /// - drains `queued_job` immediately on the async side if the closure is still queued in a
    ///   saturated blocking pool, while `payload_blocking_submissions` strictly caps the total
    ///   empty stub closures that can sit in Tokio's blocking queue.
    async fn spawn_bounded_payload_build(
        self: &Arc<Blockchain>,
        payload: Block,
        abort_token: CancellationToken,
    ) -> BoundedPayloadBuildOutcome {
        let permit = tokio::select! {
            biased;
            _ = abort_token.cancelled() => {
                return BoundedPayloadBuildOutcome::Aborted;
            }
            permit = Arc::clone(&self.payload_build_permits).acquire_owned() => {
                match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        return BoundedPayloadBuildOutcome::Built(Err(ChainError::Custom(
                            "Payload build semaphore closed".to_string(),
                        )));
                    }
                }
            }
        };
        let queue_slot = tokio::select! {
            biased;
            _ = abort_token.cancelled() => {
                return BoundedPayloadBuildOutcome::Aborted;
            }
            slot = Arc::clone(&self.payload_blocking_submissions).acquire_owned() => {
                match slot {
                    Ok(slot) => slot,
                    Err(_) => {
                        return BoundedPayloadBuildOutcome::Built(Err(ChainError::Custom(
                            "Payload build queue semaphore closed".to_string(),
                        )));
                    }
                }
            }
        };
        if abort_token.is_cancelled() {
            return BoundedPayloadBuildOutcome::Aborted;
        }
        struct QueuedBuildJob {
            blockchain: Arc<Blockchain>,
            payload: Block,
            job_abort: CancellationToken,
            _permit: tokio::sync::OwnedSemaphorePermit,
        }
        struct ReleaseQueuedJob {
            queued_job: Arc<std::sync::Mutex<Option<QueuedBuildJob>>>,
            job_abort: CancellationToken,
            fcu_maintenance: Arc<FcuPoolMaintenance>,
        }
        impl Drop for ReleaseQueuedJob {
            fn drop(&mut self) {
                // Always signal the per-job token and wake any FCU commit-condvar waiter so a
                // blocking worker that already claimed `queued_job` still exits cooperatively if
                // this future is dropped (e.g. during `run_until_cancelled` or runtime teardown).
                self.job_abort.cancel();
                self.fcu_maintenance.wake_commit_waiters();
                drop(
                    self.queued_job
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take(),
                );
            }
        }
        let job_abort = abort_token.child_token();
        let queued_job = Arc::new(std::sync::Mutex::new(Some(QueuedBuildJob {
            blockchain: Arc::clone(self),
            payload,
            job_abort: job_abort.clone(),
            _permit: permit,
        })));
        let _release_on_drop = ReleaseQueuedJob {
            queued_job: Arc::clone(&queued_job),
            job_abort: job_abort.clone(),
            fcu_maintenance: self.fcu_pool_maintenance_handle(),
        };
        let job_for_blocking = Arc::clone(&queued_job);
        let handle = tokio::task::spawn_blocking(move || {
            let _queue_slot = queue_slot;
            // Claim the job only if the async caller has not already aborted and reclaimed its
            // payload, `Arc<Blockchain>`, and active permit while this closure was queued.
            let Some(job) = job_for_blocking
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            else {
                return Err(ChainError::Custom("Payload build aborted".to_string()));
            };
            if job.job_abort.is_cancelled() {
                return Err(ChainError::Custom("Payload build aborted".to_string()));
            }
            job.blockchain
                .build_payload_inner(job.payload, None, true, Some(job.job_abort))
        });
        tokio::select! {
            biased;
            _ = abort_token.cancelled() => {
                job_abort.cancel();
                drop(
                    queued_job
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take(),
                );
                BoundedPayloadBuildOutcome::Aborted
            }
            res = handle => {
                match res {
                    Ok(res) => BoundedPayloadBuildOutcome::Built(res.map(Box::new)),
                    Err(err) => BoundedPayloadBuildOutcome::Panicked(err),
                }
            }
        }
    }

    /// Build the given payload and keep on rebuilding it until either the time slot
    /// given by `SECONDS_PER_SLOT` is up or the `cancel_token` is cancelled
    pub async fn build_payload_loop(
        self: Arc<Blockchain>,
        payload: Block,
        cancel_token: CancellationToken,
    ) -> Result<PayloadBuildResult, ChainError> {
        let start = Instant::now();
        // TODO(#4997): start with an empty block
        // Snapshot the mempool sequence *before* the build so any tx that lands
        // during the build is seen as newer than the current `res`.
        let last_built_seq = self.mempool.tx_seq();
        let res = self.build_payload_inner(payload.clone(), None, true, None)?;
        self.rebuild_payload_until_done(
            payload,
            cancel_token,
            CancellationToken::new(),
            start,
            last_built_seq,
            res,
            None,
        )
        .await
    }

    fn is_payload_parent_superseded(
        &self,
        parent_hash: BlockHash,
        expected_generation: u64,
    ) -> bool {
        let state = self.fcu_maintenance.lock_state();
        if state.is_committing() {
            return false;
        }
        !state.matches_generation_or_head(parent_hash, expected_generation)
            || self.storage.get_latest_block_header().hash() != parent_hash
    }

    async fn wait_until_payload_parent_superseded(
        &self,
        parent_hash: BlockHash,
        expected_generation: u64,
    ) {
        let mut head_changes = self.storage.sync_status_changes();
        loop {
            let commit_notified = self.fcu_maintenance.commit_notify().notified();
            tokio::pin!(commit_notified);
            commit_notified.as_mut().enable();
            if self.is_payload_parent_superseded(parent_hash, expected_generation) {
                return;
            }
            tokio::select! {
                _ = commit_notified => {}
                res = head_changes.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// The part of [`Self::build_payload_loop`] after the first build: rebuilds `payload`
    /// as new transactions arrive until the slot that began at `start` ends, `cancel_token` is
    /// cancelled, or (when `expected_generation` is supplied) a newer fork choice supersedes
    /// `payload.header.parent_hash`, starting from `res`, the first build, which saw the mempool
    /// up to `last_built_seq`.
    #[allow(clippy::too_many_arguments)]
    async fn rebuild_payload_until_done(
        self: Arc<Blockchain>,
        payload: Block,
        cancel_token: CancellationToken,
        abort_token: CancellationToken,
        start: Instant,
        mut last_built_seq: u64,
        mut res: PayloadBuildResult,
        expected_generation: Option<u64>,
    ) -> Result<PayloadBuildResult, ChainError> {
        const SECONDS_PER_SLOT: Duration = Duration::from_secs(12);
        let parent_hash = payload.header.parent_hash;
        let mut head_changes = self.storage.sync_status_changes();
        // Attempt to rebuild the payload as many times within the given timeframe to maximize fee revenue
        while start.elapsed() < SECONDS_PER_SLOT && !cancel_token.is_cancelled() {
            let commit_notified = self.fcu_maintenance.commit_notify().notified();
            tokio::pin!(commit_notified);
            if expected_generation.is_some() {
                commit_notified.as_mut().enable();
            }
            if expected_generation.is_some_and(|generation| {
                self.is_payload_parent_superseded(parent_hash, generation)
            }) {
                break;
            }
            // Wait for new transactions, cancellation, head supersession, or slot deadline before rebuilding
            let remaining = SECONDS_PER_SLOT.saturating_sub(start.elapsed());
            let notified = self.mempool.tx_added().notified();
            tokio::select! {
                _ = notified => {}
                _ = commit_notified, if expected_generation.is_some() => {
                    if expected_generation.is_some_and(|generation| {
                        self.is_payload_parent_superseded(parent_hash, generation)
                    }) {
                        break;
                    }
                    continue;
                }
                res = head_changes.changed(), if expected_generation.is_some() => {
                    if res.is_err()
                        || expected_generation.is_some_and(|generation| {
                            self.is_payload_parent_superseded(parent_hash, generation)
                        })
                    {
                        break;
                    }
                    continue;
                }
                _ = abort_token.cancelled() => {
                    return Err(ChainError::Custom("Payload build aborted".to_string()));
                }
                _ = cancel_token.cancelled() => break,
                _ = tokio::time::sleep(remaining) => break,
            }
            if expected_generation.is_some_and(|generation| {
                self.is_payload_parent_superseded(parent_hash, generation)
            }) {
                break;
            }
            let seq_before = self.mempool.tx_seq();
            let building_task =
                self.spawn_bounded_payload_build(payload.clone(), abort_token.clone());
            // Cancel the current rebuild if `get_payload` arrives early OR if a newer fork choice
            // supersedes this builder's parent: dropping `building_task` fires
            // `ReleaseQueuedJob::drop`, which cancels the per-job token so the blocking worker
            // releases its semaphore permit and thread promptly while retaining the last completed
            // `res` for this `payload_id`.
            let rebuild_outcome = if let Some(generation) = expected_generation {
                tokio::select! {
                    biased;
                    outcome = building_task => Some(outcome),
                    _ = cancel_token.cancelled() => None,
                    _ = self.wait_until_payload_parent_superseded(parent_hash, generation) => None,
                }
            } else {
                cancel_token.run_until_cancelled(building_task).await
            };
            match rebuild_outcome {
                Some(BoundedPayloadBuildOutcome::Built(current_res)) => {
                    res = *current_res?;
                    last_built_seq = seq_before;
                }
                Some(BoundedPayloadBuildOutcome::Panicked(err)) => {
                    warn!(%err, "Payload-building task panicked");
                }
                Some(BoundedPayloadBuildOutcome::Aborted) => {
                    return Err(ChainError::Custom("Payload build aborted".to_string()));
                }
                None => {}
            }
        }

        // If a tx landed after the snapshot that produced `res`, do one final
        // build before returning. Covers both races: (a) cancellation dropping
        // an in-progress rebuild via `run_until_cancelled`, and (b) the slot-
        // timeout `select!` arm winning over a simultaneous `tx_added`
        // notification near the slot boundary.
        //
        // When the loop was cancelled, `engine_getPayload` is blocked on this
        // task and must answer within the Engine API deadline (1s), while a
        // full rebuild of a large block can exceed that deadline on its own —
        // under sustained mempool inflow `tx_seq() > last_built_seq` is true
        // on essentially every call, so an unconditional rebuild here puts one
        // whole extra block build on the proposal critical path. In that case
        // only rebuild when the payload we hold is empty: returning a slightly
        // stale block is fine (geth/reth return best-so-far too), but
        // proposing an empty block while the mempool has transactions is not
        // (race (a) with no completed rebuild yet).
        //
        // TODO(#5011): two paths below can still put a full build on the
        // critical path, so this narrows the exposure rather than removing it.
        // First, the empty-payload case still rebuilds over the whole mempool;
        // that has to stay correct (it is the race this guard exists for), but
        // a large mempool of txs that never make it into a block — low-fee or
        // nonce-gapped — can make even that approach the deadline. Second, this
        // rebuild is not cancellable: unlike the in-loop build it runs as a
        // plain `spawn_blocking(..).await`, so a `getPayload` arriving while a
        // slot-timeout rebuild is in flight waits for it to finish. Bounding
        // either needs a time-boxed or partial build, not a guard here.
        if self.mempool.tx_seq() > last_built_seq
            && !abort_token.is_cancelled()
            && !expected_generation.is_some_and(|generation| {
                self.is_payload_parent_superseded(parent_hash, generation)
            })
            && (!cancel_token.is_cancelled() || res.payload.body.transactions.is_empty())
        {
            let final_build = self.spawn_bounded_payload_build(payload, abort_token.clone());
            let final_outcome = if let Some(generation) = expected_generation {
                tokio::select! {
                    biased;
                    outcome = final_build => Some(outcome),
                    _ = self.wait_until_payload_parent_superseded(parent_hash, generation) => None,
                }
            } else {
                Some(final_build.await)
            };
            match final_outcome {
                Some(BoundedPayloadBuildOutcome::Built(Ok(final_res))) => res = *final_res,
                Some(BoundedPayloadBuildOutcome::Built(Err(err))) => {
                    warn!(%err, "Final payload rebuild failed; returning previous result")
                }
                Some(BoundedPayloadBuildOutcome::Panicked(err)) => {
                    warn!(%err, "Final payload rebuild task panicked")
                }
                Some(BoundedPayloadBuildOutcome::Aborted) => {
                    return Err(ChainError::Custom("Payload build aborted".to_string()));
                }
                None => {}
            }
        }

        if !cancel_token.is_cancelled() {
            // Slot elapsed without `get_payload` claiming this build: drop the pre-encoded
            // canonical transaction copy so unclaimed completed tasks in `Blockchain::payloads`
            // do not retain duplicate serialized transaction bytes until cache eviction.
            res.encoded_transactions = None;
        }

        self.log_glamsterdam_banner_if_first_amsterdam_block(&res.payload.header);

        Ok(res)
    }

    /// Logs the Glamsterdam banner when `header`, a block this node just built, is the
    /// chain's first Amsterdam block. The parent is only read while the banner is still
    /// pending and Amsterdam applies to the block.
    fn log_glamsterdam_banner_if_first_amsterdam_block(&self, header: &BlockHeader) {
        if !matches!(self.options.r#type, BlockchainType::L1) || crate::glamsterdam::shown() {
            return;
        }
        let config = self.storage.get_chain_config();
        if !config.is_amsterdam_activated(header.timestamp) {
            return;
        }
        match self.storage.get_block_header_by_hash(header.parent_hash) {
            Ok(Some(parent)) => {
                if crate::glamsterdam::is_first_amsterdam_block(
                    &config,
                    parent.timestamp,
                    header.timestamp,
                ) {
                    crate::glamsterdam::log_once(header.number, header.hash());
                }
            }
            Ok(None) => {}
            Err(err) => debug!(%err, "Could not read the parent of a built payload"),
        }
    }

    /// Completes the payload building process, return the block value.
    /// Transactions are pulled from the mempool.
    pub fn build_payload(&self, payload: Block) -> Result<PayloadBuildResult, ChainError> {
        self.build_payload_inner(payload, None, false, None)
    }

    /// Builds a payload from an explicit, ordered list of transactions instead of the
    /// mempool. Used by `testing_buildBlockV1`. Every transaction must execute
    /// successfully and is included in the given order; the first failing
    /// transaction aborts the build (matching geth's `BuildTestingPayload`).
    pub fn build_payload_with_transactions(
        &self,
        payload: Block,
        transactions: Vec<Transaction>,
    ) -> Result<PayloadBuildResult, ChainError> {
        self.build_payload_inner(payload, Some(transactions), false, None)
    }

    /// Builds a payload for the t8n tool from an explicit, ordered list of
    /// transactions. Unlike `build_payload_with_transactions`, an invalid
    /// transaction does not abort the build: it is skipped and reported, and
    /// the remaining transactions are still applied (t8n semantics).
    ///
    /// `block_hash_cache` pre-seeds BLOCKHASH resolution with the ancestor
    /// hashes supplied by the t8n environment (`blockHashes`), which have no
    /// backing headers in the store.
    ///
    /// `state_test` selects state-test semantics, matching EELS: no system
    /// operations of any kind — no beacon-root or history calls, no requests
    /// extraction, no withdrawals — only the transactions themselves.
    pub fn build_payload_t8n(
        &self,
        payload: Block,
        transactions: Vec<Transaction>,
        block_hash_cache: BTreeMap<BlockNumber, BlockHash>,
        state_test: bool,
    ) -> Result<
        (
            PayloadBuildResult,
            Vec<T8nRejectedTransaction>,
            Option<String>,
        ),
        ChainError,
    > {
        let mut context = PayloadBuildContext::new_with_block_hash_cache(
            payload,
            &self.storage,
            &self.options.r#type,
            block_hash_cache,
        )?;

        if !state_test && matches!(self.options.r#type, BlockchainType::L1) {
            self.apply_system_operations(&mut context)?;
        }
        context.explicit_build = true;

        let chain_config = context.chain_config();
        let block_fork = chain_config.fork(context.payload.header.timestamp);
        let mut rejected = Vec::new();
        let base_fee = context.base_fee_per_gas();
        for (index, tx) in transactions.into_iter().enumerate() {
            // Classic block gas allowance: a transaction whose gas limit
            // exceeds the remaining block gas is rejected. Amsterdam replaces
            // this with the 2D inclusion check inside `apply_tx_to_payload`.
            if !context.is_amsterdam && tx.gas_limit() > context.remaining_gas {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash: tx.hash(&NativeCrypto),
                    error: format!(
                        "Gas allowance exceeded: transaction gas limit {} is \
                         more than the block's remaining gas {}",
                        tx.gas_limit(),
                        context.remaining_gas
                    ),
                });
                continue;
            }
            // Fork gating and chain id are otherwise only enforced at
            // mempool admission, which explicit builds bypass.
            let pre_fork = match tx.tx_type() {
                TxType::EIP4844 if block_fork < Fork::Cancun => {
                    Some("Type 3 transactions are not supported before the Cancun fork")
                }
                TxType::EIP7702 if block_fork < Fork::Prague => {
                    Some("Type 4 transactions are not supported before the Prague fork")
                }
                _ => None,
            };
            if let Some(error) = pre_fork {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash: tx.hash(&NativeCrypto),
                    error: error.to_string(),
                });
                continue;
            }
            if let Some(tx_chain_id) = tx.chain_id()
                && tx_chain_id != chain_config.chain_id
            {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash: tx.hash(&NativeCrypto),
                    error: InvalidBlockError::InvalidTransactionChainId {
                        have: tx_chain_id,
                        want: chain_config.chain_id,
                    }
                    .to_string(),
                });
                continue;
            }
            let sender = match tx.sender(&NativeCrypto) {
                Ok(sender) => sender,
                Err(error) => {
                    rejected.push(T8nRejectedTransaction {
                        index,
                        hash: tx.hash(&NativeCrypto),
                        error: format!("Couldn't recover addresses with error: {error}"),
                    });
                    continue;
                }
            };
            let tip = tx.effective_gas_tip(base_fee).unwrap_or_default();
            let head = HeadTransaction {
                tx: MempoolTransaction::new(tx, sender),
                tip,
            };
            let hash = head.tx.tx_hash();
            if let Err(error) = self.apply_tx_to_payload(head, &mut context) {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash,
                    error: error.to_string(),
                });
            }
        }

        // EIP-7928: Post-tx phase uses index n+1 for both withdrawals and requests.
        // Withdrawals precede the request system calls, as on block import; see the
        // ordering note in `LEVM::execute_block`.
        if !state_test
            && context
                .chain_config()
                .is_amsterdam_activated(context.payload.header.timestamp)
        {
            let post_tx_index =
                u32::try_from(context.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
            context.vm.set_bal_index(post_tx_index);
            // Record withdrawal recipients as touched addresses per EIP-7928
            if let Some(recorder) = context.vm.db.bal_recorder_mut()
                && let Some(withdrawals) = &context.payload.body.withdrawals
            {
                recorder.extend_touched_addresses(withdrawals.iter().map(|w| w.address));
            }
        }
        // A failing request-producing system contract — reverting, or absent
        // where the fork requires it (EIP-7002/7251/8282) — invalidates the
        // block. The t8n still emits a full result, with the empty requests
        // set matching EELS, and reports the failure as a block exception.
        let mut block_exception = None;
        if !state_test {
            self.apply_withdrawals(&mut context)?;
            if let Err(error) = self.extract_requests(&mut context) {
                block_exception = Some(error.to_string());
                context.requests = context
                    .chain_config()
                    .is_prague_activated(context.payload.header.timestamp)
                    .then_some(Vec::new());
            }
        }
        self.finalize_payload(&mut context)?;

        Ok((context.into(), rejected, block_exception))
    }

    /// Shared block-building pipeline. When `explicit_transactions` is `None` the
    /// payload is filled from the mempool; otherwise the provided transactions are
    /// applied verbatim.
    fn build_payload_inner(
        &self,
        payload: Block,
        explicit_transactions: Option<Vec<Transaction>>,
        retain_encoded_transactions: bool,
        abort_token: Option<CancellationToken>,
    ) -> Result<PayloadBuildResult, ChainError> {
        if abort_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(ChainError::Custom("Payload build aborted".to_string()));
        }
        let since = Instant::now();

        debug!("Building payload");
        let base_fee = payload.header.base_fee_per_gas.unwrap_or_default();
        let mut context = PayloadBuildContext::new(payload, &self.storage, &self.options.r#type)?;
        context.abort_token = abort_token;

        if let BlockchainType::L1 = self.options.r#type {
            self.apply_system_operations(&mut context)?;
        }
        context.explicit_build = explicit_transactions.is_some();
        match explicit_transactions {
            None => self.fill_transactions(&mut context)?,
            Some(transactions) => self.fill_explicit_transactions(&mut context, transactions)?,
        }
        // EIP-7928: Post-tx phase uses index n+1 for both withdrawals and requests.
        // Withdrawals precede the request system calls, as on block import; see the
        // ordering note in `LEVM::execute_block`.
        if context
            .chain_config()
            .is_amsterdam_activated(context.payload.header.timestamp)
        {
            let post_tx_index =
                u32::try_from(context.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
            context.vm.set_bal_index(post_tx_index);
            // Record withdrawal recipients as touched addresses per EIP-7928
            if let Some(recorder) = context.vm.db.bal_recorder_mut()
                && let Some(withdrawals) = &context.payload.body.withdrawals
            {
                recorder.extend_touched_addresses(withdrawals.iter().map(|w| w.address));
            }
        }
        let check_aborted = |abort_token: &Option<CancellationToken>| -> Result<(), ChainError> {
            if abort_token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(ChainError::Custom("Payload build aborted".to_string()));
            }
            Ok(())
        };
        check_aborted(&context.abort_token)?;
        self.apply_withdrawals(&mut context)?;
        check_aborted(&context.abort_token)?;
        self.extract_requests(&mut context)?;
        check_aborted(&context.abort_token)?;
        self.finalize_payload_inner(&mut context, retain_encoded_transactions)?;

        let interval = Instant::now().duration_since(since).as_millis();

        tracing::debug!(
            "[METRIC] BUILDING PAYLOAD TOOK: {interval} ms, base fee {}",
            base_fee
        );
        metrics!(METRICS_BLOCKS.set_block_building_ms(interval as i64));
        metrics!(METRICS_BLOCKS.set_block_building_base_fee(base_fee as i64));
        let gas_used = context.gas_used();
        if gas_used > 0 {
            let as_gigas = (gas_used as f64).div(10_f64.powf(9_f64));

            if interval != 0 {
                let throughput = (as_gigas) / (interval as f64) * 1000_f64;
                metrics!(METRICS_BLOCKS.set_latest_gigagas_block_building(throughput));

                tracing::debug!(
                    "[METRIC] BLOCK BUILDING THROUGHPUT: {throughput} Gigagas/s TIME SPENT: {interval} msecs"
                );
            }
        }

        Ok(context.into())
    }

    pub fn apply_withdrawals(&self, context: &mut PayloadBuildContext) -> Result<(), EvmError> {
        let binding = Vec::new();
        let withdrawals = context
            .payload
            .body
            .withdrawals
            .as_ref()
            .unwrap_or(&binding);
        context.vm.process_withdrawals(withdrawals)
    }

    // This function applies system level operations:
    // - Call beacon root contract, and obtain the new state root
    // - Call block hash process contract, and store parent block hash
    pub fn apply_system_operations(
        &self,
        context: &mut PayloadBuildContext,
    ) -> Result<(), EvmError> {
        context.vm.apply_system_calls(&context.payload.header)
    }

    /// Fetches suitable transactions from the mempool
    /// Returns two transaction queues, one for plain and one for blob txs
    pub fn fetch_mempool_transactions(
        &self,
        context: &mut PayloadBuildContext,
    ) -> Result<(TransactionQueue, TransactionQueue), ChainError> {
        let blob_fee: u64 = context.base_fee_per_blob_gas.try_into().map_err(|_| {
            ChainError::Custom("base_fee_per_blob_gas does not fit in u64".to_owned())
        })?;
        let tx_filter = PendingTxFilter {
            /*TODO(https://github.com/lambdaclass/ethrex/issues/680): add tip filter */
            base_fee: context.base_fee_per_gas(),
            blob_fee: Some(blob_fee),
            ..Default::default()
        };
        let plain_tx_filter = PendingTxFilter {
            only_plain_txs: true,
            ..tx_filter
        };
        let blob_tx_filter = PendingTxFilter {
            only_blob_txs: true,
            ..tx_filter
        };
        Ok((
            // Plain txs
            TransactionQueue::new(
                self.mempool.filter_transactions(&plain_tx_filter)?,
                context.base_fee_per_gas(),
            )?,
            // Blob txs
            TransactionQueue::new(
                self.mempool.filter_transactions(&blob_tx_filter)?,
                context.base_fee_per_gas(),
            )?,
        ))
    }

    /// EIP-7872: Computes effective max blobs per block.
    /// Returns min(protocol_max, user_configured_max).
    fn effective_max_blobs(&self, context: &PayloadBuildContext) -> usize {
        let protocol_max = context
            .chain_config()
            .get_fork_blob_schedule(context.payload.header.timestamp)
            .map(|schedule| schedule.max)
            .unwrap_or_default();
        match self.options.max_blobs_per_block {
            Some(user_max) => protocol_max.min(user_max) as usize,
            None => protocol_max as usize,
        }
    }

    /// Fills the payload with transactions taken from the mempool
    /// Returns the block value
    pub fn fill_transactions(&self, context: &mut PayloadBuildContext) -> Result<(), ChainError> {
        let chain_config = context.chain_config();
        let max_blob_number_per_block = self.effective_max_blobs(context);

        debug!("Fetching transactions from mempool");
        // Fetch mempool transactions
        let (mut plain_txs, mut blob_txs) = self.fetch_mempool_transactions(context)?;
        // Execute and add transactions to payload (if suitable)
        // The least gas any transaction can take at this fork: 21,000 before Amsterdam, and the
        // 12,000 an EIP-2780 self-transfer takes from it. Ending the block at 21,000 left out a
        // pending self-transfer that fits in the last 12,000 to 20,999 gas.
        let lowest_transaction_gas = if context.is_amsterdam {
            TX_BASE_COST_AMSTERDAM
        } else {
            TX_GAS_COST
        };
        loop {
            if context
                .abort_token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(ChainError::Custom("Payload build aborted".to_string()));
            }
            // Check if we have enough gas to run more transactions
            if context.remaining_gas < lowest_transaction_gas {
                debug!("No more gas to run transactions");
                break;
            };
            if !blob_txs.is_empty()
                && context.blobs_bundle.commitments.len() >= max_blob_number_per_block
            {
                debug!("No more blob gas to run blob transactions");
                blob_txs.clear();
            }
            // Fetch the next transactions
            let (head_tx, is_blob) = match (plain_txs.peek(), blob_txs.peek()) {
                (None, None) => break,
                (None, Some(tx)) => (tx, true),
                (Some(tx), None) => (tx, false),
                (Some(a), Some(b)) if b < a => (b, true),
                (Some(tx), _) => (tx, false),
            };

            let txs = if is_blob {
                &mut blob_txs
            } else {
                &mut plain_txs
            };

            // Check if we have enough gas to run the transaction.
            // EIP-7825/EIP-8037: for Amsterdam, cap at TX_MAX_GAS_LIMIT since
            // remaining_gas tracks regular gas only.
            let tx_gas_reservation = if context.is_amsterdam {
                head_tx.tx.gas_limit().min(TX_MAX_GAS_LIMIT_AMSTERDAM)
            } else {
                head_tx.tx.gas_limit()
            };
            if context.remaining_gas < tx_gas_reservation {
                debug!(
                    "Skipping transaction: {}, no gas left",
                    head_tx.tx.tx_hash()
                );
                // We don't have enough gas left for the transaction, so we skip all txs from this account
                txs.pop();
                continue;
            }

            // Check adding a transaction wouldn't exceed the Osaka block size limit of 10 MiB
            // if inclusion of the transaction puts the block size over the size limit
            // we don't add any more txs to the payload.
            let potential_rlp_block_size =
                context.payload_size + head_tx.encode_canonical_len() as u64;
            if context
                .chain_config()
                .is_osaka_activated(context.payload.header.timestamp)
                && potential_rlp_block_size > MAX_RLP_BLOCK_SIZE
            {
                break;
            }
            context.payload_size = potential_rlp_block_size;

            let tx_hash = head_tx.tx.tx_hash();

            // Check whether the tx is replay-protected
            if head_tx.tx.protected() && !chain_config.is_eip155_activated(context.block_number()) {
                // Ignore replay protected tx & all txs from the sender
                // Pull transaction from the mempool
                debug!("Ignoring replay-protected transaction: {}", tx_hash);
                txs.pop();
                self.remove_transaction_from_pool_for_parent_head(
                    &tx_hash,
                    context.payload.header.parent_hash,
                    context.abort_token.as_ref(),
                )?;
                continue;
            }

            // EIP-8141 fork gating: drop frame transactions that reached the payload
            // builder before Hegota has activated. These must never be included in a
            // block until the fork is live.
            if head_tx.tx_type() == TxType::Frame
                && !chain_config.is_hegota_activated(context.payload.header.timestamp)
            {
                debug!("Skipping frame transaction before Hegota fork: {}", tx_hash);
                txs.pop();
                self.remove_transaction_from_pool_for_parent_head(
                    &tx_hash,
                    context.payload.header.parent_hash,
                    context.abort_token.as_ref(),
                )?;
                continue;
            }

            // EIP-8141 expiry: drop frame txs whose
            // expiry deadline is behind the block being built. Deterministic
            // for this payload timestamp, so remove from the pool as well.
            if let Transaction::FrameTransaction(frame_tx) = &*head_tx.tx
                && frame_tx
                    .expiry_deadline()
                    .is_some_and(|deadline| deadline < context.payload.header.timestamp)
            {
                debug!("Skipping expired frame transaction: {}", tx_hash);
                txs.pop();
                self.remove_transaction_from_pool_for_parent_head(
                    &tx_hash,
                    context.payload.header.parent_hash,
                    context.abort_token.as_ref(),
                )?;
                continue;
            }

            let is_frame = head_tx.tx_type() == TxType::Frame;

            match self.apply_tx_to_payload(head_tx, context) {
                Ok(()) => txs.shift()?,
                Err(e) => {
                    // Never mistake a cooperative build-abort cancellation (including mid-tx EVM
                    // cancellation) for a transaction validation/execution failure that could
                    // evict a valid transaction from the mempool.
                    if context
                        .abort_token
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(ChainError::Custom("Payload build aborted".to_string()));
                    }
                    // Frame-tx failures are deterministic (signatures bind the
                    // whole tx) EXCEPT nonce mismatches, which are transient
                    // queue-ordering artifacts — keep those pooled for a later
                    // block, mirroring how regular txs are treated.
                    //
                    // Regular txs are likewise kept pooled on failure, since the
                    // usual cause is a transient queue-ordering/nonce/balance
                    // artifact that a later block resolves. But a
                    // DETERMINISTICALLY-invalid regular tx (intrinsic gas below
                    // the minimum or the calldata floor, or initcode over the
                    // size cap) can never become valid at its nonce; keeping it
                    // pooled lets it re-occupy the sender's queue head on every
                    // build and starve that sender's other txs indefinitely.
                    // Evict those too.
                    let evict = if is_frame {
                        !is_nonce_mismatch(&e)
                    } else {
                        is_deterministic_invalid(&e)
                    };
                    if evict {
                        // Neutral wording on purpose: the two branches evict for
                        // different reasons (a frame tx for any non-nonce-mismatch
                        // failure, a regular tx only for a deterministic one), so
                        // naming either reason here would mislabel the other.
                        debug!("Evicting transaction {tx_hash} from the pool: {e}");
                        self.remove_transaction_from_pool_for_parent_head(
                            &tx_hash,
                            context.payload.header.parent_hash,
                            context.abort_token.as_ref(),
                        )?;
                    }
                    txs.pop()
                }
            }
        }
        Ok(())
    }

    /// Applies an explicit, ordered list of transactions to the payload, bypassing
    /// the mempool. Used by `testing_buildBlockV1`. Every transaction must execute
    /// successfully; the first failure aborts the build.
    ///
    /// Blob (type-3) transactions carry no sidecar in the canonical encoding accepted
    /// here, so the resulting blobs bundle is empty; blob gas is still accounted from
    /// the tx's versioned hashes (see `apply_blob_transaction`).
    fn fill_explicit_transactions(
        &self,
        context: &mut PayloadBuildContext,
        transactions: Vec<Transaction>,
    ) -> Result<(), ChainError> {
        let base_fee = context.base_fee_per_gas();
        for tx in transactions {
            // L1 blocks must not contain L2-only transaction types (`FeeToken`
            // 0x7d, `Privileged` 0x7e). Block import rejects them too
            // (`validate_l1_transaction_types`); reject here so an explicit-tx
            // build never produces a payload no other L1 client would accept.
            if let BlockchainType::L1 = self.options.r#type
                && tx.tx_type().is_l2_only()
            {
                return Err(ChainError::Custom(format!(
                    "transaction type {:#x} is not valid on L1",
                    tx.tx_type() as u8
                )));
            }
            let sender = tx.sender(&NativeCrypto).map_err(|err| {
                ChainError::Custom(format!("invalid transaction signature: {err}"))
            })?;
            let tip = tx.effective_gas_tip(base_fee).unwrap_or_default();
            let head = HeadTransaction {
                tx: MempoolTransaction::new(tx, sender),
                tip,
            };
            self.apply_tx_to_payload(head, context)?;
        }
        Ok(())
    }

    /// Apply a single transaction to the in-progress payload.
    ///
    /// Runs the full per-tx pipeline: EIP-8037 2D inclusion check, EIP-7928
    /// BAL index/checkpoint setup, sender/recipient recording, dispatch to
    /// blob/plain execution, and on failure rolls the BAL recorder back so
    /// rejected txs leave no trace. On success the tx is appended to the
    /// payload body and the receipt to `context.receipts`.
    ///
    /// Caller is responsible for mempool bookkeeping (advancing or dropping
    /// the sender's queue) — this function only mutates the payload context.
    pub fn apply_tx_to_payload(
        &self,
        head: HeadTransaction,
        context: &mut PayloadBuildContext,
    ) -> Result<(), ChainError> {
        let tx_hash = head.tx.tx_hash();

        // EIP-8037 (Amsterdam+, PR #2703): per-tx 2D inclusion check against
        // running block totals. Run BEFORE we touch the BAL recorder so a
        // rejected tx doesn't even produce a sender/recipient touch.
        if context.is_amsterdam
            && let Err(e) = check_2d_gas_allowance(
                &head.tx,
                context.block_regular_gas_used,
                context.block_state_gas_used,
                context.payload.header.gas_limit,
            )
        {
            debug!("Skipping tx {tx_hash:x}: fails 2D inclusion check: {e}");
            return Err(e.into());
        }

        // Set BAL index for this transaction (1-indexed per EIP-7928).
        // Must happen BEFORE tx_checkpoint: set_bal_index flushes net-zero
        // filters for the previous (committed) tx, which may insert reads.
        let tx_index =
            u32::try_from(context.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
        context.vm.set_bal_index(tx_index);

        // EIP-7928: lightweight tx-level checkpoint before trying the tx.
        // If the tx is rejected, restore so only included txs affect the BAL.
        // Taken after set_bal_index (which flushes previous tx) but before
        // this tx's touches, so rejected txs leave no trace.
        let bal_checkpoint = context
            .vm
            .db
            .bal_recorder
            .as_ref()
            .map(|r| r.tx_checkpoint());

        // Record the tx sender for BAL. The recipient is NOT recorded here:
        // it is recorded when the prepare region loads it (default_hook), per
        // the EIP-7928 v7.1.0 update — an EIP-7702 auth halt before the
        // recipient load must exclude it. Mirrors `execute_block`.
        if let Some(recorder) = context.vm.db.bal_recorder_mut() {
            recorder.record_touched_address(head.tx.sender());
        }

        let receipt = match self.apply_transaction(&head, context) {
            Ok(receipt) => {
                metrics!(METRICS_TX.inc_tx_with_type(MetricsTxType(head.tx_type())));
                receipt
            }
            Err(e) => {
                if let (Some(recorder), Some(checkpoint)) =
                    (context.vm.db.bal_recorder_mut(), bal_checkpoint)
                {
                    recorder.tx_restore(checkpoint);
                }
                // Classify cooperative payload-build cancellation (e.g. `getPayload` stopping an
                // in-progress rebuild mid-EVM) BEFORE logging or bumping transaction error metrics.
                if context
                    .abort_token
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(ChainError::Custom("Payload build aborted".to_string()));
                }
                debug!("Failed to execute transaction: {tx_hash:x}, {e}");
                metrics!(METRICS_TX.inc_tx_errors(e.to_metric()));
                return Err(e);
            }
        };

        debug!("Adding transaction: {} to payload", tx_hash);
        context.payload.body.transactions.push(head.into());
        context.receipts.push(receipt);
        Ok(())
    }

    /// Executes the transaction, updates gas-related context values & return the receipt
    /// The payload build context should have enough remaining gas to cover the transaction's gas_limit
    fn apply_transaction(
        &self,
        head: &HeadTransaction,
        context: &mut PayloadBuildContext,
    ) -> Result<Receipt, ChainError> {
        match **head {
            Transaction::EIP4844Transaction(_) => self.apply_blob_transaction(head, context),
            _ => apply_plain_transaction(head, context),
        }
    }

    /// Runs a blob transaction, updates the gas count & blob data and returns the receipt
    fn apply_blob_transaction(
        &self,
        head: &HeadTransaction,
        context: &mut PayloadBuildContext,
    ) -> Result<Receipt, ChainError> {
        // Fetch blobs bundle
        let tx_hash = head.tx.tx_hash();
        let max_blob_number_per_block = self.effective_max_blobs(context);
        // The blob count drives blob-gas accounting. Normally it comes from the
        // mempool sidecar; for an explicit build (`testing_buildBlockV1`) there is
        // no sidecar, so derive it from the tx's versioned hashes and leave the
        // blobs bundle empty (the EVM only needs the hashes, which are in the tx).
        let (blob_count, bundle) = match self.mempool.get_blobs_bundle(tx_hash)? {
            Some(stored_bundle) => {
                // Resolve the bundle: if blobs are elided (eth/72 path), reconstruct
                // them from the held cells. If reconstruction is impossible (< 64
                // columns held), drop the tx non-fatally so the builder continues
                // with other transactions.
                let blobs_bundle = if stored_bundle.blobs.is_empty() {
                    match self.mempool.reconstruct_blobs_bundle(tx_hash)? {
                        Some(full) => {
                            // Cache the reconstructed bundle so future build ticks reuse it.
                            self.mempool.add_blobs_bundle(tx_hash, full.clone())?;
                            full
                        }
                        None => {
                            // Not enough cells to reconstruct; skip this tx non-fatally.
                            return Err(EvmError::Custom(format!(
                                "insufficient cells to reconstruct blobs for tx {tx_hash}"
                            ))
                            .into());
                        }
                    }
                } else {
                    stored_bundle
                };
                (blobs_bundle.blobs.len(), Some(blobs_bundle))
            }
            None if context.explicit_build => ((**head).blob_versioned_hashes().len(), None),
            None => {
                // No blob tx should enter the mempool without its blobs bundle so this is an internal error
                return Err(StoreError::Custom(format!(
                    "No blobs bundle found for blob tx {tx_hash}"
                ))
                .into());
            }
        };
        // A blob sidecar is validated against the fork only at mempool insertion; the fork being
        // built can differ (e.g. Osaka activated since). A pre-Osaka v0 sidecar (EIP-4844, one
        // proof per blob) is invalid at Osaka — EIP-7594 requires cell proofs (v1) and there is no
        // upgrade path — so including it would make getPayloadV5 emit a wrong-format
        // BlobsBundleV2. That mismatch is deterministic and permanent, so drop the tx from the
        // pool (like the frame-tx fork gates in `fill_transactions`) rather than skip-and-retry it
        // every block, where it would also block later nonces from the same sender. Dropping it
        // also stops other blob reads (P2P pooled-tx serving) from returning the stale sidecar;
        // the `engine_getBlobsV2/V3` read path is tracked separately (`ethrex-getblobs-v2-legacy-proof`).
        // The version/Osaka checks are structural (no KZG), so this needs no `c-kzg` feature.
        // (Explicit builds carry no sidecar, so `bundle` is `None` and this is a no-op.)
        if let Some(bundle) = &bundle
            && bundle.version == 0
            && context
                .chain_config()
                .is_osaka_activated(context.payload.header.timestamp)
        {
            self.remove_transaction_from_pool_for_parent_head(
                &tx_hash,
                context.payload.header.parent_hash,
                context.abort_token.as_ref(),
            )?;
            return Err(EvmError::Custom(format!(
                "dropping blob tx {tx_hash}: pre-Osaka (v0) blob sidecar is invalid post-Osaka"
            ))
            .into());
        }
        // Count already-included blobs via the accumulated header blob gas:
        // in mempool builds this equals the blobs-bundle length, but explicit
        // builds (`testing_buildBlockV1`, t8n) carry no sidecars, where the
        // bundle length would stay zero and never enforce the block cap.
        let included_blobs =
            context.payload.header.blob_gas_used.unwrap_or_default() / u64::from(GAS_PER_BLOB);
        if included_blobs as usize + blob_count > max_blob_number_per_block {
            return Err(ChainError::InvalidBlock(
                InvalidBlockError::ExceededMaxBlobGasPerBlock,
            ));
        };
        // Apply transaction
        let receipt = apply_plain_transaction(head, context)?;
        // Update context with blob data
        let prev_blob_gas = context.payload.header.blob_gas_used.unwrap_or_default();
        context.payload.header.blob_gas_used =
            Some(prev_blob_gas + (blob_count * GAS_PER_BLOB as usize) as u64);
        if let Some(blobs_bundle) = bundle {
            context.blobs_bundle += blobs_bundle;
        }
        Ok(receipt)
    }

    pub fn extract_requests(&self, context: &mut PayloadBuildContext) -> Result<(), EvmError> {
        if !context
            .chain_config()
            .is_prague_activated(context.payload.header.timestamp)
        {
            return Ok(());
        };

        let requests = context
            .vm
            .extract_requests(&context.receipts, &context.payload.header)?;

        context.requests = Some(requests.iter().map(|r| r.encode()).collect());

        Ok(())
    }

    pub fn finalize_payload(&self, context: &mut PayloadBuildContext) -> Result<(), ChainError> {
        self.finalize_payload_inner(context, false)
    }

    fn finalize_payload_inner(
        &self,
        context: &mut PayloadBuildContext,
        retain_encoded_transactions: bool,
    ) -> Result<(), ChainError> {
        let check_aborted = |abort_token: &Option<CancellationToken>| -> Result<(), ChainError> {
            if abort_token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(ChainError::Custom("Payload build aborted".to_string()));
            }
            Ok(())
        };
        // Take BAL from VM before getting state transitions (which clears state)
        check_aborted(&context.abort_token)?;
        let block_access_list = context.vm.take_bal();

        let account_updates = context.vm.get_state_transitions()?;
        check_aborted(&context.abort_token)?;

        let ret_acount_updates_list = self
            .storage
            .apply_account_updates_batch(context.parent_hash(), &account_updates)?
            .ok_or(ChainError::ParentStateNotFound)?;
        check_aborted(&context.abort_token)?;

        let state_root = ret_acount_updates_list.state_trie_hash;

        context.payload.header.state_root = state_root;
        if retain_encoded_transactions {
            let (transactions_root, encoded_transactions) = compute_transactions_root_and_encoded(
                &context.payload.body.transactions,
                &NativeCrypto,
            );
            context.payload.header.transactions_root = transactions_root;
            context.encoded_transactions =
                (!encoded_transactions.is_empty()).then(|| Arc::from(encoded_transactions));
        } else {
            context.payload.header.transactions_root =
                compute_transactions_root(&context.payload.body.transactions, &NativeCrypto);
            context.encoded_transactions = None;
        }
        check_aborted(&context.abort_token)?;
        context.payload.header.receipts_root =
            compute_receipts_root(&context.receipts, &NativeCrypto);
        check_aborted(&context.abort_token)?;
        context.payload.header.requests_hash = context
            .requests
            .as_ref()
            .map(|requests| compute_requests_hash(requests));
        let gas_used = context.gas_used();
        if context.is_amsterdam {
            debug!(
                "EIP-8037 block finalize: gas_used={gas_used} regular={} state={} txs={}",
                context.block_regular_gas_used,
                context.block_state_gas_used,
                context.payload.body.transactions.len(),
            );
        }
        context.payload.header.gas_used = gas_used;
        context.account_updates = account_updates;

        // Set BAL hash in block header (EIP-7928)
        context.payload.header.block_access_list_hash = block_access_list
            .as_ref()
            .map(|bal| bal.compute_hash(&NativeCrypto));
        context.block_access_list = block_access_list;
        check_aborted(&context.abort_token)?;

        // EIP-8079 (LStar+): compute and set burned_fees in block header.
        // Uses the same helper and identical inputs as the verification path
        // (backends/mod.rs compute_burned_fees) so production == verification.
        if context
            .chain_config()
            .is_lstar_activated(context.payload.header.timestamp)
        {
            let base_fee_per_gas = context.payload.header.base_fee_per_gas.unwrap_or(0);
            // Post-refund Σ gas_spent: last receipt's cumulative_gas_used (per EIP-8079).
            // Do NOT use header.gas_used — that is pre-refund for Amsterdam+ per EIP-7778.
            let gas_spent = context
                .receipts
                .last()
                .map(|r| r.cumulative_gas_used)
                .unwrap_or(0);
            let blob_base_fee: u64 = context.base_fee_per_blob_gas.try_into().unwrap_or(u64::MAX);
            let blob_gas_used = context.payload.header.blob_gas_used.unwrap_or(0);
            // RLP trailing-optional contiguity: slot_number and burned_fees are adjacent
            // positional optionals decoded greedily.  A block with slot_number=None but
            // burned_fees=Some would be mis-decoded (silent corruption).  At LStar both
            // must be Some.
            debug_assert!(
                context.payload.header.slot_number.is_some(),
                "LStar block sets burned_fees=Some so slot_number must be Some (RLP trailing-optional contiguity)"
            );
            context.payload.header.burned_fees = Some(compute_burned_fees(
                base_fee_per_gas,
                gas_spent,
                blob_base_fee,
                blob_gas_used,
            ));
        }

        let mut logs = vec![];
        for receipt in context.receipts.iter().cloned() {
            for log in receipt.logs {
                logs.push(log);
            }
        }

        context.payload.header.logs_bloom = bloom_from_logs(&logs, &NativeCrypto);
        Ok(())
    }
}

/// Returns true if `e` represents a transaction nonce mismatch.
///
/// The VM surfaces this as `TxValidationError::NonceMismatch` which gets
/// stringified through `EvmError::Transaction(String)` →
/// `ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(String))`.
/// There is no typed variant to match at the `ChainError` level, so we detect
/// it by the stable Display substring. Used to keep gapped-nonce frame txs
/// pooled instead of evicting them: a nonce gap is transient because the
/// `TransactionQueue` feeds the lowest pooled nonce without comparing to the
/// account nonce, so the tx becomes valid once earlier nonces are included.
fn is_nonce_mismatch(e: &ChainError) -> bool {
    e.to_string().contains("Nonce mismatch")
}

/// Whether a tx failed with an error that recurs at the same nonce for as long as
/// the active fork's rules hold — i.e. it is intrinsically invalid, not merely
/// mis-ordered.
///
/// "For as long as the fork's rules hold" is the honest bound, not "forever": a
/// fork can relax the very limit that failed. Amsterdam raises the initcode cap
/// (`AMSTERDAM_INIT_CODE_MAX_SIZE` vs `INIT_CODE_MAX_SIZE`), lowers the intrinsic
/// base cost, and removes the per-tx gas cap. A tx evicted just before such a fork
/// would have become includable just after. The window is one fork boundary and the
/// sender can resubmit, which is a better trade than starving that sender's queue on
/// every build until then. Covers the levm intrinsic-gas checks (gas limit
/// below the minimum intrinsic cost or below the EIP-7623 calldata floor) and
/// the EIP-3860/7954 initcode size cap. There is no typed variant at the
/// `ChainError` level, so it is detected by the stable Display substrings; the
/// `deterministic_invalid_detected_from_chain_error` test pins them through the
/// real conversion path so a reworded error breaks the test, not eviction.
///
/// Such a tx must be evicted rather than kept pooled: otherwise it re-occupies
/// its sender's queue head on every payload build and starves that sender's
/// other transactions (a payload-inclusion stall).
///
/// The matched set is deliberately narrow, and smaller than the abstract class of
/// "invalid given the tx bytes and sender" — most of that class cannot reach here,
/// because mempool admission (`Blockchain::validate_transaction`) already rejects
/// it. A tx whose priority fee exceeds its max fee per gas is refused there
/// (`TxTipAboveFeeCapError`), as is `nonce == u64::MAX` (`NonceTooLow`, in both the
/// existing-account and fresh-sender branches), the initcode cap, and — only while
/// Osaka is active and Amsterdam is not — the per-tx gas cap. Blob-tx structural
/// faults are caught by `BlobsBundle::validate`. So a variant being absent below
/// usually means it never makes it into the pool, not that it was overlooked.
///
/// `SenderNotEOA` is excluded on purpose for a different reason: an EIP-7702
/// delegation can be revoked, so that failure is transient, not permanent.
///
/// Note for anyone extending this: the substrings are load-bearing. They are
/// matched against `Display` output because the typed variant does not survive the
/// trip to `ChainError` — `impl From<VMError> for EvmError` collapses it into
/// `EvmError::Transaction(String)`. Reworded LEVM errors must therefore break the
/// pinning test rather than silently disable eviction, which is what that test is
/// for. Before adding an arm, check that EVERY site raising that variant is
/// deterministic: string matching cannot separate two producers of one variant, so
/// a variant raised from both a permanent and a transient condition is
/// unclassifiable here. Note that "every site" means both hooks — several of these
/// variants are raised from `l2_hook` as well as `default_hook`, and the count is
/// what matters, not the file. `TxValidationError::L1GasReservationTooLow` exists
/// for exactly that reason: the L2 hook's transient `l1_gas` shortfall would
/// otherwise be indistinguishable from `IntrinsicGasTooLow`.
pub fn is_deterministic_invalid(e: &ChainError) -> bool {
    let msg = e.to_string();
    // Every producer of `IntrinsicGasTooLow` is deterministic given the tx's bytes
    // and the active fork: `validate_min_gas_limit`'s `gas_limit < intrinsic` check,
    // its EIP-8037 `regular.max(floor) > TX_MAX_GAS_LIMIT` cap, and the equivalent
    // budget check in `VM::add_intrinsic_gas`. The L2 hook's transient `l1_gas`
    // shortfall raises `L1GasReservationTooLow` instead, so it does not reach here.
    msg.contains("gas limit lower than the minimum gas cost")
        || msg.contains("gas cost floor for calldata tokens")
        || msg.contains("Initcode size exceeded")
        // EIP-7825 / EIP-8037 per-tx gas cap. Three producers — `default_hook` plus
        // two in the L2 hook's fee-token path — and all three compare `gas_limit`
        // against a fork constant, so every one of them is deterministic.
        //
        // Admission rejects the cap too, but only at insertion and only while
        // `is_osaka_activated && !is_amsterdam_activated`, so this arm is
        // load-bearing in two ways. On L1: a tx admitted before Osaka survives in
        // the pool and then fails every build once Osaka is live. On L2: the hook
        // applies the cap from PRAGUE onward, ahead of admission's Osaka gate, so a
        // fee-token tx over the cap is admitted and then rejected on every build
        // with no fork boundary involved at all.
        || msg.contains("gas limit exceeds maximum")
}

/// Runs a plain (non blob) transaction, updates the gas count and returns the receipt
pub fn apply_plain_transaction(
    head: &HeadTransaction,
    context: &mut PayloadBuildContext,
) -> Result<Receipt, ChainError> {
    let cancel_cb = context
        .abort_token
        .clone()
        .map(|token| move || token.is_cancelled());
    let cancel_check = cancel_cb
        .as_ref()
        .map(|cb| cb as &(dyn Fn() -> bool + Sync));
    let (receipt, report) = context.vm.execute_tx_with_cancel(
        &head.tx,
        &context.payload.header,
        &mut context.cumulative_gas_spent,
        head.tx.sender(),
        cancel_check,
    )?;

    // EIP-8037 (Amsterdam+): track regular and state gas separately
    let tx_state_gas = report.state_gas_used;
    let tx_regular_gas = report.gas_used.saturating_sub(tx_state_gas);

    // Compute new totals before committing them
    let new_regular = context
        .block_regular_gas_used
        .saturating_add(tx_regular_gas);
    let new_state = context.block_state_gas_used.saturating_add(tx_state_gas);

    // EIP-8037 (Amsterdam+): post-execution block gas overflow check
    // Reject the transaction if adding it would cause max(regular, state) to exceed the gas limit
    if context.is_amsterdam && new_regular.max(new_state) > context.payload.header.gas_limit {
        // Rollback transaction state before returning error:
        // 1. Undo DB mutations (nonce, balance, storage, etc.)
        // 2. Revert cumulative gas counter inflation
        // This ensures the next transaction executes against clean state.
        context.vm.undo_last_tx()?;
        // `cumulative_gas_spent` was bumped inside `execute_tx` above; revert it
        // now that the tx is being rejected. Use `saturating_sub` as a defensive
        // guard — cumulative must always dominate this tx's contribution unless
        // some upstream bug leaks a stale value, in which case we'd rather clamp
        // to 0 than underflow the counter.
        debug_assert!(
            context.cumulative_gas_spent >= report.gas_spent,
            "cumulative_gas_spent underflow on tx rollback"
        );
        context.cumulative_gas_spent = context
            .cumulative_gas_spent
            .saturating_sub(report.gas_spent);

        return Err(EvmError::Custom(format!(
            "block gas limit exceeded (state gas overflow): \
             max({new_regular}, {new_state}) = {} > gas_limit {}",
            new_regular.max(new_state),
            context.payload.header.gas_limit
        ))
        .into());
    }

    // Commit the new totals
    context.block_regular_gas_used = new_regular;
    context.block_state_gas_used = new_state;

    if context.is_amsterdam {
        debug!(
            "EIP-8037 tx gas: regular={tx_regular_gas} state={tx_state_gas} gas_used={} gas_spent={} block_regular={} block_state={} block_max={}",
            report.gas_used,
            report.gas_spent,
            context.block_regular_gas_used,
            context.block_state_gas_used,
            context
                .block_regular_gas_used
                .max(context.block_state_gas_used),
        );
    }

    // Update remaining_gas for block gas limit checks.
    // EIP-8037 (Amsterdam+): remaining_gas reflects both regular and state gas dimensions.
    // For pre-tx heuristic checks, this ensures we reject txs when either dimension is full.
    if context.is_amsterdam {
        context.remaining_gas = context
            .payload
            .header
            .gas_limit
            .saturating_sub(new_regular.max(new_state));
    } else {
        context.remaining_gas = context.remaining_gas.saturating_sub(report.gas_used);
    }

    // Block value uses gas_spent (what the user actually pays) for tip calculation
    context.block_value += U256::from(report.gas_spent) * head.tip;
    Ok(receipt)
}

/// A struct representing suitable mempool transactions waiting to be included in a block
// TODO: Consider using VecDequeue instead of Vec
pub struct TransactionQueue {
    // The first transaction for each account along with its tip, sorted by highest tip
    heads: Vec<HeadTransaction>,
    // The remaining txs grouped by account and sorted by nonce
    txs: SeededHashMap<Address, Vec<MempoolTransaction>>,
    // Base Fee stored for tip calculations
    base_fee: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeadTransaction {
    pub tx: MempoolTransaction,
    pub tip: U256,
}

impl std::ops::Deref for HeadTransaction {
    type Target = Transaction;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

impl From<HeadTransaction> for Transaction {
    fn from(val: HeadTransaction) -> Self {
        val.tx.transaction().clone()
    }
}

impl TransactionQueue {
    /// Creates a new TransactionQueue from a set of transactions grouped by sender and sorted by nonce
    fn new(
        mut txs: SeededHashMap<Address, Vec<MempoolTransaction>>,
        base_fee: Option<u64>,
    ) -> Result<Self, ChainError> {
        let mut heads = Vec::with_capacity(100);
        for txs in txs.values_mut() {
            // Pull the first tx from each list and add it to the heads list
            // This should be a newly filtered tx list so we are guaranteed to have a first element
            let head_tx = txs.remove(0);
            heads.push(HeadTransaction {
                // We already ran this method when filtering the transactions from the mempool so it shouldn't fail
                tip: head_tx
                    .effective_gas_tip(base_fee)
                    .ok_or(ChainError::InvalidBlock(
                        InvalidBlockError::InvalidTransaction("Attempted to add an invalid transaction to the block. The transaction filter must have failed.".to_owned()),
                    ))?,
                tx: head_tx,
            });
        }
        // Sort heads by higest tip (and lowest timestamp if tip is equal)
        heads.sort();
        Ok(TransactionQueue {
            heads,
            txs,
            base_fee,
        })
    }

    /// Remove all transactions from the queue
    pub fn clear(&mut self) {
        self.heads.clear();
        self.txs.clear();
    }

    /// Returns true if there are no more transactions in the queue
    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    /// Returns the head transaction with the highest tip
    /// If there is more than one transaction with the highest tip, return the one with the lowest timestamp
    pub fn peek(&self) -> Option<HeadTransaction> {
        self.heads.first().cloned()
    }

    /// Removes current head transaction and all transactions from the given sender
    pub fn pop(&mut self) {
        if !self.is_empty() {
            let sender = self.heads.remove(0).tx.sender();
            self.txs.remove(&sender);
        }
    }

    /// Remove the top transaction
    /// Add a tx from the same sender to the head transactions
    pub fn shift(&mut self) -> Result<(), ChainError> {
        let tx = self.heads.remove(0);
        if let Some(txs) = self.txs.get_mut(&tx.tx.sender()) {
            // Fetch next head
            if !txs.is_empty() {
                let head_tx = txs.remove(0);
                let head = HeadTransaction {
                    // We already ran this method when filtering the transactions from the mempool so it shouldn't fail
                    tip: head_tx.effective_gas_tip(self.base_fee).ok_or(
                        ChainError::InvalidBlock(
                            InvalidBlockError::InvalidTransaction("Attempted to add an invalid transaction to the block. The transaction filter must have failed.".to_owned()),
                        ),
                    )?,
                    tx: head_tx,
                };
                // Insert head into heads list while maintaing order
                let index = match self.heads.binary_search(&head) {
                    Ok(index) => index, // Same ordering shouldn't be possible when adding timestamps
                    Err(index) => index,
                };
                self.heads.insert(index, head);
            }
        }
        Ok(())
    }
}

// Orders transactions by highest tip, if tip is equal, orders by lowest timestamp
impl Ord for HeadTransaction {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.tx_type(), other.tx_type()) {
            (TxType::Privileged, TxType::Privileged) => return self.nonce().cmp(&other.nonce()),
            (TxType::Privileged, _) => return Ordering::Less,
            (_, TxType::Privileged) => return Ordering::Greater,
            _ => (),
        };
        match other.tip.cmp(&self.tip) {
            Ordering::Equal => self.tx.time().cmp(&other.tx.time()),
            ordering => ordering,
        }
    }
}

impl PartialOrd for HeadTransaction {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Tests for EIP-8079 burned_fees production (LStar-gated) in finalize_payload.
#[cfg(test)]
mod burned_fees_payload_tests {
    use super::*;
    use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis};
    use ethrex_storage::EngineType;
    use ethrex_vm::compute_burned_fees;
    use std::path::Path;

    /// Load the execution-api genesis (has all Prague system contracts deployed) and
    /// override the chain config to add Amsterdam / LStar activation timestamps.
    fn load_genesis_with_forks(amsterdam: bool, lstar: bool) -> Genesis {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let mut genesis = Genesis::try_from(path).expect("Failed to load execution-api genesis");
        // Patch the fork timestamps.
        genesis.config.amsterdam_time = amsterdam.then_some(0);
        genesis.config.lstar_time = lstar.then_some(0);
        // Amsterdam/LStar require slot_number in the genesis header; set it here.
        if amsterdam || lstar {
            genesis.slot_number = Some(0);
        }
        genesis
    }

    /// Build one empty payload on top of genesis and return the produced block.
    /// `slot_number` must be `Some` when LStar is active (RLP contiguity invariant).
    async fn build_empty_payload(genesis: Genesis, slot_number: Option<u64>) -> Block {
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to create in-memory store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: 1,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let block_template =
            create_payload(&args, &store, Bytes::new()).expect("create_payload failed");
        blockchain
            .build_payload(block_template)
            .expect("build_payload failed")
            .payload
    }

    /// LStar block must have burned_fees = Some(compute_burned_fees(base_fee, gas_spent,
    /// blob_base_fee, blob_gas_used)) where gas_spent is post-refund (last receipt's
    /// cumulative_gas_used), matching the verification path.
    #[tokio::test]
    async fn lstar_block_produces_burned_fees() {
        let genesis = load_genesis_with_forks(true, true);
        let config = genesis.config;
        // slot_number=Some(1): required by the RLP trailing-optional contiguity invariant
        // when burned_fees is Some (LStar+).
        let block = build_empty_payload(genesis, Some(1)).await;
        let header = &block.header;

        // Compute expected using the same helper + same-basis inputs as finalize_payload.
        // Empty block: no receipts → gas_spent = 0; no blobs → blob_gas_used = 0.
        let blob_base_fee: u64 = calculate_base_fee_per_blob_gas(
            header.excess_blob_gas.unwrap_or(0),
            config
                .get_fork_blob_schedule(header.timestamp)
                .map(|s| s.base_fee_update_fraction)
                .unwrap_or(0),
        )
        .try_into()
        .unwrap_or(u64::MAX);

        let expected = compute_burned_fees(
            header.base_fee_per_gas.unwrap_or(0),
            0, // gas_spent = 0 (no transactions → no receipts)
            blob_base_fee,
            header.blob_gas_used.unwrap_or(0),
        );

        assert_eq!(
            header.burned_fees,
            Some(expected),
            "LStar: burned_fees must equal compute_burned_fees(base_fee={}, gas_spent=0, blob_base_fee={}, blob_gas_used={})",
            header.base_fee_per_gas.unwrap_or(0),
            blob_base_fee,
            header.blob_gas_used.unwrap_or(0),
        );
    }

    /// Pre-LStar (Amsterdam) blocks must leave burned_fees = None.
    #[tokio::test]
    async fn amsterdam_block_does_not_set_burned_fees() {
        let genesis = load_genesis_with_forks(true, false); // Amsterdam only, no LStar
        let block = build_empty_payload(genesis, None).await;
        assert_eq!(
            block.header.burned_fees, None,
            "Amsterdam (pre-LStar): burned_fees must be None"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_payload_emits_explicit_empty_withdrawals_post_shanghai() {
        // Regression: the L2 block producer passes `withdrawals: None`, which
        // `create_payload` used to leak into the body while the header still
        // committed to the empty withdrawals root — a block shape
        // `validate_block_body` rejects (and every reference client rejects).
        let mut store = ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory)
            .expect("in-memory store");
        store
            .set_chain_config(&ChainConfig {
                shanghai_time: Some(0),
                ..Default::default()
            })
            .await
            .expect("chain config");
        let parent = BlockHeader {
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let parent_hash = parent.hash();
        store
            .add_block_header(parent_hash, parent)
            .await
            .expect("parent header");

        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: 1,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: None,
            beacon_root: None,
            slot_number: None,
            version: 2,
            elasticity_multiplier: 2,
            gas_ceil: 30_000_000,
        };
        let block = create_payload(&args, &store, Bytes::new()).expect("payload");

        // The body must carry an explicit empty list matching the header's
        // empty root, and the produced block must pass body validation.
        assert_eq!(block.body.withdrawals, Some(vec![]));
        assert!(block.header.withdrawals_root.is_some());
        ethrex_common::types::validate_block_body(&block.header, &block.body, &NativeCrypto)
            .expect("produced block must pass validate_block_body");
    }

    #[test]
    fn nonce_mismatch_detected_from_chain_error() {
        // Build the ChainError through the REAL production conversion path so a
        // change to the TxValidationError/VMError Display strings breaks this
        // test instead of silently breaking `is_nonce_mismatch` (which keys off
        // the "Nonce mismatch" substring). Path:
        // TxValidationError::NonceMismatch -> VMError -> EvmError::Transaction
        // (via From, which stringifies) -> ChainError::InvalidBlock.
        use ethrex_levm::errors::{TxValidationError, VMError};
        let nonce_err: ChainError =
            EvmError::from(VMError::from(TxValidationError::NonceMismatch {
                expected: 5,
                actual: 7,
            }))
            .into();
        assert!(
            is_nonce_mismatch(&nonce_err),
            "is_nonce_mismatch must match the real NonceMismatch Display; got: {nonce_err}"
        );
        // A different validation error must NOT match, also via the real path.
        let other: ChainError =
            EvmError::from(VMError::from(TxValidationError::InsufficientAccountFunds)).into();
        assert!(
            !is_nonce_mismatch(&other),
            "is_nonce_mismatch must not match unrelated errors; got: {other}"
        );
    }

    #[test]
    fn deterministic_invalid_detected_from_chain_error() {
        // Pin `is_deterministic_invalid`'s Display substrings through the REAL
        // production conversion path (same rationale as the nonce-mismatch pin
        // test above): a reworded levm error must break this test, not silently
        // stop evicting doomed txs.
        use ethrex_levm::errors::{TxValidationError, VMError};
        let to_chain =
            |e: TxValidationError| -> ChainError { EvmError::from(VMError::from(e)).into() };

        // Intrinsically invalid at this nonce forever -> must be evicted.
        for (err, name) in [
            (TxValidationError::IntrinsicGasTooLow, "IntrinsicGasTooLow"),
            (
                TxValidationError::IntrinsicGasBelowFloorGasCost,
                "IntrinsicGasBelowFloorGasCost",
            ),
            (
                TxValidationError::InitcodeSizeExceeded {
                    max_size: 1,
                    actual_size: 2,
                },
                "InitcodeSizeExceeded",
            ),
            (
                TxValidationError::TxMaxGasLimitExceeded {
                    tx_hash: H256::zero(),
                    tx_gas_limit: 1,
                },
                "TxMaxGasLimitExceeded",
            ),
        ] {
            let e = to_chain(err);
            assert!(
                is_deterministic_invalid(&e),
                "is_deterministic_invalid must match {name}; got: {e}"
            );
        }

        // Transient failures (nonce gap, balance, fees) must NOT be evicted.
        for (err, name) in [
            (
                TxValidationError::NonceMismatch {
                    expected: 5,
                    actual: 7,
                },
                "NonceMismatch",
            ),
            (
                TxValidationError::InsufficientAccountFunds,
                "InsufficientAccountFunds",
            ),
            (
                TxValidationError::InsufficientMaxFeePerGas,
                "InsufficientMaxFeePerGas",
            ),
        ] {
            let e = to_chain(err);
            assert!(
                !is_deterministic_invalid(&e),
                "is_deterministic_invalid must NOT match transient {name}; got: {e}"
            );
        }
    }

    #[test]
    fn l1_gas_reservation_too_low_is_not_deterministic() {
        // The L2 hook's `reserve_l1_gas` rejects a tx whose gas limit cannot cover
        // the reserved `l1_gas`, which tracks the L1 fee config and the block's gas
        // price — so the same tx can succeed a block later. That failure MUST stay
        // pooled, which is why it has its own variant instead of reusing
        // `IntrinsicGasTooLow`. If the two are ever merged again, this test fails
        // and eviction stops silently dropping recoverable L2 txs.
        use ethrex_levm::errors::{TxValidationError, VMError};
        let to_chain =
            |e: TxValidationError| -> ChainError { EvmError::from(VMError::from(e)).into() };

        let transient = to_chain(TxValidationError::L1GasReservationTooLow);
        assert!(
            !is_deterministic_invalid(&transient),
            "L1GasReservationTooLow is transient (l1_gas varies per block) and must \
             NOT be evicted; got: {transient}"
        );

        // The distinction is only meaningful if the two stringify differently: a
        // reworded `L1GasReservationTooLow` that drifted into containing the
        // intrinsic-gas substring would start being evicted.
        let permanent = to_chain(TxValidationError::IntrinsicGasTooLow);
        assert!(
            is_deterministic_invalid(&permanent),
            "IntrinsicGasTooLow must still be evicted; got: {permanent}"
        );
        assert_ne!(
            transient.to_string(),
            permanent.to_string(),
            "L1GasReservationTooLow and IntrinsicGasTooLow must not share a Display \
             string, or the transient case becomes unclassifiable"
        );
    }

    #[tokio::test]
    async fn initiate_payload_build_for_superseded_generation_skips_and_preserves_registry() {
        use ethrex_storage::{EngineType, Store};

        let store = Store::new("", EngineType::InMemory).unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));

        let head_old = Block::new(
            BlockHeader {
                number: 1,
                timestamp: 10,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let head_new = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: head_old.hash(),
                timestamp: 20,
                ..Default::default()
            },
            BlockBody::default(),
        );
        store.add_block(head_old.clone()).await.unwrap();
        store.add_block(head_new.clone()).await.unwrap();
        store
            .forkchoice_update(
                vec![(1, head_old.hash()), (2, head_new.hash())],
                2,
                head_new.hash(),
                None,
                None,
            )
            .await
            .unwrap();

        let old_gen = blockchain
            .fcu_pool_maintenance_handle()
            .finish_commit(Some(head_old.hash()), None);
        let _new_gen = blockchain
            .fcu_pool_maintenance_handle()
            .finish_commit(Some(head_new.hash()), None);

        // Pre-populate the payload registry to `MAX_PAYLOADS` with completed payloads so any
        // accepted superseded build would evict entry `0`.
        {
            let mut payloads = blockchain.payloads.lock().await;
            for id in 0..MAX_PAYLOADS as u64 {
                payloads.push((
                    id,
                    PayloadOrTask::Payload(Arc::new(PayloadBuildResult {
                        payload: Block::default(),
                        block_value: U256::zero(),
                        blobs_bundle: BlobsBundle::default(),
                        requests: Vec::new(),
                        block_access_list: None,
                        account_updates: Vec::new(),
                        receipts: Vec::new(),
                        encoded_transactions: None,
                    })),
                ));
            }
        }

        let stale_template = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: head_old.hash(),
                timestamp: 12,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let started = Arc::clone(&blockchain)
            .initiate_payload_build_for_generation(stale_template, 999, old_gen)
            .await;
        assert!(
            !started,
            "superseded FCU generation must not start a payload build"
        );
        let payloads = blockchain.payloads.lock().await;
        assert_eq!(payloads.len(), MAX_PAYLOADS);
        assert!(
            payloads.iter().all(|(id, _)| *id != 999),
            "superseded FCU must not insert into payload registry or evict active entries"
        );
        assert_eq!(payloads[0].0, 0, "oldest active payload must stay intact");
    }

    #[tokio::test]
    async fn initiate_payload_build_waits_for_inflight_fcu_commit_outcome() {
        use ethrex_storage::{EngineType, Store};

        let store = Store::new("", EngineType::InMemory).unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));

        let head = Block::new(
            BlockHeader {
                number: 1,
                timestamp: 10,
                ..Default::default()
            },
            BlockBody::default(),
        );
        store.add_block(head.clone()).await.unwrap();
        store
            .forkchoice_update(vec![(1, head.hash())], 1, head.hash(), None, None)
            .await
            .unwrap();
        let active_gen = blockchain
            .fcu_pool_maintenance_handle()
            .finish_commit(Some(head.hash()), None);

        // Simulate a concurrent FCU commit in flight (`committing == true`) that ultimately rolls
        // back (`abort_commit()`). `initiate_payload_build_for_generation` must wait for the
        // outcome instead of reading uncommitted state, then succeed once the rollback completes.
        blockchain.fcu_pool_maintenance_handle().begin_commit();
        let bc_for_build = Arc::clone(&blockchain);
        let template = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: head.hash(),
                timestamp: 12,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let build_handle = tokio::spawn(async move {
            bc_for_build
                .initiate_payload_build_for_generation(template, 777, active_gen)
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            !build_handle.is_finished(),
            "payload registration must wait while an FCU commit is in flight"
        );
        blockchain.fcu_pool_maintenance_handle().abort_commit();
        let started = build_handle.await.unwrap();
        assert!(
            started,
            "still-current FCU must start its payload build after concurrent commit rolls back"
        );
    }

    #[tokio::test]
    async fn superseded_payload_builder_stops_rebuilding_and_retains_last_result() {
        use ethrex_storage::{EngineType, Store};

        let store = Store::new("", EngineType::InMemory).unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));

        let head_1 = Block::new(
            BlockHeader {
                number: 1,
                timestamp: 10,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let head_2 = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: head_1.hash(),
                timestamp: 20,
                ..Default::default()
            },
            BlockBody::default(),
        );
        store.add_block(head_1.clone()).await.unwrap();
        store.add_block(head_2.clone()).await.unwrap();
        store
            .forkchoice_update(vec![(1, head_1.hash())], 1, head_1.hash(), None, None)
            .await
            .unwrap();
        let gen_1 = blockchain
            .fcu_pool_maintenance_handle()
            .finish_commit(Some(head_1.hash()), None);

        let template = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: head_1.hash(),
                timestamp: 12,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let initial_res = PayloadBuildResult {
            payload: template.clone(),
            block_value: U256::from(42u64),
            blobs_bundle: BlobsBundle::default(),
            requests: Vec::new(),
            block_access_list: None,
            account_updates: Vec::new(),
            receipts: Vec::new(),
            encoded_transactions: None,
        };
        let cancel = CancellationToken::new();
        let abort = CancellationToken::new();
        let bc_for_loop = Arc::clone(&blockchain);
        let loop_handle = tokio::spawn(async move {
            bc_for_loop
                .rebuild_payload_until_done(
                    template,
                    cancel,
                    abort,
                    Instant::now(),
                    0,
                    initial_res,
                    Some(gen_1),
                )
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            !loop_handle.is_finished(),
            "active payload builder should remain waiting for mempool updates"
        );

        // Advance canonical head to `head_2` via a direct store-only `Store::forkchoice_update`
        // (without touching `FcuPoolMaintenance`, e.g. `debug_setHead`): the old builder must exit
        // immediately instead of waiting out the 12s slot, retaining its last completed result.
        store
            .forkchoice_update(vec![(2, head_2.hash())], 2, head_2.hash(), None, None)
            .await
            .unwrap();

        let retained = tokio::time::timeout(Duration::from_secs(2), loop_handle)
            .await
            .expect("superseded payload builder must stop rebuilding promptly")
            .unwrap()
            .expect("superseded builder must retain its completed payload result");
        assert_eq!(retained.block_value, U256::from(42u64));
    }
}
