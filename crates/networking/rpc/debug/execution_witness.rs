use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_common::types::{
    Block, BlockHash, BlockNumber, block_execution_witness::RpcExecutionWitness,
};
use ethrex_storage::{Store, WitnessPublisher, WitnessSlot};
use serde_json::{Value, value::RawValue};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::debug;

use crate::{
    RpcApiContext, RpcErr, RpcHandler,
    debug::execution_witness_by_hash::execute_from_a_validated_ancestor,
    eth::block::ensure_history_retained, response::RpcOutput, rpc::RawRpcHandler,
    types::block_identifier::BlockIdentifier,
};

/// Witness builds that may run at once. Each re-executes a block and replays its reads
/// against its parent's state, so a burst of requests for distinct blocks must not take
/// every core from block import.
const MAX_CONCURRENT_WITNESS_BUILDS: usize = 2;

static WITNESS_BUILD_PERMITS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_WITNESS_BUILDS)));

/// Witness builds that may wait for a permit at once; beyond them a request fails at once,
/// so a burst of requests for distinct blocks fails fast instead of queueing behind builds
/// without bound.
const MAX_WITNESS_BUILD_QUEUE: usize = 8;

/// How long a witness build waits for a permit before it fails.
const WITNESS_PERMIT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Witness builds waiting for a permit now.
static WITNESS_BUILDS_WAITING: AtomicUsize = AtomicUsize::new(0);

/// Most blocks one `debug_executionWitness` range may span. A range re-executes every block
/// and keeps the state it reads in memory until its witness is out.
const MAX_WITNESS_BLOCK_RANGE: u64 = 32;

/// How long a range's witness build may run. Past it, the build stops at its next block (or,
/// on EthrexDB, its next batch of proofs or account's storage replay), or before its witness
/// is encoded, and the request fails, freeing its permit.
const WITNESS_RANGE_BUILD_TIMEOUT: Duration = Duration::from_secs(120);

/// Sets its flag when dropped: dropped with a request's future, it tells the build the request
/// started, which runs on without it, that nobody waits for its witness.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Witness builds started, by store (its witness cache's address) and block, so a test counts
/// only its own builds while other tests build witnesses, even of the same block, in parallel.
#[cfg(test)]
static WITNESS_BUILDS_STARTED: LazyLock<
    std::sync::Mutex<std::collections::HashMap<(usize, BlockHash), usize>>,
> = LazyLock::new(Default::default);

#[cfg(test)]
fn witness_build_key(storage: &Store, hash: BlockHash) -> (usize, BlockHash) {
    (Arc::as_ptr(storage.witness_cache()) as usize, hash)
}

#[cfg(test)]
fn count_witness_build_started(key: (usize, BlockHash)) {
    *WITNESS_BUILDS_STARTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key)
        .or_default() += 1;
}

/// Witness builds of block `hash` started on `storage`'s witness cache.
#[cfg(test)]
pub(crate) fn witness_builds_started(storage: &Store, hash: BlockHash) -> usize {
    WITNESS_BUILDS_STARTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&witness_build_key(storage, hash))
        .copied()
        .unwrap_or(0)
}

pub struct ExecutionWitnessRequest {
    pub from: BlockIdentifier,
    pub to: Option<BlockIdentifier>,
}

impl RpcHandler for ExecutionWitnessRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The lower bound matters as much as the upper one: `params[0]` below
        // panics on an empty array, which drops the connection with no
        // JSON-RPC response at all instead of reporting a bad request.
        if params.is_empty() || params.len() > 2 {
            return Err(RpcErr::BadParams(format!(
                "Expected one or two params and {} were provided",
                params.len()
            )));
        }

        let from = BlockIdentifier::parse_param(&params[0], 0)?;
        let to = if let Some(param) = params.get(1) {
            Some(BlockIdentifier::parse_param(param, 1)?)
        } else {
            None
        };

        Ok(ExecutionWitnessRequest { from, to })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        output_into_value(self.handle_raw(&context).await?)
    }
}

