use std::collections::BTreeMap;

use ethrex_blockchain::Blockchain;
use ethrex_common::H32;
use ethrex_common::H160;
use ethrex_common::serde_utils;
use ethrex_common::types::BlockHeader;
use ethrex_common::types::ChainConfig;
use ethrex_common::types::Fork;
use ethrex_common::types::ForkBlobSchedule;
use ethrex_common::types::ForkId;
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_storage::Store;
use ethrex_vm::{
    EXECUTE, PRECOMPILES,
    backends::VMType,
    is_precompile,
    system_contracts::{DEPOSIT_CONTRACT_ADDRESS, system_contracts_for_fork},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    response::{HexQuantity, RpcOutput},
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler, TypedRpcHandler},
    utils::RpcErr,
};

pub struct ChainId;
impl RpcHandler for ChainId {
    fn parse(_params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(Self {})
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let chain_id = self.handle_typed(&context).await?;
        Ok(Value::String(format!("{:#x}", chain_id.0)))
    }
}

impl TypedRpcHandler for ChainId {
    type Output = HexQuantity;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<HexQuantity, RpcErr> {
        debug!("Requested chain id");
        Ok(HexQuantity(context.storage.chain_config_ref().chain_id))
    }
}

pub struct Syncing;

/// How many blocks the executed head may trail the forkchoice target while still
/// being reported as synced. A node following head sits within a block or two of the
/// forkchoice head, so this absorbs normal per-slot lag and brief batch imports
/// without flapping, while a genuine fall-behind (hundreds of blocks) is reported as
/// syncing even though the `is_synced()` latch is still set.
pub(crate) const SYNCED_HEAD_TOLERANCE: u64 = 8;

/// How far the executed head may trail before a node already reported as synced
/// is reported as syncing again. Wider than [`SYNCED_HEAD_TOLERANCE`] so the
/// `syncing` subscription does not flap for a node lagging by about that much.
/// A new subscriber gets the status for the feed's current band, so with 9 to 32
/// blocks of lag it can be told `false` while `eth_syncing` reports syncing.
pub(crate) const SYNCING_HEAD_TOLERANCE: u64 = 32;

/// A syncing node's progress, as block numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncProgress {
    pub starting_block: u64,
    pub current_block: u64,
    pub highest_block: u64,
}

/// What `eth_syncing` and the `syncing` subscription report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    Synced,
    Syncing(SyncProgress),
}

/// Serializes as `eth_syncing`'s result, the same text as [`SyncStatus::to_rpc_value`]
/// (its object keys sorted, as a `Value` writes them).
impl Serialize for SyncStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Self::Synced => serializer.serialize_bool(false),
            Self::Syncing(progress) => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("currentBlock", &HexQuantity(progress.current_block))?;
                map.serialize_entry("highestBlock", &HexQuantity(progress.highest_block))?;
                map.serialize_entry("startingBlock", &HexQuantity(progress.starting_block))?;
                map.end()
            }
        }
    }
}

impl SyncStatus {
    /// `eth_syncing`'s result: `false`, or `{startingBlock, currentBlock, highestBlock}`.
    pub fn to_rpc_value(self) -> Value {
        match self {
            Self::Synced => Value::Bool(false),
            Self::Syncing(progress) => serde_json::json!({
                "startingBlock": format!("{:#x}", progress.starting_block),
                "currentBlock": format!("{:#x}", progress.current_block),
                "highestBlock": format!("{:#x}", progress.highest_block),
            }),
        }
    }

    /// A `syncing` subscription's result, in reth's format: `eth_syncing`'s
    /// with `syncing: true` added to the object.
    pub fn to_subscription_value(self) -> Value {
        let mut value = self.to_rpc_value();
        if let Value::Object(fields) = &mut value {
            fields.insert("syncing".to_string(), Value::Bool(true));
        }
        value
    }
}

impl RpcHandler for Syncing {
    /// Ref: https://ethereum.org/en/developers/docs/apis/json-rpc/#eth_syncing
    fn parse(_params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(Self {})
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        Ok(self.handle_typed(&context).await?.to_rpc_value())
    }
}

