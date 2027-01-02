// The behaviour of the filtering endpoints is based on:
// - Manually testing the behaviour deploying contracts on the Sepolia test network.
// - Go-Ethereum, specifically: https://github.com/ethereum/go-ethereum/blob/368e16f39d6c7e5cce72a92ec289adbfbaed4854/eth/filters/filter.go
// - Ethereum's reference: https://ethereum.org/en/developers/docs/apis/json-rpc/#eth_newfilter
use ethrex_blockchain::mempool::Mempool;
use ethrex_common::{
    H256,
    types::{BlockNumber, MempoolTransaction},
};
use ethrex_storage::{Store, error::StoreError};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::{error, warn};

use crate::rpc::{FILTER_DURATION, RpcHandler};
use crate::{
    subscription_manager::MAX_LOGS_ROUTE_BLOCKS,
    types::{
        block_identifier::{BlockIdentifier, BlockTag},
        transaction::RpcTransaction,
    },
    utils::{RpcErr, RpcRequest, parse_json_hex},
};
use serde_json::{Value, json, value::RawValue};

use super::logs::{LogQueryLimits, LogsFilter, fetch_logs_for_poll, fetch_logs_with_filter};

#[derive(Debug, Clone)]
pub struct NewFilterRequest {
    pub request_data: LogsFilter,
}

/// Used by the tokio runtime to clean outdated filters
/// Takes 2 arguments:
/// - filters: the filters to clean up.
/// - filter_duration: represents how many *seconds* filter can last,
///   if any filter is older than this, it will be removed.
pub fn clean_outdated_filters(filters: ActiveFilters, filter_duration: Duration) {
    let mut active_filters_guard = filters.lock().unwrap_or_else(|mut poisoned_guard| {
        error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
        **poisoned_guard.get_mut() = HashMap::new();
        filters.clear_poison();
        poisoned_guard.into_inner()
    });

    // Keep only filters that have not expired.
    let now = Instant::now();
    active_filters_guard.retain(|_, (filter_timestamp, _)| {
        now.saturating_duration_since(*filter_timestamp) < filter_duration
    });
}
/// Maximum number of concurrently active pollable filters (`eth_newFilter`,
/// `eth_newBlockFilter`, `eth_newPendingTransactionFilter`).
pub const MAX_ACTIVE_FILTERS: usize = 1024;

/// Maps IDs to active pollable filters and their timestamps.
pub type ActiveFilters = Arc<Mutex<HashMap<u64, (Instant, PollableFilter)>>>;

fn insert_active_filter(
    filters: &ActiveFilters,
    filter: PollableFilter,
    filter_duration: Duration,
) -> Result<u64, RpcErr> {
    let mut active_filters_guard = filters.lock().unwrap_or_else(|mut poisoned_guard| {
        error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
        **poisoned_guard.get_mut() = HashMap::new();
        filters.clear_poison();
        poisoned_guard.into_inner()
    });
    let now = Instant::now();
    if active_filters_guard.len() >= MAX_ACTIVE_FILTERS {
        // Prune expired filters first so stale entries cannot hold slots until the
        // background cleanup interval ticks.
        active_filters_guard.retain(|_, (created_at, _)| {
            now.saturating_duration_since(*created_at) < filter_duration
        });
        if active_filters_guard.len() >= MAX_ACTIVE_FILTERS {
            return Err(RpcErr::LimitExceeded(format!(
                "active filter limit ({MAX_ACTIVE_FILTERS}) exceeded"
            )));
        }
    }
    let mut id: u64 = rand::random();
    while active_filters_guard.contains_key(&id) {
        id = rand::random();
    }
    active_filters_guard.insert(id, (now, filter));
    Ok(id)
}

type NewTransactions = tokio::sync::broadcast::Receiver<(H256, MempoolTransaction)>;

/// What a pollable filter yields on each `eth_getFilterChanges`.
#[derive(Debug, Clone)]
pub enum FilterKind {
    /// `eth_newFilter`: logs matching the filter over the polled range.
    Logs(LogsFilter),
    /// `eth_newBlockFilter`: the hashes of blocks added since the last poll.
    Blocks {
        /// Hash of the block at `last_block_number` when the filter was last polled or
        /// created, which tells whether that block was reorged out since.
        last_block_hash: H256,
    },
    /// `eth_newPendingTransactionFilter`: the transactions added to the mempool
    /// since the last poll, buffered by the mempool's broadcast channel.
    PendingTransactions {
        new_transactions: Arc<Mutex<NewTransactions>>,
        full_txs: bool,
    },
}

#[derive(Debug, Clone)]
pub struct PollableFilter {
    /// Last block number from when this
    /// filter was requested or created.
    /// i.e. if this filter is requested,
    /// the log will be applied from this
    /// block number up to the latest one.
    pub last_block_number: BlockNumber,
    pub kind: FilterKind,
}

impl NewFilterRequest {
    pub fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        // EIP-234 `blockHash` is accepted, as geth and reth do: eth_getFilterLogs
        // answers with that block's logs (see `FilterChangesRequest::handle` for
        // polling).
        let filter = LogsFilter::parse(params)?;
        Ok(NewFilterRequest {
            request_data: filter,
        })
    }

    pub async fn handle(
        &self,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
        limits: &LogQueryLimits,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let from = self
            .request_data
            .from_block
            .resolve_block_number(&storage)
            .await?
            .ok_or(RpcErr::WrongParam("fromBlock".to_string()))?;
        let to = self
            .request_data
            .to_block
            .resolve_block_number(&storage)
            .await?
            .ok_or(RpcErr::WrongParam("toBlock".to_string()))?;

        if (from..=to).is_empty() {
            return Err(RpcErr::BadParams("Invalid block range".to_string()));
        }
        limits.check_filter(&self.request_data)?;

        let last_block_number = storage.get_latest_block_number()?;
        let id = insert_active_filter(
            &filters,
            PollableFilter {
                last_block_number,
                kind: FilterKind::Logs(self.request_data.clone()),
            },
            FILTER_DURATION,
        )?;
        let as_hex = json!(format!("0x{:x}", id));
        Ok(as_hex)
    }

    pub async fn stateful_call(
        req: &RpcRequest,
        storage: Store,
        state: ActiveFilters,
        limits: &LogQueryLimits,
    ) -> Result<Value, RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(storage, state, limits).await
    }
}

/// `eth_newBlockFilter`: registers a filter that yields the hash of every block
/// appended since the previous poll. Takes no parameters.
pub struct NewBlockFilterRequest;