impl RawRpcHandler for ExecutionWitnessRequest {
    /// The witness of one block named by number or as the latest, kept in memory, is
    /// answered without yielding when the block's canonical hash is cached (a hash that is
    /// not is read on a blocking thread). One such block whose witness is not kept is read,
    /// waited for or built in a boxed future, without resolving the block again; anything
    /// else is resolved first.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        if self.to.is_none()
            && let Some(number) = self.from.number_in_memory(&context.storage)
            && let Some(hash) = context.storage.get_canonical_block_hash(number).await?
        {
            if let Some(json) = context.storage.witness_cache().get(&hash) {
                return Ok(RpcOutput::Raw(json));
            }
            return Box::pin(block_witness_json(context, Some(number), hash))
                .await
                .map(RpcOutput::Raw);
        }
        Box::pin(self.serve(context)).await
    }
}

impl ExecutionWitnessRequest {
    async fn serve(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        self.serve_with_after_from_hook(context, std::future::ready(()))
            .await
    }

    async fn serve_with_after_from_hook(
        &self,
        context: &RpcApiContext,
        after_from_resolved: impl std::future::Future<Output = ()>,
    ) -> Result<RpcOutput, RpcErr> {
        let from_block_number = self
            .from
            .resolve_block_number(&context.storage)
            .await?
            .ok_or(RpcErr::Internal(
                "Failed to resolve block number".to_string(),
            ))?;
        after_from_resolved.await;
        // One block is the block `from` named when resolved: resolving a moving tag again
        // could name another block.
        let to_block_number = match &self.to {
            Some(to) => {
                to.resolve_block_number(&context.storage)
                    .await?
                    .ok_or(RpcErr::Internal(
                        "Failed to resolve block number".to_string(),
                    ))?
            }
            None => from_block_number,
        };

        if from_block_number > to_block_number {
            return Err(RpcErr::BadParams(
                "From block number is greater than To block number".to_string(),
            ));
        }
        if to_block_number - from_block_number >= MAX_WITNESS_BLOCK_RANGE {
            return Err(RpcErr::InvalidParams(format!(
                "query exceeds max block range {MAX_WITNESS_BLOCK_RANGE}"
            )));
        }

        if self.to.is_some() {
            debug!(
                "Requested execution witness from block: {from_block_number} to {to_block_number}",
            );
        } else {
            debug!("Requested execution witness for block: {from_block_number}",);
        }

        if from_block_number == to_block_number {
            let hash = context
                .storage
                .get_canonical_block_hash(from_block_number)
                .await?
                .ok_or(RpcErr::Internal("Could not get block header".to_string()))?;
            return block_witness_json(context, Some(from_block_number), hash)
                .await
                .map(RpcOutput::Raw);
        }

        // A multi-block range starting at genesis (0..=N, N >= 1) must still check retention at
        // block 1 because block 0 is exempt from EIP-4444 history pruning.
        ensure_history_retained(&context.storage, from_block_number.max(1)).await?;

        // A range replays each block on the state the previous one left, storing that state as
        // it goes (see `Blockchain::generate_witness_for_blocks`), off the async workers. Its
        // blocks are read there too, once a permit is held, so requests waiting for one hold
        // no blocks. The writes must not cross a deep reorg's layer-cache swap or the journal
        // edge it reads, so deep reorgs are held off (refusing while one is applied) until the
        // blocking task ends, even if this request is dropped. A dropped request, or one whose
        // build outlives `WITNESS_RANGE_BUILD_TIMEOUT`, stops the build at its next block, or
        // before its witness is encoded; the blocking task keeps the permit until it returns.
        let permit = build_permit().await?;
        let stop = Arc::new(AtomicBool::new(false));
        let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
        let deadline = Instant::now() + WITNESS_RANGE_BUILD_TIMEOUT;
        let storage = context.storage.clone();
        let blockchain = context.blockchain.clone();
        let deep_reorgs_held_off = blockchain.try_hold_off_deep_reorgs().ok_or_else(|| {
            RpcErr::Internal("A reorg is being applied; retry the request".to_string())
        })?;
        // The range is the last block's chain, so a reorg while it is read cannot mix forks.
        let to_hash = storage
            .get_canonical_block_hash(to_block_number)
            .await?
            .ok_or(RpcErr::Internal("Could not get block header".to_string()))?;
        let runtime = tokio::runtime::Handle::current();
        let json = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _deep_reorgs_held_off = deep_reorgs_held_off;
            let blocks = chain_ending_at(&storage, from_block_number, to_block_number, to_hash)?;
            let should_stop = || stop.load(Ordering::Relaxed) || Instant::now() >= deadline;
            let execution_witness = runtime
                .block_on(blockchain.generate_witness_for_blocks_until(&blocks, &should_stop))
                .map_err(|e| RpcErr::Internal(format!("Failed to build execution witness {e}")))?;
            // Encoding the witness walks every node of it: a request gone by now gets none.
            if should_stop() {
                return Err(RpcErr::Internal(
                    "Execution witness build stopped before it finished".to_string(),
                ));
            }
            let rpc_execution_witness =
                RpcExecutionWitness::try_from(execution_witness).map_err(|e| {
                    RpcErr::Internal(format!("Failed to create rpc execution witness {e}"))
                })?;
            Ok::<_, RpcErr>(Bytes::from(rpc_execution_witness.to_json_bytes()))
        })
        .await
        .map_err(|e| RpcErr::Internal(format!("Execution witness build failed: {e}")))??;
        Ok(RpcOutput::Raw(json))
    }
}