impl TypedRpcHandler for Syncing {
    type Output = SyncStatus;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<SyncStatus, RpcErr> {
        let Some(syncer) = &context.syncer else {
            return Err(RpcErr::Internal(
                "Syncing status requested but syncer is not initialized".to_string(),
            ));
        };
        eth_syncing_status(&context.storage, &context.blockchain, syncer).await
    }
}

impl RawRpcHandler for Syncing {
    /// [`TypedRpcHandler::handle_typed`]'s status serialized: a synced node's `false` is
    /// answered with static bytes, serializing nothing.
    ///
    /// While the last answer was synced and nothing it depends on changed since (see
    /// [`Store::is_known_synced`]), it is answered with one atomic load before any await,
    /// with no lock taken and no reference count touched; any other is answered by
    /// [`eth_syncing_status`] in a boxed future, so the common answer allocates nothing.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let Some(syncer) = &context.syncer else {
            return Err(RpcErr::Internal(
                "Syncing status requested but syncer is not initialized".to_string(),
            ));
        };
        if context.storage.is_known_synced() {
            return Ok(RpcOutput::Raw(bytes::Bytes::from_static(b"false")));
        }
        Box::pin(async move {
            match eth_syncing_status(&context.storage, &context.blockchain, syncer).await? {
                SyncStatus::Synced => Ok(RpcOutput::Raw(bytes::Bytes::from_static(b"false"))),
                syncing => RpcOutput::serialize(&syncing),
            }
        })
        .await
    }
}

/// `eth_syncing`'s status. A synced answer computed from inputs that only change with
/// notice (see [`sync_status_settled`]) is remembered in the store until one of them
/// changes, and answered from there meanwhile.
async fn eth_syncing_status(
    storage: &Store,
    blockchain: &Blockchain,
    syncer: &SyncManager,
) -> Result<SyncStatus, RpcErr> {
    if storage.is_known_synced() {
        return Ok(SyncStatus::Synced);
    }
    // Taken before any input is read: a change after this makes the answer below stale,
    // and the store then refuses to remember it.
    let epoch = storage.sync_inputs_epoch();
    let (status, settled) =
        sync_status_settled(storage, blockchain, syncer, SYNCED_HEAD_TOLERANCE).await?;
    if settled {
        storage.remember_synced(epoch);
    }
    Ok(status)
}

/// The node counts as synced while its executed head trails the forkchoice
/// target by at most `head_tolerance` blocks.
pub(crate) async fn sync_status(
    storage: &Store,
    blockchain: &Blockchain,
    syncer: &SyncManager,
    head_tolerance: u64,
) -> Result<SyncStatus, RpcErr> {
    sync_status_settled(storage, blockchain, syncer, head_tolerance)
        .await
        .map(|(status, _)| status)
}