impl NewBlockFilterRequest {
    pub fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        // Other clients accept both an absent and an empty params array here.
        match params.as_deref() {
            None | Some([]) => Ok(NewBlockFilterRequest),
            Some(_) => Err(RpcErr::BadParams("Expected no params".to_string())),
        }
    }

    pub async fn handle(
        &self,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        // Anchor at the current head so the first poll reports only blocks that
        // arrive after registration, matching the log filters and other clients.
        let head = storage.try_get_latest_block_header()?;
        let id = insert_active_filter(
            &filters,
            PollableFilter {
                last_block_number: head.number,
                kind: FilterKind::Blocks {
                    last_block_hash: head.hash(),
                },
            },
            FILTER_DURATION,
        )?;
        Ok(json!(format!("0x{:x}", id)))
    }

    pub async fn stateful_call(
        req: &RpcRequest,
        storage: Store,
        state: ActiveFilters,
    ) -> Result<Value, RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(storage, state).await
    }
}

/// `eth_newPendingTransactionFilter`: registers a filter that yields every
/// transaction added to the mempool since the previous poll, as its hash or, with
/// the optional `fullTx` param, as a transaction object.
pub struct NewPendingTransactionFilterRequest {
    pub full_txs: bool,
}

/// The optional `fullTx` param of `eth_newPendingTransactionFilter` and
/// `eth_subscribe("newPendingTransactions")`. Absent or `null` means hashes, as in
/// geth.
pub(crate) fn parse_pending_full_txs(param: Option<&RawValue>) -> Result<bool, RpcErr> {
    match param {
        Some(param) => Ok(serde_json::from_str::<Option<bool>>(param.get())
            .map_err(|e| RpcErr::BadParams(format!("Invalid fullTx parameter: {e}")))?
            .unwrap_or(false)),
        None => Ok(false),
    }
}

/// `transaction`'s hash, or with `full_txs` the object `eth_getTransactionByHash`
/// returns for it while pending.
pub(crate) fn pending_transaction_value(
    hash: H256,
    transaction: &MempoolTransaction,
    full_txs: bool,
) -> Result<Value, RpcErr> {
    if !full_txs {
        return Ok(Value::String(format!("{hash:#x}")));
    }
    serde_json::to_value(pending_rpc_transaction(hash, transaction))
        .map_err(|error| RpcErr::Internal(error.to_string()))
}

/// [`pending_transaction_value`] serialized straight to JSON text.
pub(crate) fn pending_transaction_json(
    hash: H256,
    transaction: &MempoolTransaction,
    full_txs: bool,
) -> Result<String, RpcErr> {
    let json = if full_txs {
        serde_json::to_string(&pending_rpc_transaction(hash, transaction))
    } else {
        serde_json::to_string(&format_args!("{hash:#x}").to_string())
    };
    json.map_err(|error| RpcErr::Internal(error.to_string()))
}

/// The pending transaction as `eth_getTransactionByHash` returns it, with the hash the
/// mempool already computed.
fn pending_rpc_transaction(hash: H256, transaction: &MempoolTransaction) -> RpcTransaction {
    RpcTransaction::build_with_sender_and_hash(
        transaction.transaction().clone(),
        None,
        None,
        None,
        None,
        transaction.sender(),
        hash,
    )
}

impl NewPendingTransactionFilterRequest {
    pub fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let full_txs = match params.as_deref() {
            None | Some([]) => false,
            Some([full_txs]) => parse_pending_full_txs(Some(full_txs))?,
            Some(_) => {
                return Err(RpcErr::BadParams(
                    "Expected at most one param, fullTx".to_string(),
                ));
            }
        };
        Ok(NewPendingTransactionFilterRequest { full_txs })
    }

    pub fn handle(
        &self,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
        mempool: &Mempool,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let last_block_number = storage.get_latest_block_number()?;
        let new_transactions = mempool.subscribe_new_transactions();
        let id = insert_active_filter(
            &filters,
            PollableFilter {
                last_block_number,
                kind: FilterKind::PendingTransactions {
                    new_transactions: Arc::new(Mutex::new(new_transactions)),
                    full_txs: self.full_txs,
                },
            },
            FILTER_DURATION,
        )?;
        Ok(json!(format!("0x{:x}", id)))
    }

    pub fn stateful_call(
        req: &RpcRequest,
        storage: Store,
        state: ActiveFilters,
        mempool: &Mempool,
    ) -> Result<Value, RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(storage, state, mempool)
    }
}