/// The blocks numbered `start..=end` on the chain ending at block `end_hash`, oldest first:
/// that block, then each parent by the hash its child names, every block checked to be the
/// number and hash its child expects. Reading them by number instead could mix two forks
/// when the canonical chain changes between reads.
fn chain_ending_at(
    storage: &Store,
    start: BlockNumber,
    end: BlockNumber,
    end_hash: BlockHash,
) -> Result<Vec<Block>, RpcErr> {
    let mut blocks = Vec::new();
    let mut number = end;
    let mut hash = end_hash;
    loop {
        let block = storage
            .get_block_by_hash_sync(hash)?
            .ok_or(RpcErr::Internal("Could not get block body".to_string()))?;
        if block.header.number != number || block.hash() != hash {
            return Err(RpcErr::Internal(format!(
                "Block {hash:#x} is not block {number} of the requested range"
            )));
        }
        let parent_hash = block.header.parent_hash;
        blocks.push(block);
        if number <= start {
            break;
        }
        number -= 1;
        hash = parent_hash;
    }
    blocks.reverse();
    Ok(blocks)
}

/// The serialized witness of block `hash`: the one kept in memory, the one being built (by
/// block import or by another request), or one this request reads from the database or
/// builds, which every request for the block meanwhile waits for. The block's `number` is
/// read from its header when not given, and only when the witness is not in memory.
pub(crate) async fn block_witness_json(
    context: &RpcApiContext,
    number: Option<BlockNumber>,
    hash: BlockHash,
) -> Result<Bytes, RpcErr> {
    // A build that ends without a witness (a precomputation dropped behind newer blocks, or
    // a request that failed) leaves its waiters to try again, once.
    for _ in 0..2 {
        match context.storage.witness_cache().slot(hash) {
            WitnessSlot::Ready(json) => return Ok(json),
            WitnessSlot::Pending(waiter) => {
                if let Some(json) = waiter.wait().await {
                    return Ok(json);
                }
            }
            WitnessSlot::Build(publisher) => {
                return read_or_build_witness(context, number, publisher).await;
            }
        }
    }
    Err(RpcErr::Internal(
        "Failed to build execution witness".to_string(),
    ))
}