/// [`sync_status`], and whether its answer is synced and stays so until the canonical
/// head, its state's check on disk, the forkchoice target or the synced latch changes:
/// each of those notifies the store (see [`Store::forget_synced`]), which is what lets the
/// answer be remembered. A synced answer that read anything else is not settled: the
/// executed head the sync cycle records, used while the head's state is not on disk, and
/// a forkchoice target whose block is not known yet, which may arrive later with a number
/// far ahead of the head.
async fn sync_status_settled(
    storage: &Store,
    blockchain: &Blockchain,
    syncer: &SyncManager,
    head_tolerance: u64,
) -> Result<(SyncStatus, bool), RpcErr> {
    let latest = storage.try_get_latest_block_header()?;
    let canonical_head = latest.number;
    let head_hash = syncer.get_last_fcu_head();
    let at_forkchoice_head = latest.hash() == head_hash;
    let head_state_on_disk = storage.has_state_root_memoized(latest.state_root)?;

    // A node following the chain is polled at its head over and over: the forkchoice
    // target is the canonical head and its state is on disk, so every input is in memory
    // and the answer is the one the general path below would reach.
    if blockchain.is_synced() && at_forkchoice_head && head_state_on_disk {
        return Ok((SyncStatus::Synced, true));
    }

    // `current_block` must reflect the executed/state head, not the canonical
    // pointer. An FCU can canonicalize blocks before their state is computed
    // (full-sync wedge), and snap may not have healed up to the head, so the
    // canonical head can be stateless. Reporting it would make the node look
    // near-synced while it has no state up to the tip. Use the canonical head
    // only when its post-state is on disk; otherwise report the executed head
    // recorded by the sync cycle.
    let current_block = if head_state_on_disk {
        canonical_head
    } else {
        syncer
            .diagnostics()
            .read()
            .await
            .executed_head
            .min(canonical_head)
    };

    // `head_hash` is the head *hash* from the last forkchoiceUpdated. Resolve it
    // to a block number (the consensus-provided sync target). If the header isn't
    // canonical yet it may still be a pending block whose number we can read; only
    // when neither is available (e.g. mid snap-sync, target not downloaded) fall
    // back to the canonical head instead of reporting garbage.
    //
    // A known target's number never changes, as its hash commits to it; the zero hash,
    // before the first target, names no block. Any other unknown target may become known.
    let (highest_block, target_settled) = if at_forkchoice_head {
        (canonical_head, true)
    } else {
        match storage.get_block_number(head_hash).await? {
            Some(number) => (number, true),
            None => match storage.get_pending_block(head_hash).await? {
                Some(block) => (block.header.number, true),
                None => (canonical_head, head_hash.is_zero()),
            },
        }
    };

    // `is_synced()` is a latch: it flips true on the first successful FCU and is
    // never reset on L1 (`set_not_synced` has no L1 caller), so it does not reflect
    // a node that synced once and later fell behind its consensus client. Trusting
    // it alone makes `eth_syncing` report `false` for a wedged/lagging node. Treat
    // the node as synced only if the latch is set AND the executed head has reached
    // (within a small following tolerance) the forkchoice target.
    let synced = blockchain.is_synced() && current_block + head_tolerance >= highest_block;

    if synced {
        return Ok((SyncStatus::Synced, head_state_on_disk && target_settled));
    }

    let progress = SyncStatus::Syncing(SyncProgress {
        // `starting_block` reuses `earliest_block_number` as a proxy. Note
        // this is the backfill frontier on a node with `--history.chain`
        // enabled, so it descends as historical backfill progresses rather
        // than marking where the current sync attempt started.
        starting_block: storage.get_earliest_block_number().await?,
        current_block,
        highest_block,
    });
    Ok((progress, false))
}

pub struct Config;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EthConfigObject {
    activation_time: Option<u64>,
    blob_schedule: Option<ForkBlobSchedule>,
    #[serde(with = "serde_utils::u64::hex_str")]
    chain_id: u64,
    fork_id: H32,
    precompiles: BTreeMap<String, H160>,
    /// Omitted for forks before Cancun, which have no system contract (EIP-7910).
    #[serde(skip_serializing_if = "Option::is_none")]
    system_contracts: Option<BTreeMap<String, H160>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EthConfigResponse {
    current: EthConfigObject,
    next: Option<EthConfigObject>,
    last: Option<EthConfigObject>,
}

impl RpcHandler for Config {
    /// `eth_config` takes no parameters (EIP-7910).
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        match params.as_deref() {
            None | Some([]) => Ok(Self {}),
            Some(params) => Err(RpcErr::BadParams(format!(
                "Expected no params and {} were provided",
                params.len()
            ))),
        }
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let chain_config = context.storage.get_chain_config();
        // Only headers are read: the configuration of a block whose body is not kept, the
        // genesis included, is known all the same.
        let latest_block_timestamp = context.storage.get_latest_block_header().timestamp;
        let Some(genesis_header) = context.storage.get_block_header(0)? else {
            return Err(RpcErr::Internal(
                "Failed to fetch genesis block header".to_string(),
            ));
        };

        let current_fork = chain_config.get_fork(latest_block_timestamp);