/// The transactions `new_transactions` has received since it was last drained.
/// Ones that fell out of the channel's buffer before this poll are skipped, as
/// geth drops them for a filter that is not polled in time.
fn drain_new_transactions(
    new_transactions: &Mutex<NewTransactions>,
    full_txs: bool,
) -> Result<Vec<Value>, RpcErr> {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut new_transactions = new_transactions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut transactions = Vec::new();
    loop {
        match new_transactions.try_recv() {
            Ok((hash, transaction)) => {
                transactions.push(pending_transaction_value(hash, &transaction, full_txs)?);
            }
            Err(TryRecvError::Lagged(_)) => continue,
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
    Ok(transactions)
}

pub struct DeleteFilterRequest {
    pub id: u64,
}

impl DeleteFilterRequest {
    pub fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        match params.as_deref() {
            Some([param]) => {
                let id = parse_json_hex(param).map_err(|_err| RpcErr::BadHexFormat(0))?;
                Ok(DeleteFilterRequest { id })
            }
            Some(_) => Err(RpcErr::BadParams(
                "Expected an array with a single hex encoded id".to_string(),
            )),
            None => Err(RpcErr::MissingParam("0".to_string())),
        }
    }

    pub fn handle(
        &self,
        _storage: ethrex_storage::Store,
        filters: ActiveFilters,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let mut active_filters_guard = filters.lock().unwrap_or_else(|mut poisoned_guard| {
            error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
            **poisoned_guard.get_mut() = HashMap::new();
            filters.clear_poison();
            poisoned_guard.into_inner()
        });
        match active_filters_guard.remove(&self.id) {
            Some(_) => Ok(true.into()),
            None => Ok(false.into()),
        }
    }

    pub fn stateful_call(
        req: &RpcRequest,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(storage, filters)
    }
}

/// The number of the newest canonical block among `block` (a number and hash) and its
/// ancestors: `block`'s own unless it was reorged out. `None` if that takes going back over
/// more than [`MAX_LOGS_ROUTE_BLOCKS`] blocks, or over one whose header is not stored.
async fn last_canonical_ancestor(
    storage: &Store,
    block: (BlockNumber, H256),
) -> Result<Option<BlockNumber>, StoreError> {
    let (mut number, mut hash) = block;
    for _ in 0..MAX_LOGS_ROUTE_BLOCKS {
        if storage.get_canonical_block_hash(number).await? == Some(hash) {
            return Ok(Some(number));
        }
        let Some(header) = storage.get_block_header_by_hash(hash)? else {
            return Ok(None);
        };
        let Some(parent_number) = number.checked_sub(1) else {
            return Ok(None);
        };
        (number, hash) = (parent_number, header.parent_hash);
    }
    let is_canonical = storage.get_canonical_block_hash(number).await? == Some(hash);
    Ok(is_canonical.then_some(number))
}

pub struct FilterChangesRequest {
    pub id: u64,
}

impl FilterChangesRequest {
    pub fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        match params.as_deref() {
            Some([param]) => {
                let id = parse_json_hex(param).map_err(|_err| RpcErr::BadHexFormat(0))?;
                Ok(FilterChangesRequest { id })
            }
            Some(_) => Err(RpcErr::BadParams(
                "Expected an array with a single hex encoded id".to_string(),
            )),
            None => Err(RpcErr::MissingParam("0".to_string())),
        }
    }
    pub async fn handle(
        &self,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
        limits: &LogQueryLimits,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let latest_block_num = storage.get_latest_block_number()?;
        // Box needed to keep the future Sync
        // https://github.com/rust-lang/rust/issues/128095
        let mut active_filters_guard =
            Box::new(filters.lock().unwrap_or_else(|mut poisoned_guard| {
                error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
                **poisoned_guard.get_mut() = HashMap::new();
                filters.clear_poison();
                poisoned_guard.into_inner()
            }));
        if let Some((timestamp, filter)) = active_filters_guard.get_mut(&self.id) {
            // Every poll keeps its filter from expiring, whatever it returns.
            *timestamp = Instant::now();
            if let FilterKind::PendingTransactions {
                new_transactions,
                full_txs,
            } = &filter.kind
            {
                let (new_transactions, full_txs) = (new_transactions.clone(), *full_txs);
                drop(active_filters_guard);
                return Ok(json!(drain_new_transactions(&new_transactions, full_txs)?));
            }
            // A block filter has no range to validate: it always reports whatever
            // blocks arrived since the last poll.
            if let FilterKind::Blocks { last_block_hash } = filter.kind {
                let last_reported = (filter.last_block_number, last_block_hash);
                drop(active_filters_guard);
                return self
                    .poll_block_filter(last_reported, &storage, &filters)
                    .await;
            }
            let FilterKind::Logs(filter_data) = &filter.kind else {
                unreachable!("block and pending transaction filters are handled above")
            };
            // A poll reports the blocks added since the previous poll (on the first one,
            // since the filter was created), from the filter's `fromBlock` when that is a
            // number past them, up to its `toBlock` when that is a number. A filter whose
            // `toBlock` is a tag other than `latest`, or a number already reported, has
            // nothing left to report. A `blockHash` is ignored here, as geth does: a poll
            // is a moving range by definition.
            let mut from = filter.last_block_number.saturating_add(1);
            if let BlockIdentifier::Number(from_block) = filter_data.from_block {
                from = from.max(from_block);
            }
            let to = match filter_data.to_block {
                BlockIdentifier::Tag(BlockTag::Latest) => latest_block_num,
                BlockIdentifier::Number(block_num) if block_num >= from => {
                    block_num.min(latest_block_num)
                }
                _ => return Ok(json!([])),
            };
            if from > to {
                // No block was added since the last poll, or the chain has not reached
                // the filter's `fromBlock` yet.
                return Ok(json!([]));
            }
            let filter_data = filter_data.clone();
            // Drop the lock early to process this filter's query
            // and not keep the lock more than we should.
            drop(active_filters_guard);
            // A range that does not fit the log query limits is reported in parts, one per
            // poll, so the poll may cover fewer blocks than `from..=to`.
            let (logs, last_reported) =
                fetch_logs_for_poll(&filter_data, from, to, storage, limits).await?;
            // Move the poll position only once the logs are in hand, so a poll that fails,
            // or whose client goes away mid-scan, leaves its blocks for the next poll. Two
            // polls of the same filter running at once can both report them.
            let mut active_filters_guard = filters.lock().unwrap_or_else(|mut poisoned_guard| {
                error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
                **poisoned_guard.get_mut() = HashMap::new();
                filters.clear_poison();
                poisoned_guard.into_inner()
            });
            if let Some((_, filter)) = active_filters_guard.get_mut(&self.id) {
                filter.last_block_number = filter.last_block_number.max(last_reported);
            }
            drop(active_filters_guard);
            serde_json::to_value(logs).map_err(|error| {
                tracing::error!("Log filtering request failed with: {error}");
                RpcErr::Internal("Failed to filter logs".to_string())
            })
        } else {
            Err(RpcErr::ServerError(
                "No matching filter for given id".to_string(),
            ))
        }
    }

    /// The hashes of the blocks added since `last_reported`, the number and hash of the
    /// head at the previous poll, oldest first. Moves the filter to the current head once
    /// they are in hand, so a poll that fails leaves its blocks for the next one.
    async fn poll_block_filter(
        &self,
        last_reported: (BlockNumber, H256),
        storage: &Store,
        filters: &ActiveFilters,
    ) -> Result<Value, RpcErr> {
        // The filter moves to this head even if the chain reorgs during the scan: the next
        // poll then finds it reorged out and reports the blocks that replaced it.
        let head = storage.try_get_latest_block_header()?;
        let mut hashes = Vec::new();
        match last_canonical_ancestor(storage, last_reported).await? {
            Some(ancestor) => {
                for number in ancestor.saturating_add(1)..=head.number {
                    // A number with no canonical hash means the chain reorged out
                    // from under us mid-scan; skip rather than fail the poll.
                    if let Some(hash) = storage.get_canonical_block_hash(number).await? {
                        hashes.push(format!("{hash:#x}"));
                    }
                }
            }
            // As for `logs` subscriptions, only a head not below the previous one is new.
            None => {
                warn!(
                    previous = last_reported.0,
                    head = head.number,
                    "No common ancestor found for a block filter, reporting at most the new head"
                );
                if head.number >= last_reported.0 {
                    hashes.push(format!("{:#x}", head.hash()));
                }
            }
        }
        let mut active_filters_guard = filters.lock().unwrap_or_else(|mut poisoned_guard| {
            error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
            **poisoned_guard.get_mut() = HashMap::new();
            filters.clear_poison();
            poisoned_guard.into_inner()
        });
        // Two polls of the same filter running at once can both report the same blocks; the
        // first to finish moves the filter.
        if let Some((_, filter)) = active_filters_guard.get_mut(&self.id)
            && let FilterKind::Blocks { last_block_hash } = &mut filter.kind
            && (filter.last_block_number, *last_block_hash) == last_reported
        {
            filter.last_block_number = head.number;
            *last_block_hash = head.hash();
        }
        drop(active_filters_guard);
        Ok(json!(hashes))
    }

    pub async fn stateful_call(
        req: &RpcRequest,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
        limits: &LogQueryLimits,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(storage, filters, limits).await
    }
}

/// `eth_getFilterLogs`: every log matching a log filter, over the filter's whole
/// `fromBlock`..`toBlock` range, as `eth_getLogs` answers it. It leaves the
/// filter's `eth_getFilterChanges` position where it is.
pub struct FilterLogsRequest {
    pub id: u64,
}