/// Reads block `hash`'s witness from the database, or builds it.
///
/// A block named by number is canonical, so this node validated it. A block named by hash may
/// be one this node has no record of executing (a stored but unexecuted `ACCEPTED` stash, or
/// a side block whose in-memory validation record a restart dropped): building its witness
/// checks the computed state root against the header but none of the rest of block
/// validation, so its stored witness is not served, and it is first executed with full
/// validation, as `newPayload` would, together with any unrecorded ancestors. An invalid
/// block is refused.
async fn read_or_build_witness(
    context: &RpcApiContext,
    number: Option<BlockNumber>,
    publisher: WitnessPublisher,
) -> Result<Bytes, RpcErr> {
    let hash = publisher.block_hash();
    let storage = context.storage.clone();
    // Store reads, the header's included, run off the async workers.
    let (resolved_number, validated, persisted) = tokio::task::spawn_blocking(move || {
        let (number, validated) = match number {
            Some(number) => (number, true),
            None => {
                let header = storage
                    .get_block_header_by_hash(hash)?
                    .ok_or(RpcErr::Internal("Block not found".to_string()))?;
                let validated =
                    storage.is_block_validated(header.number, hash, header.state_root)?;
                (header.number, validated)
            }
        };
        let persisted = if validated {
            storage.read_persisted_witness_json(number, hash)?
        } else {
            None
        };
        Ok::<_, RpcErr>((number, validated, persisted))
    })
    .await
    .map_err(|e| RpcErr::Internal(format!("Execution witness read failed: {e}")))??;
    if let Some(json) = persisted {
        publisher.publish(json.clone());
        return Ok(json);
    }
    ensure_history_retained(&context.storage, resolved_number).await?;

    let mut permit = build_permit().await?;
    if !validated {
        permit = execute_with_full_validation(context, hash, permit).await?;
    }
    let blockchain = context.blockchain.clone();
    #[cfg(test)]
    let build_key = witness_build_key(&context.storage, hash);
    // The build owns the publisher, so it publishes for the requests waiting on it even if
    // this one goes away.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        #[cfg(test)]
        count_witness_build_started(build_key);
        let json = blockchain
            .build_block_witness_json(hash)
            .map_err(|e| RpcErr::Internal(format!("Failed to build execution witness {e}")))?;
        publisher.publish(json.clone());
        Ok(json)
    })
    .await
    .map_err(|e| RpcErr::Internal(format!("Execution witness build failed: {e}")))?
}

/// Executes block `hash` with full validation, after its unrecorded ancestors (see
/// [`execute_from_a_validated_ancestor`]). Executing stores the blocks' state, which must not
/// race applying a deep reorg: that swaps the layer cache, and a write landing across the swap
/// would clobber the overlay. So the work holds deep reorgs off (one being applied or waiting
/// makes this request fail, to be retried; one that starts meanwhile waits for it), and runs
/// on a task of its own that keeps the hold, and the build permit, until the writes are done,
/// even if this request is dropped. Returns the permit for the build.
async fn execute_with_full_validation(
    context: &RpcApiContext,
    hash: BlockHash,
    permit: OwnedSemaphorePermit,
) -> Result<OwnedSemaphorePermit, RpcErr> {
    let block = context
        .storage
        .get_block_by_hash(hash)
        .await?
        .ok_or(RpcErr::Internal("Block not found".to_string()))?;
    let task_context = context.clone();
    tokio::spawn(async move {
        let Some(_deep_reorgs_held_off) = task_context.blockchain.try_hold_off_deep_reorgs() else {
            return Err(RpcErr::Internal(
                "A reorg is being applied; retry the request".to_string(),
            ));
        };
        execute_from_a_validated_ancestor(&task_context, &block).await?;
        Ok(permit)
    })
    .await
    .map_err(|e| RpcErr::Internal(format!("Block execution task failed: {e}")))?
}

async fn build_permit() -> Result<OwnedSemaphorePermit, RpcErr> {
    acquire_build_permit(
        &WITNESS_BUILD_PERMITS,
        &WITNESS_BUILDS_WAITING,
        MAX_WITNESS_BUILD_QUEUE,
        WITNESS_PERMIT_WAIT_TIMEOUT,
    )
    .await
}

/// A permit of `permits`, at once when one is free. Otherwise the request waits for one, up
/// to `wait`, unless `max_waiting` requests counted in `waiting` already do, in which case
/// it fails at once.
async fn acquire_build_permit(
    permits: &Arc<Semaphore>,
    waiting: &AtomicUsize,
    max_waiting: usize,
    wait: Duration,
) -> Result<OwnedSemaphorePermit, RpcErr> {
    if let Ok(permit) = Arc::clone(permits).try_acquire_owned() {
        return Ok(permit);
    }
    let _waiting = WaitingForPermit::enter(waiting, max_waiting).ok_or_else(|| {
        RpcErr::LimitExceeded("too many execution witness builds waiting, retry later".to_string())
    })?;
    match tokio::time::timeout(wait, Arc::clone(permits).acquire_owned()).await {
        Ok(permit) => permit.map_err(|e| RpcErr::Internal(e.to_string())),
        Err(_) => Err(RpcErr::LimitExceeded(
            "timed out waiting for an execution witness build, retry later".to_string(),
        )),
    }
}