        if current_fork < Fork::Paris {
            return Err(RpcErr::UnsupportedFork(
                "eth-config is not supported for forks prior to Paris".to_string(),
            ));
        }

        // Each configuration is the one in force from a fork activation timestamp on. The
        // activations are those the fork id that peers compare is built from, `verkleTime`
        // among them though no rule here changes with it, so a fork that changes the fork id
        // is always reported. `current` starts at the latest activation at or before the
        // head, or at genesis when none is after the genesis timestamp.
        let (_, activations) = chain_config.gather_forks(genesis_header.clone());
        let (activated, scheduled) = activations
            .split_at(activations.partition_point(|&time| time <= latest_block_timestamp));
        let current_time = activated
            .last()
            .copied()
            .unwrap_or(genesis_header.timestamp);

        let vm_type = context.blockchain.vm_type()?;
        let config_at = |time| config_at_timestamp(&chain_config, &genesis_header, vm_type, time);
        let response = EthConfigResponse {
            current: config_at(current_time),
            next: scheduled.first().copied().map(config_at),
            last: scheduled.last().copied().map(config_at),
        };

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// The configuration in force from `timestamp` on: the genesis timestamp, or that of a fork
/// activated after it. A fork activated at or before genesis reports an activation time of 0
/// (EIP-7910).
fn config_at_timestamp(
    chain_config: &ChainConfig,
    genesis_header: &BlockHeader,
    vm_type: VMType,
    timestamp: u64,
) -> EthConfigObject {
    let activation_time = if timestamp == genesis_header.timestamp {
        0
    } else {
        timestamp
    };
    // The fork the VM runs blocks with from `timestamp` on. A BPO fork only changes blob
    // parameters, so the precompiles and system contracts there are those of the fork before it.
    let fork = chain_config.get_fork(timestamp);
    // The fork hash is the configuration's, not the head's: every block-number fork comes
    // before a timestamp-scheduled configuration, so it folds all of them in, whatever block
    // the head is at. A head behind one of them (Sepolia's merge netsplit block) announces a
    // fork id without it to its peers until it gets there.
    let fork_id = ForkId::new(*chain_config, genesis_header.clone(), timestamp, u64::MAX).fork_hash;

    let system_contracts = (fork >= Fork::Cancun).then(|| {
        system_contracts_for_fork(fork)
            .map(|contract| {
                // The deposit contract address is chosen by each chain (EIP-6110).
                let address = if contract.name == DEPOSIT_CONTRACT_ADDRESS.name {
                    chain_config.deposit_contract_address
                } else {
                    contract.address
                };
                (contract.name.to_string(), address)
            })
            .collect()
    });
    // Each precompile is listed when the VM's own dispatch check takes it at this fork and on
    // this chain: P256VERIFY also runs on an L2 before Osaka, and EXECUTE on L1 from LStar.
    let precompiles = PRECOMPILES
        .into_iter()
        .chain([EXECUTE])
        .filter(|precompile| is_precompile(&precompile.address, fork, vm_type))
        .map(|precompile| (precompile.name.to_string(), precompile.address))
        .collect();

    EthConfigObject {
        activation_time: Some(activation_time),
        blob_schedule: chain_config.get_fork_blob_schedule(timestamp),
        chain_id: chain_config.chain_id,
        fork_id,
        precompiles,
        system_contracts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{context_without_p2p, dummy_peer_handler, setup_store};
    use ethrex_common::H256;
    use ethrex_p2p::sync::{BackfillConfig, HistoryChain, SyncMode};
    use std::sync::Arc;
    use tokio_util::{sync::CancellationToken, task::TaskTracker};

    async fn context_with_syncer() -> (
        crate::test_utils::TestContext,
        Arc<tokio::sync::Mutex<H256>>,
    ) {
        let storage = setup_store().await;
        let peer_handler = dummy_peer_handler(storage.clone()).await;
        let forkchoice_head = peer_handler.latest_fcu_head.clone();
        let mut context = context_without_p2p(storage.clone());
        let syncer = SyncManager::new(
            peer_handler,
            &SyncMode::Full,
            CancellationToken::new(),
            context.blockchain.clone(),
            storage,
            ".".into(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            TaskTracker::new(),
        )
        .await;
        context.syncer = Some(Arc::new(syncer));
        (context, forkchoice_head)
    }

    /// On a Hegota chain `eth_config` lists exactly the seven system contracts of Amsterdam
    /// and EIP-8483's two registration predeploys: not the leanXMSS verifier they call, and
    /// not the EIP-8141 expiry verifier. The precompiles are those of Amsterdam.
    #[tokio::test]
    async fn eth_config_lists_the_hegota_system_contracts() {
        let eth_config = async |hegota_time| {
            let mut genesis: ethrex_common::types::Genesis =
                serde_json::from_str(include_str!("../../../../fixtures/genesis/l1-hegota.json"))
                    .expect("parse the Hegota genesis");
            assert_eq!(genesis.config.hegota_time, Some(0));
            genesis.config.hegota_time = hegota_time;
            let mut storage = ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory)
                .expect("in-memory store");
            storage
                .add_initial_state(genesis)
                .await
                .expect("add the genesis state");
            let context = context_without_p2p(storage);
            Config.handle((*context).clone()).await.expect("eth_config")["current"].take()
        };
        let mut expected = serde_json::json!({
            "BEACON_ROOTS_ADDRESS": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
            "BUILDER_DEPOSIT_CONTRACT_ADDRESS": "0x0000bff46984e3725691fa540a8c7589300d8282",
            "BUILDER_EXIT_CONTRACT_ADDRESS": "0x000064d678505ad48f8ccb093bc65613800e8282",
            "CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS":
                "0x0000bbddc7ce488642fb579f8b00f3a590007251",
            "DEPOSIT_CONTRACT_ADDRESS": "0x00000000219ab540356cbb839cbe05303d7705fa",
            "HISTORY_STORAGE_ADDRESS": "0x0000f90827f1c53a10cb7a02335b175320002935",
            "WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS": "0x00000961ef480eb55e80d19ad83579a64c007002"
        });
        let amsterdam = eth_config(None).await;
        assert_eq!(amsterdam["systemContracts"], expected);

        let hegota = eth_config(Some(0)).await;
        expected["VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS"] =
            "0x8874c93c00294137fc7f76089058d1cdf40a8483".into();
        expected["BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS"] =
            "0xb02e5e352e1abbd14ebb6968110cac90270b8483".into();
        assert_eq!(
            expected.as_object().map(|contracts| contracts.len()),
            Some(9)
        );
        assert_eq!(hegota["systemContracts"], expected);
        assert_eq!(hegota["precompiles"], amsterdam["precompiles"]);
    }

    /// The snap-sync pivot reads the forkchoice head under a lock; `eth_syncing` must
    /// answer while it is held instead of failing to read the head.
    #[tokio::test]
    async fn syncing_answers_while_the_forkchoice_head_lock_is_held() {
        let (context, forkchoice_head) = context_with_syncer().await;
        let _held = forkchoice_head.lock().await;
        let status = Syncing.handle_typed(&context).await;
        assert!(status.is_ok(), "{status:?}");
    }

    /// Many concurrent polls all get an answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_syncing_polls_all_succeed() {
        let (context, _) = context_with_syncer().await;
        let polls = (0..64).map(|_| {
            let context = context.clone();
            tokio::spawn(async move { Syncing.handle_typed(&context).await })
        });
        for status in futures::future::join_all(polls).await {
            let status = status.unwrap();
            assert!(status.is_ok(), "{status:?}");
        }
    }

    /// `eth_syncing`'s serialized answer SHALL parse to what the `Value` path answers,
    /// syncing or synced, and a synced node's SHALL be `false`.
    #[tokio::test]
    async fn serialized_sync_status_matches_the_value() {
        let (syncing, _) = context_with_syncer().await;
        let storage = setup_store().await;
        let peer_handler = dummy_peer_handler(storage.clone()).await;
        *peer_handler.latest_fcu_head.lock().await = storage.get_latest_block_header().hash();
        let mut synced = context_without_p2p(storage.clone());
        let syncer = SyncManager::new(
            peer_handler,
            &SyncMode::Full,
            CancellationToken::new(),
            synced.blockchain.clone(),
            storage,
            ".".into(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            TaskTracker::new(),
        )
        .await;
        synced.syncer = Some(Arc::new(syncer));
        synced.blockchain.set_synced();
        for (context, is_synced) in [(&*syncing, false), (&*synced, true)] {
            let RpcOutput::Raw(raw) = Syncing.handle_raw(context).await.unwrap() else {
                panic!("expected a serialized result");
            };
            let value = Syncing.handle(context.clone()).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), value);
            if is_synced {
                assert_eq!(raw.as_ref(), b"false");
            } else {
                assert!(value.is_object(), "{value}");
            }
        }
    }