impl FilterLogsRequest {
    pub fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        FilterChangesRequest::parse(params).map(|request| FilterLogsRequest { id: request.id })
    }

    pub async fn handle(
        &self,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
        limits: &LogQueryLimits,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let filter_data = {
            let active_filters_guard = filters.lock().unwrap_or_else(|mut poisoned_guard| {
                error!("THREAD CRASHED WITH MUTEX TAKEN; SYSTEM MIGHT BE UNSTABLE");
                **poisoned_guard.get_mut() = HashMap::new();
                filters.clear_poison();
                poisoned_guard.into_inner()
            });
            // Like geth, a block filter has no logs to report: it is not found here.
            match active_filters_guard.get(&self.id) {
                Some((
                    _,
                    PollableFilter {
                        kind: FilterKind::Logs(filter_data),
                        ..
                    },
                )) => filter_data.clone(),
                _ => {
                    return Err(RpcErr::BadParams(
                        "No matching filter for given id".to_string(),
                    ));
                }
            }
        };
        let logs = fetch_logs_with_filter(&filter_data, storage, limits).await?;
        serde_json::to_value(logs).map_err(|error| {
            tracing::error!("Log filtering request failed with: {error}");
            RpcErr::Internal("Failed to filter logs".to_string())
        })
    }

    pub async fn stateful_call(
        req: &RpcRequest,
        storage: ethrex_storage::Store,
        filters: ActiveFilters,
        limits: &LogQueryLimits,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(storage, filters, limits).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use super::{ActiveFilters, FilterKind, MAX_ACTIVE_FILTERS};
    use crate::subscription_manager::MAX_LOGS_ROUTE_BLOCKS;
    use crate::{
        eth::{
            filter::PollableFilter,
            logs::{AddressFilter, LogsFilter, TopicFilter},
        },
        rpc::{FILTER_DURATION, map_http_requests},
        test_utils::{TEST_GENESIS, default_context_with_storage, start_test_api},
    };
    use crate::{
        types::block_identifier::BlockIdentifier,
        utils::{RpcErr, RpcRequest},
    };
    use ethrex_common::types::{Block, BlockBody, BlockHeader, Genesis};
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_storage::{EngineType, Store, api::tables::CANONICAL_BLOCK_HASHES};

    use serde_json::{Value, json};

    /// Every filter these tests register is a log filter; unwrap the kind so the
    /// assertions can keep reading the `LogsFilter` fields directly.
    fn logs_filter(filter: &PollableFilter) -> &LogsFilter {
        match &filter.kind {
            crate::eth::filter::FilterKind::Logs(data) => data,
            crate::eth::filter::FilterKind::Blocks { .. }
            | crate::eth::filter::FilterKind::PendingTransactions { .. } => {
                panic!("test filter should be a log filter")
            }
        }
    }

    #[tokio::test]
    async fn filter_request_smoke_test_valid_params() {
        let filter_req_params = json!(
                {
                    "fromBlock": "0x1",
                    "toBlock": "0x2",
                    "address": null,
                    "topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"]
                }
        );
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_newFilter",
            "params":
            [
                filter_req_params.clone()
            ]
                ,"id":1
        });
        let filters = Arc::new(Mutex::new(HashMap::new()));
        let id = run_new_filter_request_test(raw_json.clone(), filters.clone()).await;
        let filters = filters.lock().unwrap();
        assert!(filters.len() == 1);
        let (_, filter) = filters.clone().get(&id).unwrap().clone();
        assert!(matches!(
            logs_filter(&filter).from_block,
            BlockIdentifier::Number(1)
        ));
        assert!(matches!(
            logs_filter(&filter).to_block,
            BlockIdentifier::Number(2)
        ));
        assert!(logs_filter(&filter).address_filters.is_none());
        assert!(matches!(
            &logs_filter(&filter).topics[..],
            [TopicFilter::Topic(_)]
        ));
    }

    #[tokio::test]
    async fn filter_request_smoke_test_valid_null_topics_null_addr() {
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_newFilter",
            "params":
            [
                {
                    "fromBlock": "0x1",
                    "toBlock": "0xFF",
                    "topics": null,
                    "address": null
                }
            ]
                ,"id":1
        });
        let filters = Arc::new(Mutex::new(HashMap::new()));
        let id = run_new_filter_request_test(raw_json.clone(), filters.clone()).await;
        let filters = filters.lock().unwrap();
        assert!(filters.len() == 1);
        let (_, filter) = filters.clone().get(&id).unwrap().clone();
        assert!(matches!(
            logs_filter(&filter).from_block,
            BlockIdentifier::Number(1)
        ));
        assert!(matches!(
            logs_filter(&filter).to_block,
            BlockIdentifier::Number(255)
        ));
        assert!(logs_filter(&filter).address_filters.is_none());
        assert!(matches!(&logs_filter(&filter).topics[..], []));
    }

    #[tokio::test]
    async fn filter_request_smoke_test_valid_addr_topic_null() {
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_newFilter",
            "params":
            [
                {
                    "fromBlock": "0x1",
                    "toBlock": "0xFF",
                    "topics": null,
                    "address": [ "0xb794f5ea0ba39494ce839613fffba74279579268" ]
                }
            ]
                ,"id":1
        });
        let filters = Arc::new(Mutex::new(HashMap::new()));
        let id = run_new_filter_request_test(raw_json.clone(), filters.clone()).await;
        let filters = filters.lock().unwrap();
        assert!(filters.len() == 1);
        let (_, filter) = filters.clone().get(&id).unwrap().clone();
        assert!(matches!(
            logs_filter(&filter).from_block,
            BlockIdentifier::Number(1)
        ));
        assert!(matches!(
            logs_filter(&filter).to_block,
            BlockIdentifier::Number(255)
        ));
        assert!(matches!(
            logs_filter(&filter).address_filters.clone().unwrap(),
            AddressFilter::Many(_)
        ));
        assert!(matches!(&logs_filter(&filter).topics[..], []));
    }

    #[tokio::test]
    #[should_panic]
    async fn filter_request_smoke_test_invalid_block_range() {
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_newFilter",
            "params":
            [
                {
                    "fromBlock": "0xFFF",
                    "toBlock": "0xA",
                    "topics": null,
                    "address": null
                }
            ]
                ,"id":1
        });
        run_new_filter_request_test(raw_json.clone(), Default::default()).await;
    }

    #[tokio::test]
    #[should_panic]
    async fn filter_request_smoke_test_from_block_missing() {
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_newFilter",
            "params":
            [
                {
                    "fromBlock": null,
                    "toBlock": "0xA",
                    "topics": null,
                    "address": null
                }
            ]
                ,"id":1
        });
        let filters = Arc::new(Mutex::new(HashMap::new()));
        run_new_filter_request_test(raw_json.clone(), filters.clone()).await;
    }

    async fn run_new_filter_request_test(
        json_req: serde_json::Value,
        filters_pointer: ActiveFilters,
    ) -> u64 {
        let storage = Store::new("in-mem", EngineType::InMemory)
            .expect("Fatal: could not create in memory test db");
        let mut context = default_context_with_storage(storage).await;
        context.active_filters = filters_pointer.clone();

        let request: RpcRequest = serde_json::from_value(json_req).expect("Test json is incorrect");
        let genesis_config: Genesis =
            serde_json::from_str(TEST_GENESIS).expect("Fatal: non-valid genesis test config");

        context
            .storage
            .add_initial_state(genesis_config)
            .await
            .expect("Fatal: could not add test genesis in test");
        let response = map_http_requests(&request, context.clone())
            .await
            .unwrap()
            .to_string();
        let trimmed_id = response.trim().trim_matches('"');
        assert!(trimmed_id.starts_with("0x"));
        let hex = trimmed_id.trim_start_matches("0x");
        let parsed = u64::from_str_radix(hex, 16);
        assert!(u64::from_str_radix(hex, 16).is_ok());
        parsed.unwrap()
    }

    #[tokio::test]
    async fn install_filter_removed_correctly_test() {
        let uninstall_filter_req: RpcRequest = serde_json::from_value(json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_uninstallFilter",
            "params":
            [
                "0xFF"
            ]
                ,"id":1
        }))
        .expect("Json for test is not a valid request");
        let filter = (
            0xFF,
            (
                Instant::now(),
                PollableFilter {
                    last_block_number: 0,
                    kind: crate::eth::filter::FilterKind::Logs(LogsFilter {
                        from_block: BlockIdentifier::Number(1),
                        to_block: BlockIdentifier::Number(2),
                        block_hash: None,
                        address_filters: None,
                        topics: vec![],
                    }),
                },
            ),
        );
        let active_filters = Arc::new(Mutex::new(HashMap::from([filter])));

        let storage = Store::new("in-mem", EngineType::InMemory)
            .expect("Fatal: could not create in memory test db");

        let mut context = default_context_with_storage(storage).await;
        context.active_filters = active_filters.clone();

        map_http_requests(&uninstall_filter_req, context.clone())
            .await
            .unwrap();

        assert!(
            active_filters.clone().lock().unwrap().is_empty(),
            "Expected filter map to be empty after request"
        );
    }

    #[tokio::test]
    async fn removing_non_existing_filter_returns_false() {
        let active_filters = Arc::new(Mutex::new(HashMap::new()));

        let storage = Store::new("in-mem", EngineType::InMemory)
            .expect("Fatal: could not create in memory test db");
        let mut context = default_context_with_storage(storage).await;
        context.active_filters = active_filters.clone();

        let uninstall_filter_req: RpcRequest = serde_json::from_value(json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_uninstallFilter",
            "params":
            [
                "0xFF"
            ]
                ,"id":1
        }))
        .expect("Json for test is not a valid request");
        let res = map_http_requests(&uninstall_filter_req, context.clone())
            .await
            .unwrap();
        assert!(matches!(res, serde_json::Value::Bool(false)));
    }

    #[tokio::test]
    async fn background_job_removes_filter_smoke_test() {
        // Start a test server to start the cleanup
        // task in the background
        let server_handle = start_test_api().await;

        // Give the server some time to start
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Install a filter through the endpiont
        let client = reqwest::Client::new();
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_newFilter",
            "params":
            [
                {
                    "fromBlock": "0x1",
                    "toBlock": "0xA",
                    "topics": null,
                    "address": null
                }
            ]
                ,"id":1
        });
        let response: Value = client
            .post("http://localhost:8500")
            .json(&raw_json)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        assert!(
            response.get("result").is_some(),
            "Response should have a 'result' field"
        );

        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_uninstallFilter",
            "params":
            [
                response.get("result").unwrap()
            ]
                ,"id":1
        });

        tokio::time::sleep(FILTER_DURATION).await;
        tokio::time::sleep(FILTER_DURATION).await;

        let response: serde_json::Value = client
            .post("http://localhost:8500")
            .json(&raw_json)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        assert!(
            matches!(
                response.get("result").unwrap(),
                serde_json::Value::Bool(false)
            ),
            "Filter was expected to be deleted by background job, but it still exists"
        );

        server_handle.abort();
    }

    /// A pending transaction filter reports each transaction added to the mempool
    /// since the previous poll, once: its hash, or with `fullTx` the transaction.
    #[tokio::test]
    async fn pending_transaction_filter_reports_each_new_tx_once() {
        use ethrex_common::types::{EIP1559Transaction, MempoolTransaction, Transaction};
        use ethrex_crypto::NativeCrypto;
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let add_tx = |n: u64| {
            let sender = ethrex_common::H160::from_low_u64_be(n);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce: n,
                ..Default::default()
            });
            let hash = tx.hash(&NativeCrypto);
            context
                .blockchain
                .mempool
                .add_transaction(
                    hash,
                    sender,
                    MempoolTransaction::new(tx, sender),
                    None,
                    None,
                )
                .unwrap();
            json!(format!("{hash:#x}"))
        };
        add_tx(1);
        let mut ids = Vec::new();
        for params in [json!([]), json!([false]), json!([true])] {
            let id = map_http_requests(
                &rpc_call("eth_newPendingTransactionFilter", params),
                context.clone(),
            )
            .await
            .unwrap();
            ids.push(id);
        }
        let poll = |id: Value| {
            let context = context.clone();
            async move {
                map_http_requests(&rpc_call("eth_getFilterChanges", json!([id])), context)
                    .await
                    .unwrap()
            }
        };

        for id in &ids {
            assert_eq!(poll(id.clone()).await, json!([]));
        }
        let (second, third) = (add_tx(2), add_tx(3));
        let (full_id, hash_ids) = ids.split_last().unwrap();
        for id in hash_ids {
            assert_eq!(poll(id.clone()).await, json!([second, third]));
            assert_eq!(poll(id.clone()).await, json!([]));
        }
        let full = poll(full_id.clone()).await;
        let full = full.as_array().unwrap();
        assert_eq!(full.len(), 2, "{full:?}");
        for ((tx, hash), n) in full.iter().zip([second, third]).zip([2u64, 3]) {
            assert_eq!(tx["hash"], hash);
            assert_eq!(
                tx["from"],
                format!("{:#x}", ethrex_common::H160::from_low_u64_be(n))
            );
            assert_eq!(tx["nonce"], format!("{n:#x}"));
            for field in ["blockHash", "blockNumber", "transactionIndex"] {
                assert!(tx[field].is_null(), "{field} in {tx}");
            }
        }
        assert_eq!(poll(full_id.clone()).await, json!([]));
    }

    /// `fullTx` may be absent, `null` or `false` for hashes, or `true` for full
    /// transactions; anything else is malformed.
    #[test]
    fn pending_transaction_filter_parse_full_tx_param() {
        use super::NewPendingTransactionFilterRequest;
        use crate::{test_utils::raw_params, utils::RpcErr};
        for (params, full_txs) in [
            (None, false),
            (Some(vec![]), false),
            (Some(vec![json!(false)]), false),
            (Some(vec![json!(null)]), false),
            (Some(vec![json!(true)]), true),
        ] {
            let request = NewPendingTransactionFilterRequest::parse(&raw_params(&params));
            assert_eq!(
                request.map(|request| request.full_txs).ok(),
                Some(full_txs),
                "{params:?}"
            );
        }
        for params in [vec![json!("x")], vec![json!(false), json!(false)]] {
            let result =
                NewPendingTransactionFilterRequest::parse(&raw_params(&Some(params.clone())));
            assert!(
                matches!(result, Err(RpcErr::BadParams(_))),
                "{params:?} gave {:?}",
                result.err()
            );
        }
    }

    /// Block `number` with one transaction whose receipt logs once from the address
    /// `log_from`, and that receipt; block 0 gets no transaction.
    fn head_block(
        number: u64,
        log_from: u64,
    ) -> (
        ethrex_common::types::Block,
        Vec<ethrex_common::types::Receipt>,
    ) {
        use ethrex_common::{
            H160,
            types::{
                Block, BlockBody, BlockHeader, LegacyTransaction, Log, Receipt, Transaction,
                TxType, bloom_from_logs,
            },
        };
        use ethrex_crypto::NativeCrypto;

        let logs = vec![Log {
            address: H160::from_low_u64_be(log_from),
            topics: vec![],
            data: Default::default(),
        }];
        let (transactions, receipts, bloom) = if number == 0 {
            (vec![], vec![], Default::default())
        } else {
            (
                vec![Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: number,
                    ..Default::default()
                })],
                vec![Receipt::new(TxType::Legacy, true, 21000, logs.clone())],
                bloom_from_logs(&logs, &NativeCrypto),
            )
        };
        let block = Block::new(
            BlockHeader {
                number,
                logs_bloom: bloom,
                ..Default::default()
            },
            BlockBody {
                transactions,
                ommers: Default::default(),
                withdrawals: Default::default(),
            },
        );
        (block, receipts)
    }

    /// Adds `block` as the new head, without its receipts.
    async fn add_head_without_receipts(
        storage: &Store,
        block: ethrex_common::types::Block,
    ) -> ethrex_common::H256 {
        let (number, hash) = (block.header.number, block.hash());
        storage.add_block(block).await.unwrap();
        storage
            .forkchoice_update(vec![(number, hash)], number, hash, None, None)
            .await
            .unwrap();
        hash
    }

    /// Adds block `number` as the new head, with one transaction whose receipt logs once
    /// from the address `log_from`; block 0 gets no transaction.
    async fn add_head_block(storage: &Store, number: u64, log_from: u64) {
        let (block, receipts) = head_block(number, log_from);
        let hash = add_head_without_receipts(storage, block).await;
        storage.add_receipts(hash, receipts).await.unwrap();
    }

    fn rpc_call(method: &str, params: Value) -> RpcRequest {
        serde_json::from_value(
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
        )
        .unwrap()
    }

    /// The block numbers of the logs one `eth_getFilterChanges` poll returns.
    async fn poll_log_blocks(context: &crate::rpc::RpcApiContext, id: &Value) -> Vec<u64> {
        let changes = map_http_requests(
            &rpc_call("eth_getFilterChanges", json!([id])),
            context.clone(),
        )
        .await
        .unwrap();
        changes
            .as_array()
            .unwrap()
            .iter()
            .map(|log| {
                u64::from_str_radix(
                    log["blockNumber"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("0x"),
                    16,
                )
                .unwrap()
            })
            .collect()
    }

    /// Each poll returns the logs of the blocks added since the previous one, once: not
    /// the logs of the block that was the head when the filter was created, not the last
    /// polled block again, and still after the chain has moved on.
    #[tokio::test]
    async fn filter_changes_return_each_new_log_once() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        add_head_block(&storage, 1, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call("eth_newFilter", json!([{"address": address}])),
            context.clone(),
        )
        .await
        .unwrap();

        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
        add_head_block(&storage, 2, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, vec![2]);
        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
        add_head_block(&storage, 3, 1).await;
        add_head_block(&storage, 4, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, vec![3, 4]);
        add_head_block(&storage, 5, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, vec![5]);
    }

    /// A filter with a numeric `toBlock` reports the new logs up to that block, even when
    /// the chain has already moved past it by the time of the poll, and nothing after.
    #[tokio::test]
    async fn filter_changes_stop_at_the_filter_to_block() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        add_head_block(&storage, 1, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call(
                "eth_newFilter",
                json!([{"address": address, "toBlock": "0x3"}]),
            ),
            context.clone(),
        )
        .await
        .unwrap();

        add_head_block(&storage, 2, 1).await;
        add_head_block(&storage, 3, 1).await;
        add_head_block(&storage, 4, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, vec![2, 3]);
        add_head_block(&storage, 5, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
    }

    /// A filter whose numeric `fromBlock` is ahead of the head when it is created reports
    /// nothing until the chain reaches that block, and then only from it.
    #[tokio::test]
    async fn filter_changes_start_at_a_future_filter_from_block() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        add_head_block(&storage, 1, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call(
                "eth_newFilter",
                json!([{"address": address, "fromBlock": "0x4", "toBlock": "0x6"}]),
            ),
            context.clone(),
        )
        .await
        .unwrap();

        add_head_block(&storage, 2, 1).await;
        add_head_block(&storage, 3, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
        for number in 4..=7 {
            add_head_block(&storage, number, 1).await;
        }
        assert_eq!(poll_log_blocks(&context, &id).await, vec![4, 5, 6]);
        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
    }

    /// A poll keeps its filter from expiring even when it has nothing to report, here
    /// because the filter's `toBlock` was already reported.
    #[tokio::test]
    async fn filter_changes_keep_a_filter_with_nothing_left_alive() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        add_head_block(&storage, 1, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call(
                "eth_newFilter",
                json!([{"address": address, "toBlock": "0x2"}]),
            ),
            context.clone(),
        )
        .await
        .unwrap();
        add_head_block(&storage, 2, 1).await;
        assert_eq!(poll_log_blocks(&context, &id).await, vec![2]);

        let filter_id =
            u64::from_str_radix(id.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
        let before_poll = Instant::now();
        let stale = before_poll
            .checked_sub(Duration::from_secs(1))
            .expect("the clock has run for a second");
        context
            .active_filters
            .lock()
            .unwrap()
            .get_mut(&filter_id)
            .unwrap()
            .0 = stale;
        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
        let (timestamp, _) = context.active_filters.lock().unwrap()[&filter_id].clone();
        assert!(
            timestamp >= before_poll,
            "the poll must refresh the filter's timestamp"
        );
    }

    /// A poll that fails leaves its blocks for the next poll instead of skipping them.
    #[tokio::test]
    async fn failed_filter_poll_does_not_advance_the_filter() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        add_head_block(&storage, 1, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call("eth_newFilter", json!([{"address": address}])),
            context.clone(),
        )
        .await
        .unwrap();

        // Block 2 is the head before its receipts are stored, so reading its logs fails.
        let (block, receipts) = head_block(2, 1);
        let hash = add_head_without_receipts(&storage, block).await;
        let failed = map_http_requests(
            &rpc_call("eth_getFilterChanges", json!([id])),
            context.clone(),
        )
        .await;
        assert!(failed.is_err(), "the poll should fail: {failed:?}");

        storage.add_receipts(hash, receipts).await.unwrap();
        assert_eq!(poll_log_blocks(&context, &id).await, vec![2]);
        assert_eq!(poll_log_blocks(&context, &id).await, Vec::<u64>::new());
    }

    /// The block numbers of the logs `eth_getFilterLogs` returns.
    async fn filter_log_blocks(context: &crate::rpc::RpcApiContext, id: &Value) -> Vec<u64> {
        let logs = map_http_requests(&rpc_call("eth_getFilterLogs", json!([id])), context.clone())
            .await
            .unwrap();
        logs.as_array()
            .unwrap()
            .iter()
            .map(|log| {
                u64::from_str_radix(
                    log["blockNumber"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("0x"),
                    16,
                )
                .unwrap()
            })
            .collect()
    }

    /// eth_getFilterLogs answers with every matching log over the filter's range, the
    /// blocks before the filter was created too, and does not move its poll position.
    #[tokio::test]
    async fn filter_logs_return_every_matching_log_in_range() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        storage.update_earliest_block_number(0).await.unwrap();
        add_head_block(&storage, 0, 1).await;
        add_head_block(&storage, 1, 1).await;
        add_head_block(&storage, 2, 2).await;
        add_head_block(&storage, 3, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call(
                "eth_newFilter",
                json!([{"address": address, "fromBlock": "0x1"}]),
            ),
            context.clone(),
        )
        .await
        .unwrap();

        assert_eq!(filter_log_blocks(&context, &id).await, vec![1, 3]);
        add_head_block(&storage, 4, 1).await;
        assert_eq!(filter_log_blocks(&context, &id).await, vec![1, 3, 4]);
        assert_eq!(poll_log_blocks(&context, &id).await, vec![4]);
        assert_eq!(filter_log_blocks(&context, &id).await, vec![1, 3, 4]);
    }

    /// A block filter has no logs, so, like an unknown id, it is not found.
    #[tokio::test]
    async fn filter_logs_reject_block_filters_and_unknown_ids() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let block_filter =
            map_http_requests(&rpc_call("eth_newBlockFilter", json!([])), context.clone())
                .await
                .unwrap();
        for id in [block_filter, json!("0x1234")] {
            let result =
                map_http_requests(&rpc_call("eth_getFilterLogs", json!([id])), context.clone())
                    .await;
            assert!(
                matches!(result, Err(crate::utils::RpcErr::BadParams(_))),
                "{id} gave {result:?}"
            );
        }
    }

    /// A filter by `blockHash` is created, and eth_getFilterLogs answers with that
    /// block's logs only.
    #[tokio::test]
    async fn filter_logs_by_block_hash() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        storage.update_earliest_block_number(0).await.unwrap();
        for number in 0..=3 {
            add_head_block(&storage, number, 1).await;
        }
        let context = default_context_with_storage(storage.clone()).await;
        let block_two = storage.get_canonical_block_hash(2).await.unwrap().unwrap();
        let address = format!("{:#x}", ethrex_common::H160::from_low_u64_be(1));
        let id = map_http_requests(
            &rpc_call(
                "eth_newFilter",
                json!([{"address": address, "blockHash": format!("{block_two:#x}")}]),
            ),
            context.clone(),
        )
        .await
        .unwrap();

        assert_eq!(filter_log_blocks(&context, &id).await, vec![2]);
        add_head_block(&storage, 4, 1).await;
        assert_eq!(filter_log_blocks(&context, &id).await, vec![2]);
    }

    #[tokio::test]
    async fn active_filters_enforces_max_cap_and_evicts_expired_entries_first() {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        add_head_block(&storage, 0, 1).await;
        let context = default_context_with_storage(storage.clone()).await;

        // Fill active_filters to capacity with fresh entries.
        let now = Instant::now();
        {
            let mut guard = context.active_filters.lock().unwrap();
            for i in 0..MAX_ACTIVE_FILTERS as u64 {
                guard.insert(
                    i,
                    (
                        now,
                        PollableFilter {
                            last_block_number: 0,
                            kind: FilterKind::Blocks {
                                last_block_hash: Default::default(),
                            },
                        },
                    ),
                );
            }
        }

        // All three filter-creation endpoints must reject with LimitExceeded when full.
        for (method, params) in [
            ("eth_newFilter", json!([{}])),
            ("eth_newBlockFilter", json!([])),
            ("eth_newPendingTransactionFilter", json!([])),
        ] {
            let err = map_http_requests(&rpc_call(method, params), context.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(err, RpcErr::LimitExceeded(_)),
                "{method} must reject with LimitExceeded when full, got {err:?}"
            );
        }
        assert_eq!(
            context.active_filters.lock().unwrap().len(),
            MAX_ACTIVE_FILTERS
        );

        // Age one entry past FILTER_DURATION: the next creation must prune it and succeed.
        {
            let mut guard = context.active_filters.lock().unwrap();
            if let Some(entry) = guard.get_mut(&0) {
                entry.0 = now - FILTER_DURATION - Duration::from_secs(1);
            }
        }
        let created =
            map_http_requests(&rpc_call("eth_newBlockFilter", json!([])), context.clone())
                .await
                .expect("evicting an expired filter must free a slot");
        assert!(created.is_string());
        let guard = context.active_filters.lock().unwrap();
        assert_eq!(guard.len(), MAX_ACTIVE_FILTERS);
        assert!(
            !guard.contains_key(&0),
            "expired entry 0 must have been pruned"
        );
    }

    /// Makes `count` new blocks on top of `parent` the canonical chain, dropping any
    /// canonical block above `parent`, and returns their headers, oldest first. Blocks with
    /// the same parent and different `fork`s differ.
    async fn extend_chain(
        storage: &Store,
        parent: &BlockHeader,
        count: usize,
        fork: u8,
    ) -> Vec<BlockHeader> {
        let mut headers: Vec<BlockHeader> = Vec::new();
        for _ in 0..count {
            let parent = headers.last().unwrap_or(parent);
            let header = BlockHeader {
                number: parent.number + 1,
                parent_hash: parent.hash(),
                extra_data: vec![fork].into(),
                ..Default::default()
            };
            storage
                .add_block(Block::new(header.clone(), BlockBody::empty()))
                .await
                .unwrap();
            headers.push(header);
        }
        let canonical = headers.iter().map(|h| (h.number, h.hash())).collect();
        let head = headers.last().unwrap();
        storage
            .forkchoice_update(canonical, head.number, head.hash(), None, None)
            .await
            .unwrap();
        headers
    }

    /// A store whose canonical chain is a genesis block and `count` blocks on top of it, and
    /// the headers of them all, by number.
    async fn chain_of(count: usize) -> (Store, Vec<BlockHeader>) {
        let storage = Store::new("in-mem", EngineType::InMemory).unwrap();
        let genesis = BlockHeader::default();
        add_head_without_receipts(&storage, Block::new(genesis.clone(), BlockBody::empty())).await;
        let mut headers = vec![genesis];
        if count > 0 {
            headers.extend(extend_chain(&storage, &headers[0], count, 0).await);
        }
        (storage, headers)
    }

    async fn new_block_filter(context: &crate::rpc::RpcApiContext) -> Value {
        map_http_requests(&rpc_call("eth_newBlockFilter", json!([])), context.clone())
            .await
            .unwrap()
    }

    async fn poll_blocks(context: &crate::rpc::RpcApiContext, id: &Value) -> Result<Value, RpcErr> {
        map_http_requests(
            &rpc_call("eth_getFilterChanges", json!([id])),
            context.clone(),
        )
        .await
    }

    fn block_hashes(headers: &[BlockHeader]) -> Value {
        headers
            .iter()
            .map(|header| json!(format!("{:#x}", header.hash())))
            .collect()
    }

    /// A reorg to another block of the same height reports that block, once.
    #[tokio::test]
    async fn block_filter_reports_a_reorg_at_the_same_height() {
        let (storage, chain) = chain_of(3).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        let new = extend_chain(&storage, &chain[2], 1, 1).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
    }

    /// A reorg to a chain with a lower head reports that chain's new blocks, and the blocks
    /// added to it later.
    #[tokio::test]
    async fn block_filter_reports_a_reorg_to_a_lower_height() {
        let (storage, chain) = chain_of(5).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        let new = extend_chain(&storage, &chain[2], 1, 1).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
        let later = extend_chain(&storage, &new[0], 3, 1).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&later)
        );
    }

    /// A reorg several blocks deep reports every block after the common ancestor, oldest
    /// first, those at heights already reported included.
    #[tokio::test]
    async fn block_filter_reports_a_deep_reorg_from_the_common_ancestor() {
        let (storage, chain) = chain_of(6).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        let new = extend_chain(&storage, &chain[2], 6, 1).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
    }

    /// A head moved back to an ancestor of the last reported block adds no block.
    #[tokio::test]
    async fn block_filter_reports_nothing_when_the_head_moves_back() {
        let (storage, chain) = chain_of(5).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        storage
            .forkchoice_update(vec![], 3, chain[3].hash(), None, None)
            .await
            .unwrap();
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
        let new = extend_chain(&storage, &chain[3], 1, 1).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
    }

    /// With no new block since the last poll, a poll reports nothing.
    #[tokio::test]
    async fn block_filter_reports_each_new_block_once() {
        let (storage, chain) = chain_of(1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
        let new = extend_chain(&storage, &chain[1], 2, 0).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
    }

    /// The reorg walk's limit does not cap how many new blocks a poll reports, with no
    /// reorg or after a short one.
    #[tokio::test]
    async fn block_filter_reports_more_new_blocks_than_the_reorg_limit() {
        let (storage, chain) = chain_of(1).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        let new = extend_chain(&storage, &chain[1], MAX_LOGS_ROUTE_BLOCKS + 72, 0).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
    }

    /// After a one-block reorg, every new block is reported however many there are.
    #[tokio::test]
    async fn block_filter_reports_a_short_reorg_with_many_new_blocks() {
        let (storage, chain) = chain_of(3).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        let new = extend_chain(&storage, &chain[2], MAX_LOGS_ROUTE_BLOCKS + 72, 1).await;
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&new)
        );
    }

    /// A reorg of exactly the walk's limit is reported whole. One block deeper, only the
    /// new head is, and nothing if it is below the last reported block, as for `logs`
    /// subscriptions. The filter then goes on from the new head.
    #[tokio::test]
    async fn block_filter_reorg_walk_is_bounded() {
        let limit = MAX_LOGS_ROUTE_BLOCKS;
        for (depth, added, reported) in [
            (limit, limit, limit),
            (limit + 1, limit + 1, 1),
            (limit + 1, limit, 0),
        ] {
            let (storage, chain) = chain_of(depth + 1).await;
            let context = default_context_with_storage(storage.clone()).await;
            let id = new_block_filter(&context).await;

            let new = extend_chain(&storage, &chain[1], added, 1).await;
            assert_eq!(
                poll_blocks(&context, &id).await.unwrap(),
                block_hashes(&new[added - reported..]),
                "{depth} blocks replaced by {added}"
            );
            let later = extend_chain(&storage, new.last().unwrap(), 1, 1).await;
            assert_eq!(
                poll_blocks(&context, &id).await.unwrap(),
                block_hashes(&later)
            );
        }
    }

    /// When a header on the way to the common ancestor is not stored, only a new head not
    /// below the last reported block is reported.
    #[tokio::test]
    async fn block_filter_reports_the_head_when_an_ancestor_is_missing() {
        for (added, reported) in [(3, 1), (2, 0)] {
            let (storage, chain) = chain_of(1).await;
            // Block 4, whose parent is not stored, is the head the filter starts from.
            let unknown_parent = BlockHeader {
                number: 3,
                ..Default::default()
            };
            extend_chain(&storage, &unknown_parent, 1, 0).await;
            let context = default_context_with_storage(storage.clone()).await;
            let id = new_block_filter(&context).await;

            let new = extend_chain(&storage, &chain[1], added, 1).await;
            assert_eq!(
                poll_blocks(&context, &id).await.unwrap(),
                block_hashes(&new[added - reported..]),
                "{added} blocks added"
            );
            assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
        }
    }

    /// A poll that fails leaves its blocks for the next poll instead of skipping them.
    #[tokio::test]
    async fn failed_block_filter_poll_does_not_advance_the_filter() {
        let (storage, _) = chain_of(0).await;
        let context = default_context_with_storage(storage.clone()).await;
        let id = new_block_filter(&context).await;

        // Block 2 is the head while block 1's canonical hash cannot be decoded.
        let write_canonical = |value: Vec<u8>| {
            storage
                .write(CANONICAL_BLOCK_HASHES, 1u64.to_le_bytes().to_vec(), value)
                .unwrap()
        };
        write_canonical(vec![0xff]);
        let first = BlockHeader {
            number: 1,
            ..Default::default()
        };
        let second = extend_chain(&storage, &first, 1, 0).await;
        let failed = poll_blocks(&context, &id).await;
        assert!(failed.is_err(), "the poll should fail: {failed:?}");

        write_canonical(first.hash().encode_to_vec());
        assert_eq!(
            poll_blocks(&context, &id).await.unwrap(),
            block_hashes(&[first, second[0].clone()])
        );
        assert_eq!(poll_blocks(&context, &id).await.unwrap(), json!([]));
    }
}