/// A request counted among those waiting for a witness build permit, for as long as it
/// lives.
struct WaitingForPermit<'a>(&'a AtomicUsize);

impl<'a> WaitingForPermit<'a> {
    /// Counts a request in `waiting`, unless `max_waiting` already are.
    fn enter(waiting: &'a AtomicUsize, max_waiting: usize) -> Option<Self> {
        waiting
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count < max_waiting).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(waiting))
    }
}

impl Drop for WaitingForPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The result of a raw handler as a JSON tree, for callers of [`RpcHandler::handle`].
pub(crate) fn output_into_value(output: RpcOutput) -> Result<Value, RpcErr> {
    match output {
        RpcOutput::Value(value) => Ok(value),
        RpcOutput::Raw(json) => serde_json::from_slice(&json)
            .map_err(|e| RpcErr::Internal(format!("Failed to parse execution witness: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest;
    use crate::test_utils::{TestContext, default_context_with_storage, raw_params};
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::types::{
        Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
    };
    use ethrex_common::{H160, H256};
    use ethrex_storage::{EngineType, Store};
    use serde_json::json;
    use std::sync::atomic::Ordering;

    /// A range request dropped while its witness is built SHALL tell the build to stop: the
    /// guard it holds sets the flag the build asks when the request's future is dropped.
    #[tokio::test]
    async fn a_dropped_range_request_tells_its_build_to_stop() {
        let stop = Arc::new(AtomicBool::new(false));
        let request = {
            let stop = Arc::clone(&stop);
            async move {
                let _stop_on_drop = StopOnDrop(stop);
                std::future::pending::<()>().await
            }
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(10), request)
                .await
                .is_err()
        );
        assert!(stop.load(Ordering::Relaxed));
    }

    /// A context whose store holds `count` blocks built and imported on the execution-api
    /// genesis, each made canonical, with no witness precomputed.
    async fn context_with_imported_blocks(count: usize) -> (TestContext, Vec<Block>) {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        context_with_imported_blocks_in(store, count).await
    }

    /// [`context_with_imported_blocks`] on `store`.
    async fn context_with_imported_blocks_in(
        mut store: Store,
        count: usize,
    ) -> (TestContext, Vec<Block>) {
        let genesis: Genesis = serde_json::from_str(include_str!(
            "../../../../fixtures/genesis/execution-api.json"
        ))
        .expect("genesis");
        store
            .add_initial_state(genesis)
            .await
            .expect("genesis state");
        let context = default_context_with_storage(store.clone()).await;
        let mut parent = store
            .get_block_header(0)
            .expect("genesis header read")
            .expect("genesis header stored");
        let mut blocks = Vec::new();
        for _ in 0..count {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: H160::zero(),
                random: H256::zero(),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::zero()),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &store, bytes::Bytes::new()).expect("template");
            let block = context
                .blockchain
                .build_payload(template)
                .expect("payload")
                .payload;
            context
                .blockchain
                .add_block_pipeline(block.clone(), None)
                .expect("import");
            store
                .forkchoice_update(vec![], block.header.number, block.hash(), None, None)
                .await
                .expect("forkchoice");
            parent = block.header.clone();
            blocks.push(block);
        }
        (context, blocks)
    }

    /// A range's blocks SHALL be read along its last block's parent hashes, whatever the
    /// canonical chain holds at each height, and a block that is not the number or hash its
    /// child expects SHALL fail the range: a reorg between reads cannot mix two forks.
    #[tokio::test]
    async fn a_range_is_read_along_its_last_blocks_chain() {
        let (context, canonical) = context_with_imported_blocks(2).await;
        let storage = &context.storage;
        let genesis = storage
            .get_block_header(0)
            .expect("genesis header read")
            .expect("genesis header stored");
        let child_of = |parent: &BlockHeader, number: BlockNumber, salt: u8| {
            Block::new(
                BlockHeader {
                    parent_hash: parent.hash(),
                    number,
                    timestamp: parent.timestamp + 12,
                    extra_data: Bytes::from(vec![salt]),
                    ..Default::default()
                },
                Default::default(),
            )
        };
        let fork_1 = child_of(&genesis, 1, 0xf1);
        let fork_2 = child_of(&fork_1.header, 2, 0xf2);
        // Claims to be block 3 but sits on block 1.
        let misnumbered = child_of(&fork_1.header, 3, 0xf3);
        let mut orphan_header = child_of(&fork_1.header, 2, 0xf4).header;
        orphan_header.parent_hash = H256::repeat_byte(0x99);
        let _ = orphan_header.hash.take();
        let orphan = Block::new(orphan_header, Default::default());
        for block in [&fork_1, &fork_2, &misnumbered, &orphan] {
            storage
                .add_block(block.clone())
                .await
                .expect("block stored");
        }
        assert_eq!(
            storage
                .get_canonical_block_hash(1)
                .await
                .expect("canonical read"),
            Some(canonical[0].hash()),
            "the fork is not canonical"
        );

        let hashes = |blocks: Vec<Block>| blocks.iter().map(Block::hash).collect::<Vec<_>>();
        assert_eq!(
            hashes(chain_ending_at(storage, 1, 2, fork_2.hash()).expect("fork range")),
            [fork_1.hash(), fork_2.hash()]
        );
        assert_eq!(
            hashes(chain_ending_at(storage, 0, 2, canonical[1].hash()).expect("canonical range")),
            [genesis.hash(), canonical[0].hash(), canonical[1].hash()]
        );
        assert!(chain_ending_at(storage, 1, 3, misnumbered.hash()).is_err());
        assert!(chain_ending_at(storage, 1, 2, orphan.hash()).is_err());
        assert!(chain_ending_at(storage, 1, 2, H256::repeat_byte(0x77)).is_err());
    }

    fn raw(output: RpcOutput) -> Bytes {
        match output {
            RpcOutput::Raw(json) => json,
            RpcOutput::Value(_) => panic!("a witness is answered as raw JSON"),
        }
    }

    /// Requests for a witness wait for the build in flight, whoever started it, instead of
    /// building it again; concurrent requests for one block, by number and by hash, share a
    /// single build; and the witness they get is the re-execution reference's, raw or as a
    /// JSON tree.
    #[tokio::test]
    async fn witness_requests_share_one_build_and_wait_for_the_build_in_flight() {
        let (context, blocks) = context_with_imported_blocks(2).await;
        assert_witness_requests_share_one_build(context, blocks).await;
    }

    /// The same on EthrexDB, whose witnesses are built from proofs of the parent state and
    /// written straight as JSON: still the bytes of the re-execution reference's.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn on_ethrexdb_witness_requests_share_one_build_and_wait_for_the_build_in_flight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open ethrexdb store");
        assert!(store.is_inline_merkle_v2());
        let (context, blocks) = context_with_imported_blocks_in(store, 2).await;
        assert_witness_requests_share_one_build(context, blocks).await;
    }

    async fn assert_witness_requests_share_one_build(context: TestContext, blocks: Vec<Block>) {
        let builds = |block: &Block| witness_builds_started(&context.storage, block.hash());

        // Block 1's witness is being built elsewhere, as a block import builds it.
        let builds_before = builds(&blocks[0]);
        let publisher = context
            .storage
            .witness_cache()
            .begin(blocks[0].hash())
            .expect("nothing kept or in flight");
        let waiting = tokio::spawn({
            let context = (*context).clone();
            async move {
                ExecutionWitnessRequest {
                    from: BlockIdentifier::Number(1),
                    to: None,
                }
                .handle_raw(&context)
                .await
            }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished(), "the request waits for the build");
        let published =
            Bytes::from_static(b"{\"state\":[],\"keys\":[],\"codes\":[],\"headers\":[]}");
        publisher.publish(published.clone());
        assert_eq!(
            raw(waiting.await.expect("join").expect("witness")),
            published
        );
        assert_eq!(
            builds(&blocks[0]),
            builds_before,
            "the request built nothing itself"
        );

        // Block 2's witness is neither kept nor in flight: one request builds it, the rest wait.
        let builds_before = builds(&blocks[1]);
        let block_hash = blocks[1].hash();
        let requests: Vec<_> = (0..8)
            .map(|index| {
                let context = (*context).clone();
                tokio::spawn(async move {
                    if index % 2 == 0 {
                        ExecutionWitnessRequest {
                            from: BlockIdentifier::Number(2),
                            to: None,
                        }
                        .handle_raw(&context)
                        .await
                    } else {
                        ExecutionWitnessByBlockHashRequest { block_hash }
                            .handle_raw(&context)
                            .await
                    }
                })
            })
            .collect();
        let mut answers = Vec::new();
        for request in requests {
            answers.push(raw(request.await.expect("join").expect("witness")));
        }
        assert_eq!(
            builds(&blocks[1]) - builds_before,
            1,
            "one build serves every request"
        );
        let reference = serde_json::to_vec(
            &RpcExecutionWitness::try_from(
                context
                    .blockchain
                    .generate_witness_for_blocks(&blocks[1..2])
                    .await
                    .expect("reference witness"),
            )
            .expect("reference rpc witness"),
        )
        .expect("serialize");
        assert!(answers.iter().all(|answer| *answer == reference));

        // Kept in memory now, it is answered as the same JSON tree without another build.
        let value = ExecutionWitnessRequest {
            from: BlockIdentifier::Number(2),
            to: None,
        }
        .handle((*context).clone())
        .await
        .expect("witness");
        let expected: Value = serde_json::from_slice(&reference).expect("reference json");
        assert_eq!(value, expected);
        assert_eq!(builds(&blocks[1]) - builds_before, 1);
    }

    /// A range spanning more than [`MAX_WITNESS_BLOCK_RANGE`] blocks SHALL be rejected
    /// before any of its blocks is read; one spanning exactly that many is not.
    #[tokio::test]
    async fn witness_ranges_over_the_limit_are_rejected_before_reading_blocks() {
        // Only blocks 0 and 1 are stored, so reading block 2 fails.
        let (context, _blocks) = context_with_imported_blocks(1).await;
        let range = |to: u64| ExecutionWitnessRequest {
            from: BlockIdentifier::Number(0),
            to: Some(BlockIdentifier::Number(to)),
        };
        match range(MAX_WITNESS_BLOCK_RANGE).handle_raw(&context).await {
            Err(RpcErr::InvalidParams(message)) => {
                assert_eq!(message, "query exceeds max block range 32")
            }
            Err(other) => panic!("expected the range limit, got {other:?}"),
            Ok(_) => panic!("expected the range limit"),
        }
        match range(MAX_WITNESS_BLOCK_RANGE - 1)
            .handle_raw(&context)
            .await
        {
            Err(RpcErr::Internal(message)) => assert_eq!(message, "Could not get block header"),
            Err(other) => panic!("expected a missing block, got {other:?}"),
            Ok(_) => panic!("expected a missing block"),
        }
    }

    /// A request for one block named by a tag SHALL resolve the tag once: a tag that names a
    /// lower block while the request runs cannot turn the request into a range ending below
    /// its start.
    #[tokio::test]
    async fn a_one_block_request_resolves_its_tag_once() {
        let (context, blocks) = context_with_imported_blocks(2).await;
        // Both blocks' witnesses are kept with distinct payloads, so the request builds none
        // and we also verify which block's witness is returned.
        let kept_1 =
            Bytes::from_static(b"{\"state\":[\"0x01\"],\"keys\":[],\"codes\":[],\"headers\":[]}");
        let kept_2 =
            Bytes::from_static(b"{\"state\":[\"0x02\"],\"keys\":[],\"codes\":[],\"headers\":[]}");
        context
            .storage
            .witness_cache()
            .begin(blocks[0].hash())
            .expect("nothing kept or in flight")
            .publish(kept_1.clone());
        context
            .storage
            .witness_cache()
            .begin(blocks[1].hash())
            .expect("nothing kept or in flight")
            .publish(kept_2.clone());
        let request = ExecutionWitnessRequest {
            from: BlockIdentifier::Tag(crate::types::block_identifier::BlockTag::Pending),
            to: None,
        };
        // With no pending block stored, `pending` resolves to the latest block (block 2).
        // Deterministically move `pending` down to block 1 right after `from` resolves so any
        // regression that resolves `pending` a second time for `to` turns the request into
        // `from = 2 > to = 1` instead of returning block 2's witness.
        let storage = context.storage.clone();
        match request
            .serve_with_after_from_hook(&context, async move {
                storage
                    .update_pending_block_number(1)
                    .await
                    .expect("pending block number");
            })
            .await
        {
            Ok(output) => assert_eq!(raw(output), kept_2),
            Err(error) => panic!("expected block 2's witness, got {error:?}"),
        }
        // Subsequent end-to-end `handle_raw` now resolves `pending` to block 1.
        match request.handle_raw(&context).await {
            Ok(output) => assert_eq!(raw(output), kept_1),
            Err(error) => panic!("expected block 1's witness, got {error:?}"),
        }
    }

    /// A build SHALL get a free permit at once, wait for a busy one only while fewer than
    /// the queue's bound wait, and fail once its wait runs out.
    #[tokio::test]
    async fn witness_build_permits_queue_few_waiters_for_a_bounded_time() {
        static WAITING: AtomicUsize = AtomicUsize::new(0);
        let permits = Arc::new(Semaphore::new(1));
        let acquire = |wait: Duration| {
            let permits = permits.clone();
            async move { acquire_build_permit(&permits, &WAITING, 1, wait).await }
        };
        let held = acquire(Duration::from_secs(10))
            .await
            .expect("a free permit");

        let waiter = tokio::spawn(acquire(Duration::from_secs(10)));
        while WAITING.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        match acquire(Duration::from_secs(10)).await {
            Err(RpcErr::LimitExceeded(message)) => assert!(message.contains("too many")),
            Err(other) => panic!("expected the queue bound, got {other:?}"),
            Ok(_) => panic!("expected the queue bound"),
        }
        drop(held);
        let held = waiter
            .await
            .unwrap()
            .expect("the waiter gets the freed permit");
        assert_eq!(WAITING.load(Ordering::SeqCst), 0);

        match acquire(Duration::from_millis(50)).await {
            Err(RpcErr::LimitExceeded(message)) => assert!(message.contains("timed out")),
            Err(other) => panic!("expected the wait to run out, got {other:?}"),
            Ok(_) => panic!("expected the wait to run out"),
        }
        assert_eq!(WAITING.load(Ordering::SeqCst), 0);
        drop(held);
    }

    /// `debug_executionWitness` with `params: []` used to index `params[0]` past
    /// the end of an empty vector. The panic unwound through the connection task,
    /// so the caller got a dropped connection and no JSON-RPC response at all.
    #[test]
    fn empty_params_are_rejected_instead_of_panicking() {
        let err = ExecutionWitnessRequest::parse(&Some(vec![]))
            .err()
            .expect("empty params must not parse");
        assert!(
            matches!(err, RpcErr::BadParams(_)),
            "expected BadParams, got {err:?}"
        );
    }

    #[test]
    fn missing_params_are_rejected() {
        let err = ExecutionWitnessRequest::parse(&None)
            .err()
            .expect("absent params must not parse");
        assert!(
            matches!(err, RpcErr::BadParams(_)),
            "expected BadParams, got {err:?}"
        );
    }

    #[test]
    fn one_or_two_block_identifiers_parse() {
        let single = ExecutionWitnessRequest::parse(&raw_params(&Some(vec![json!("latest")])))
            .expect("a single block identifier is a valid request");
        assert!(single.to.is_none());

        let range =
            ExecutionWitnessRequest::parse(&raw_params(&Some(vec![json!("0x1"), json!("0x2")])))
                .expect("a block range is a valid request");
        assert!(range.to.is_some());
    }

    #[test]
    fn more_than_two_params_are_rejected() {
        let err = ExecutionWitnessRequest::parse(&raw_params(&Some(vec![
            json!("0x1"),
            json!("0x2"),
            json!("0x3"),
        ])))
        .err()
        .expect("three params must not parse");
        assert!(
            matches!(err, RpcErr::BadParams(_)),
            "expected BadParams, got {err:?}"
        );
    }
}