    /// The serialized result is the `Value` `eth_syncing` has always returned.
    #[test]
    fn sync_status_serializes_as_its_rpc_value() {
        for status in [
            SyncStatus::Synced,
            SyncStatus::Syncing(SyncProgress {
                starting_block: 0,
                current_block: 0x14,
                highest_block: 0x28,
            }),
        ] {
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                status.to_rpc_value().to_string()
            );
        }
    }

    /// A state root found on disk is remembered until the head changes; one that is not
    /// is checked again every time.
    #[tokio::test]
    async fn head_state_root_check_is_memoized_only_when_found() {
        let storage = setup_store().await;
        let head = storage.get_latest_block_header();
        assert!(storage.has_state_root_memoized(head.state_root).unwrap());
        assert!(storage.has_state_root_memoized(head.state_root).unwrap());
        let unknown = H256::repeat_byte(0xab);
        assert!(!storage.has_state_root_memoized(unknown).unwrap());
        assert!(!storage.has_state_root_memoized(unknown).unwrap());
    }

    /// A synced node at its forkchoice head SHALL answer `false`, the first poll finding
    /// its head state on disk and the next ones answering from memory.
    #[tokio::test]
    async fn a_synced_node_at_its_head_answers_false_from_memory() {
        let storage = setup_store().await;
        let peer_handler = dummy_peer_handler(storage.clone()).await;
        let head = storage.get_latest_block_header();
        *peer_handler.latest_fcu_head.lock().await = head.hash();
        let mut context = context_without_p2p(storage.clone());
        let syncer = SyncManager::new(
            peer_handler,
            &SyncMode::Full,
            CancellationToken::new(),
            context.blockchain.clone(),
            storage.clone(),
            ".".into(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            TaskTracker::new(),
        )
        .await;
        context.syncer = Some(Arc::new(syncer));
        context.blockchain.set_synced();

        assert!(!storage.latest_state_root_known_on_disk(head.state_root));
        for _ in 0..3 {
            let RpcOutput::Raw(raw) = Syncing.handle_raw(&context).await.unwrap() else {
                panic!("expected a serialized result");
            };
            assert_eq!(raw.as_ref(), b"false");
            assert!(storage.latest_state_root_known_on_disk(head.state_root));
            assert!(storage.is_known_synced());
        }
    }

    /// A context whose syncer's forkchoice target is `target`, as a restarted node's is
    /// (zero) or a node's that synced once and then followed the chain (an old block).
    async fn context_with_target(storage: &Store, target: H256) -> crate::test_utils::TestContext {
        let peer_handler = dummy_peer_handler(storage.clone()).await;
        *peer_handler.latest_fcu_head.lock().await = target;
        let mut context = context_without_p2p(storage.clone());
        let syncer = SyncManager::new(
            peer_handler,
            &SyncMode::Full,
            CancellationToken::new(),
            context.blockchain.clone(),
            storage.clone(),
            ".".into(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            TaskTracker::new(),
        )
        .await;
        context.syncer = Some(Arc::new(syncer));
        context
    }

    /// `eth_syncing`'s answer, as the HTTP handler writes it.
    async fn raw_status(context: &RpcApiContext) -> Value {
        let RpcOutput::Raw(raw) = Syncing.handle_raw(context).await.unwrap() else {
            panic!("expected a serialized result");
        };
        let value: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(value, Syncing.handle(context.clone()).await.unwrap());
        value
    }

    /// Makes a child of the head canonical, with the head's state, as a forkchoice update
    /// to the next block does.
    async fn advance_head(storage: &Store) {
        let head = storage.get_latest_block_header();
        let child = ethrex_common::types::BlockHeader {
            number: head.number + 1,
            parent_hash: head.hash(),
            state_root: head.state_root,
            ..Default::default()
        };
        let (number, hash) = (child.number, child.hash());
        storage.add_block_headers(vec![child]).await.unwrap();
        storage
            .forkchoice_update(vec![(number, hash)], number, hash, None, None)
            .await
            .unwrap();
    }

    /// A synced node whose forkchoice target is not the head, as in production once it
    /// follows the chain (the target is only set when a sync starts), SHALL answer `false`
    /// and remember it; a new head, a new target or the synced latch clearing SHALL forget
    /// it at once, and the next answer SHALL be computed again.
    #[tokio::test]
    async fn a_synced_answer_is_remembered_until_an_input_changes() {
        let storage = setup_store().await;
        let genesis_hash = storage.get_latest_block_header().hash();
        advance_head(&storage).await;
        for target in [H256::zero(), genesis_hash] {
            let context = context_with_target(&storage, target).await;
            context.blockchain.set_synced();
            storage.forget_synced();

            assert_eq!(raw_status(&context).await, Value::Bool(false));
            assert!(storage.is_known_synced());
            assert_eq!(raw_status(&context).await, Value::Bool(false));
            assert!(storage.is_known_synced());

            advance_head(&storage).await;
            assert!(!storage.is_known_synced());
            assert_eq!(raw_status(&context).await, Value::Bool(false));
            assert!(storage.is_known_synced());

            // A new target, zero so that no sync cycle starts.
            context.syncer.as_ref().unwrap().sync_to_head(H256::zero());
            assert!(!storage.is_known_synced());
            assert_eq!(raw_status(&context).await, Value::Bool(false));
            assert!(storage.is_known_synced());

            context.blockchain.set_not_synced();
            assert!(!storage.is_known_synced());
            assert!(raw_status(&context).await.is_object());
            assert!(!storage.is_known_synced());
        }
    }

    /// A target whose block is not known yet SHALL NOT have its synced answer remembered:
    /// the block may arrive with no other change, and the node SHALL then report syncing
    /// toward it.
    #[tokio::test]
    async fn a_synced_answer_toward_an_unknown_target_is_not_remembered() {
        let storage = setup_store().await;
        let head = storage.get_latest_block_header();
        let far = ethrex_common::types::BlockHeader {
            number: head.number + 100,
            parent_hash: H256::repeat_byte(0xfa),
            ..Default::default()
        };
        let context = context_with_target(&storage, far.hash()).await;
        context.blockchain.set_synced();

        assert_eq!(raw_status(&context).await, Value::Bool(false));
        assert!(!storage.is_known_synced());

        storage.add_block_headers(vec![far.clone()]).await.unwrap();
        let status = raw_status(&context).await;
        assert_eq!(status["highestBlock"], format!("{:#x}", far.number));
        assert!(!storage.is_known_synced());
    }

    /// An answer computed before an input changed SHALL NOT be remembered after the change.
    #[tokio::test]
    async fn an_answer_computed_before_a_change_is_not_remembered() {
        let storage = setup_store().await;
        let epoch = storage.sync_inputs_epoch();
        storage.forget_synced();
        storage.remember_synced(epoch);
        assert!(!storage.is_known_synced());

        let epoch = storage.sync_inputs_epoch();
        storage.remember_synced(epoch);
        assert!(storage.is_known_synced());
        // Remembered twice, still one answer; forgotten once, gone.
        storage.remember_synced(epoch);
        storage.forget_synced();
        assert!(!storage.is_known_synced());
        storage.remember_synced(epoch);
        assert!(!storage.is_known_synced());
    }
}
