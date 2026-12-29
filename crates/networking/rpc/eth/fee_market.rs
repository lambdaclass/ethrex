use std::sync::Arc;

use ethrex_blockchain::payload::calc_gas_limit;
#[cfg(test)]
use ethrex_common::types::Block;
use ethrex_common::{
    U256,
    constants::GAS_PER_BLOB,
    types::{
        BlockHash, BlockHeader, BlockNumber, ChainConfig, ELASTICITY_MULTIPLIER, Fork,
        ForkBlobSchedule, Receipt, Transaction, blob_base_fee, calc_excess_blob_gas,
        calculate_base_fee_per_blob_gas, calculate_base_fee_per_gas,
    },
};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    cache::{FeeHistoryBlockEntry, RpcResultCache, map_each_in_order},
    eth::{
        block::{get_block_body, no_blob_base_fee, pruned_history, run_scan},
        capabilities::oldest_block_with_receipts,
    },
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler, record_rpc_call},
    types::block_identifier::BlockIdentifier,
    utils::{RpcErr, RpcRequest, parse_json_hex},
};
use ethrex_storage::Store;

// Those are some offspec constants
const MAX_PERCENTILE_ARRAY_LEN: usize = 128;
const MAX_BLOCK_COUNT: u64 = 1024;

/// Most blocks a fee history answered in place, on the async worker, from kept per-block
/// entries may span: checking them costs a canonical hash read each.
const MAX_IN_PLACE_BLOCKS: u64 = 256;
/// Most reward values a fee history answered in place may hold, so formatting them stays
/// cheap enough for an async worker.
const MAX_IN_PLACE_REWARDS: u64 = 2048;
/// Fewest blocks missing from the cache for which their entries are built in parallel.
const PARALLEL_FILL_MIN_BLOCKS: usize = 16;

/// Gives the operator fee per gas an L2 charged in the block with a hash, or `None` while the
/// block's fee config is not stored. Called from blocking threads only, so it may block.
pub type OperatorFeeLookup = Arc<dyn Fn(BlockHash) -> Result<Option<u64>, RpcErr> + Send + Sync>;

#[derive(Clone, Debug)]
pub struct FeeHistoryRequest {
    pub block_count: u64,
    pub newest_block: BlockIdentifier,
    pub reward_percentiles: Vec<f64>,
}

#[derive(Serialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FeeHistoryResponse {
    pub oldest_block: String,
    pub base_fee_per_gas: Vec<String>,
    pub base_fee_per_blob_gas: Vec<String>,
    pub gas_used_ratio: Vec<f64>,
    pub blob_gas_used_ratio: Vec<f64>,
    pub reward: Vec<Vec<String>>,
}

// Implemented by reading:
// - https://github.com/ethereum/EIPs/blob/master/EIPS/eip-4844.md
// - https://ethereum.github.io/execution-apis/api-documentation/
// - https://github.com/ethereum/go-ethereum/blob/master/eth/gasprice/feehistory.go
impl RpcHandler for FeeHistoryRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<FeeHistoryRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 3 {
            return Err(RpcErr::BadParams(format!(
                "Expected 3 params, got {}",
                params.len()
            )));
        };
        let block_count: u64 = parse_json_hex(&params[0]).map_err(RpcErr::BadParams)?;
        // NOTE: This check is offspec
        if block_count > MAX_BLOCK_COUNT {
            return Err(RpcErr::BadParams(
                "Too large block_count parameter".to_owned(),
            ));
        }
        let rp: Vec<f64> = serde_json::from_str(params[2].get())?;
        // NOTE: This check is offspec
        if rp.len() > MAX_PERCENTILE_ARRAY_LEN {
            return Err(RpcErr::BadParams(format!(
                "Wrong size reward_percentiles parameter, must be {MAX_PERCENTILE_ARRAY_LEN} at max"
            )));
        }
        // Restric them to be monotnically increasing and in the range [0.0; 100.0]
        let mut ok = rp.iter().all(|a| *a >= 0.0 && *a <= 100.0);
        ok &= rp.windows(2).all(|w| w[0] <= w[1]);
        if !ok {
            return Err(RpcErr::BadParams(
                "Wrong reward_percentiles parameter".to_owned(),
            ));
        }

        Ok(FeeHistoryRequest {
            block_count,
            newest_block: BlockIdentifier::parse_param(&params[1], 0)?,
            reward_percentiles: rp,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.fee_history(&context, None, response_to_value).await
    }
}

fn response_to_value(response: FeeHistoryResponse) -> Result<Value, RpcErr> {
    serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
}

impl RawRpcHandler for FeeHistoryRequest {
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        self.fee_history(context, None, |response| RpcOutput::serialize(&response))
            .await
    }
}

impl FeeHistoryRequest {
    /// [`RpcHandler::call`] on an L2, where the operator fee `operator_fee` gives for a block
    /// comes out of the tips of its transactions.
    ///
    /// The rewards kept in `context`'s cache depend on that fee, so an L2 must answer every
    /// `eth_feeHistory` through here.
    pub async fn call_on_l2(
        req: &RpcRequest,
        context: RpcApiContext,
        operator_fee: OperatorFeeLookup,
    ) -> Result<Value, RpcErr> {
        let request = Self::parse(&req.params)?;
        record_rpc_call(
            req,
            Box::pin(async move {
                request
                    .fee_history(&context, Some(operator_fee), response_to_value)
                    .await
            }),
        )
        .await
    }

    /// The request's fee history, handed to `finish`.
    ///
    /// Each block's fields are kept by its hash (see [`crate::cache`]), its rewards' sorted
    /// fees too once asked for. A short history all of whose blocks are kept is answered in
    /// place. Any other history of more than one block, or with rewards, is read, computed
    /// and finished on a blocking thread once a scan permit is free, so its header and
    /// body reads, its sorts and its serialization stay off the async workers; there the
    /// entries missing are built, in parallel when many are, and kept.
    ///
    /// `operator_fee` is given on an L2 only.
    async fn fee_history<T: Send + 'static>(
        &self,
        context: &RpcApiContext,
        operator_fee: Option<OperatorFeeLookup>,
        finish: fn(FeeHistoryResponse) -> Result<T, RpcErr>,
    ) -> Result<T, RpcErr> {
        let storage = &context.storage;
        debug!(
            "Requested fee history for {} blocks starting from {}",
            self.block_count, self.newest_block
        );

        if self.block_count == 0 {
            return finish(FeeHistoryResponse::default());
        }

        let (start_block, end_block) = get_range(
            storage,
            self.block_count,
            &self.newest_block,
            !self.reward_percentiles.is_empty(),
        )
        .await?;
        if let Some(response) = in_place_fee_history(
            storage,
            &context.result_cache,
            start_block,
            end_block,
            &self.reward_percentiles,
            context.gas_ceil,
        )? {
            return finish(response);
        }
        let inline = start_block == end_block && self.reward_percentiles.is_empty();
        let mut retried = false;
        loop {
            let fill = FeeHistoryFill {
                storage: storage.clone(),
                cache: context.result_cache.clone(),
                start_block,
                end_block,
                reward_percentiles: self.reward_percentiles.clone(),
                gas_ceil: context.gas_ceil,
                operator_fee: operator_fee.clone(),
            };
            let missing_body =
                match run_scan(context, inline, move || Ok(fill.run()?.map(finish))).await? {
                    Ok(output) => return output,
                    Err(block_number) => block_number,
                };
            // Read as `get_block_body` reads a body it cannot find: pruned history is an
            // error, and backfill may have stored it since, which a second scan then sees.
            if retried || get_block_body(storage, missing_body).await?.is_none() {
                return Err(RpcErr::Internal(format!(
                    "Could not get body for block {missing_body}"
                )));
            }
            retried = true;
        }
    }
}

/// The fee history of blocks `start_block..=end_block` if every block's entry is kept, with
/// its sorted fees when `reward_percentiles` asks for rewards, and the history is short
/// enough to answer in place; `None` otherwise, for the full computation to answer.
fn in_place_fee_history(
    storage: &Store,
    cache: &RpcResultCache,
    start_block: BlockNumber,
    end_block: BlockNumber,
    reward_percentiles: &[f64],
    gas_ceil: u64,
) -> Result<Option<FeeHistoryResponse>, RpcErr> {
    let block_count = end_block - start_block + 1;
    let rewards = block_count.saturating_mul(reward_percentiles.len() as u64);
    if block_count > MAX_IN_PLACE_BLOCKS || rewards > MAX_IN_PLACE_REWARDS {
        return Ok(None);
    }
    let need_rewards = !reward_percentiles.is_empty();
    let mut entries = Vec::with_capacity(block_count as usize);
    let mut end_hash = None;
    for block_number in start_block..=end_block {
        let Some(hash) = storage.get_canonical_block_hash_sync(block_number)? else {
            return Ok(None);
        };
        let Some(entry) = cache
            .cached_fee_history(&hash)
            .filter(|entry| !need_rewards || entry.sorted_priority_fees.is_some())
        else {
            return Ok(None);
        };
        entries.push(entry);
        end_hash = Some(hash);
    }
    let Some(end_header) = end_hash
        .map(|hash| storage.get_block_header_by_hash(hash))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    fee_history_response(
        &storage.get_chain_config(),
        start_block,
        &entries,
        &end_header,
        reward_percentiles,
        gas_ceil,
    )
    .map(Some)
}

/// The blocks a fee history covers and what it needs to compute it from the cache, filling
/// what the cache misses, on any thread.
struct FeeHistoryFill {
    storage: Store,
    cache: Arc<RpcResultCache>,
    start_block: BlockNumber,
    end_block: BlockNumber,
    reward_percentiles: Vec<f64>,
    gas_ceil: u64,
    operator_fee: Option<OperatorFeeLookup>,
}

impl FeeHistoryFill {
    /// The fee history of blocks `start_block..=end_block`, or the first block whose body
    /// the rewards need and the store does not hold, as [`FeeHistoryScan::run`] gives
    /// them. Each block's entry is taken from the cache when kept, with its sorted fees if
    /// rewards are asked for, and otherwise read, on the build pool when many are, and
    /// kept once final. Reads the store on the calling thread, so call from a blocking
    /// context.
    fn run(self) -> Result<Result<FeeHistoryResponse, BlockNumber>, RpcErr> {
        let Self {
            storage,
            cache,
            start_block,
            end_block,
            reward_percentiles,
            gas_ceil,
            operator_fee,
        } = self;
        let config = storage.get_chain_config();
        let need_rewards = !reward_percentiles.is_empty();
        let mut blocks = Vec::with_capacity((end_block - start_block + 1) as usize);
        let mut missing = Vec::new();
        for block_number in start_block..=end_block {
            let hash = storage.get_canonical_block_hash_sync(block_number)?;
            let kept = hash
                .and_then(|hash| cache.cached_fee_history(&hash))
                .filter(|entry| !need_rewards || entry.sorted_priority_fees.is_some());
            if kept.is_none() {
                missing.push((block_number, hash));
            }
            blocks.push((hash, kept));
        }
        let mut built = map_each_in_order(
            &missing,
            PARALLEL_FILL_MIN_BLOCKS,
            |&(block_number, hash)| {
                fee_history_entry(
                    &storage,
                    &config,
                    block_number,
                    hash,
                    need_rewards,
                    operator_fee.as_ref(),
                )
            },
        )
        .into_iter();
        // In block order, so the first block that cannot be read is the one reported.
        let mut entries = Vec::with_capacity(blocks.len());
        let mut end_hash = None;
        for (hash, kept) in blocks {
            let entry = match kept {
                Some(entry) => entry,
                None => {
                    let Some(entry) = built.next() else {
                        return Err(RpcErr::Internal("Fee history entry not built".to_string()));
                    };
                    let (hash, entry, is_final) = match entry? {
                        Ok(built) => built,
                        Err(block_number) => return Ok(Err(block_number)),
                    };
                    let entry = Arc::new(entry);
                    if is_final {
                        cache.insert_fee_history(hash, entry.clone());
                    }
                    entry
                }
            };
            entries.push(entry);
            end_hash = hash;
        }
        let end_header = end_hash
            .map(|hash| storage.get_block_header_by_hash(hash))
            .transpose()?
            .flatten()
            .ok_or_else(|| missing_header(end_block))?;
        fee_history_response(
            &config,
            start_block,
            &entries,
            &end_header,
            &reward_percentiles,
            gas_ceil,
        )
        .map(Ok)
    }
}

fn missing_header(block_number: BlockNumber) -> RpcErr {
    RpcErr::Internal(format!("Could not get header for block {block_number}"))
}

/// The receipts of block `block_number`, whose hash is `hash`, one for each of its `tx_count`
/// transactions.
fn block_receipts(
    storage: &Store,
    block_number: BlockNumber,
    hash: BlockHash,
    tx_count: usize,
) -> Result<Vec<Receipt>, RpcErr> {
    let receipts = storage.get_receipts_for_block_sync(&hash)?;
    if receipts.len() != tx_count {
        return Err(RpcErr::Internal(format!(
            "Expected {tx_count} receipts for block {block_number}, got {}",
            receipts.len()
        )));
    }
    Ok(receipts)
}

/// The fee history entry of block `block_number`, whose canonical hash is `hash`, read from
/// its header and, when `need_rewards`, from its body and receipts, with its hash and whether
/// it is final; or the block's number when its body is needed and not stored.
///
/// The operator fee is taken as `0` for a block whose fee config is not stored, such as one
/// synced from L1. The config can still be stored later, so that entry is not final.
fn fee_history_entry(
    storage: &Store,
    config: &ChainConfig,
    block_number: BlockNumber,
    hash: Option<BlockHash>,
    need_rewards: bool,
    operator_fee: Option<&OperatorFeeLookup>,
) -> Result<Result<(BlockHash, FeeHistoryBlockEntry, bool), BlockNumber>, RpcErr> {
    let header = match hash {
        Some(hash) => storage.get_block_header_by_hash(hash)?,
        None => None,
    };
    let (Some(hash), Some(header)) = (hash, header) else {
        return Err(missing_header(block_number));
    };
    let blob_schedule_opt = config.get_fork_blob_schedule(header.timestamp);
    let max_blob_gas_per_block = blob_schedule_opt.map(|schedule| schedule.max * GAS_PER_BLOB);
    let blob_gas_used_ratio = match (header.blob_gas_used, max_blob_gas_per_block) {
        (Some(blob_gas_used), Some(max_blob_gas)) => blob_gas_used as f64 / max_blob_gas as f64,
        _ => 0.0,
    };
    let base_fee_per_gas = header.base_fee_per_gas.unwrap_or_default();
    let mut is_final = true;
    let sorted_priority_fees = if need_rewards {
        let Some(body) = storage.get_block_body_by_hash_sync(hash)? else {
            return Ok(Err(block_number));
        };
        let receipts = block_receipts(storage, block_number, hash, body.transactions.len())?;
        let operator_fee_per_gas = match operator_fee {
            Some(operator_fee) if !body.transactions.is_empty() => {
                let stored = operator_fee(hash)?;
                is_final = stored.is_some();
                stored.unwrap_or_default()
            }
            _ => 0,
        };
        let fees = sorted_priority_fees(
            &body.transactions,
            &receipts,
            base_fee_per_gas,
            operator_fee_per_gas,
        );
        Some(fees.into())
    } else {
        None
    };
    Ok(Ok((
        hash,
        FeeHistoryBlockEntry {
            base_fee_per_gas,
            base_fee_per_blob_gas: blob_base_fee(&header, config).ok_or_else(no_blob_base_fee)?,
            gas_used_ratio: header.gas_used as f64 / header.gas_limit as f64,
            blob_gas_used_ratio,
            sorted_priority_fees,
        },
        is_final,
    )))
}

/// The fee history of the blocks from `oldest_block` whose `entries` are given in order,
/// with the fees projected for the block after `end_header`'s, the last of them.
fn fee_history_response(
    config: &ChainConfig,
    oldest_block: BlockNumber,
    entries: &[Arc<FeeHistoryBlockEntry>],
    end_header: &BlockHeader,
    reward_percentiles: &[f64],
    gas_ceil: u64,
) -> Result<FeeHistoryResponse, RpcErr> {
    let blob_schedule = config.get_fork_blob_schedule(end_header.timestamp);
    let fork = config.get_fork(end_header.timestamp);
    let (next_base_fee_per_gas, next_base_fee_per_blob_gas) =
        project_next_block_base_fee_values(end_header, blob_schedule, fork, gas_ceil)?;
    let u64_to_hex_str = |x: u64| format!("0x{x:x}");
    let u256_to_hex_str = |x: U256| format!("{x:#x}");
    let reward = if reward_percentiles.is_empty() {
        Vec::new()
    } else {
        entries
            .iter()
            .map(|entry| {
                let fees = entry.sorted_priority_fees.as_deref().unwrap_or_default();
                rewards_at_percentiles(fees, reward_percentiles)
                    .into_iter()
                    .map(u256_to_hex_str)
                    .collect()
            })
            .collect()
    };
    Ok(FeeHistoryResponse {
        oldest_block: u64_to_hex_str(oldest_block),
        base_fee_per_gas: entries
            .iter()
            .map(|entry| entry.base_fee_per_gas)
            .chain(std::iter::once(next_base_fee_per_gas))
            .map(u64_to_hex_str)
            .collect(),
        base_fee_per_blob_gas: entries
            .iter()
            .map(|entry| entry.base_fee_per_blob_gas)
            .chain(std::iter::once(next_base_fee_per_blob_gas))
            .map(u256_to_hex_str)
            .collect(),
        gas_used_ratio: entries.iter().map(|entry| entry.gas_used_ratio).collect(),
        blob_gas_used_ratio: entries
            .iter()
            .map(|entry| entry.blob_gas_used_ratio)
            .collect(),
        reward,
    })
}

/// The effective priority fees of `transactions` in a block whose base fee is
/// `base_fee_per_gas`, sorted, each with the gas used by the transactions up to and including
/// its own in that order. `receipts` are the block's, one per transaction.
///
/// They are what the coinbase is paid per gas: an L2 takes its `operator_fee_per_gas` out of
/// the fee cap along with the base fee, and its privileged transactions pay no fees. On an L1
/// the operator fee is `0`.
pub fn sorted_priority_fees(
    transactions: &[Transaction],
    receipts: &[Receipt],
    base_fee_per_gas: u64,
    operator_fee_per_gas: u64,
) -> Vec<(U256, u64)> {
    let effective_base_fee =
        U256::from(base_fee_per_gas).saturating_add(U256::from(operator_fee_per_gas));
    let mut previous_cumulative_gas = 0;
    let mut fees: Vec<(U256, u64)> = transactions
        .iter()
        .zip(receipts)
        .map(|(tx, receipt)| {
            let gas_used = receipt
                .cumulative_gas_used
                .saturating_sub(previous_cumulative_gas);
            previous_cumulative_gas = receipt.cumulative_gas_used;
            let fee = if tx.is_privileged() {
                U256::zero()
            } else {
                tx.gas_tip_cap()
                    .min(tx.gas_fee_cap().saturating_sub(effective_base_fee))
            };
            (fee, gas_used)
        })
        .collect();
    fees.sort_unstable();
    let mut total_gas: u64 = 0;
    for (_, gas) in &mut fees {
        total_gas = total_gas.saturating_add(*gas);
        *gas = total_gas;
    }
    fees
}

/// The fee at each of `percentiles` of the gas a block used, from its [`sorted_priority_fees`]:
/// the lowest fee such that the transactions paying it or less used that share of the gas.
/// `0` for a block without transactions.
pub fn rewards_at_percentiles(fees: &[(U256, u64)], percentiles: &[f64]) -> Vec<U256> {
    let (highest_fee, total_gas) = fees.last().copied().unwrap_or_default();
    percentiles
        .iter()
        .map(|percentile| {
            let gas_threshold = (total_gas as f64 * percentile / 100.0) as u64;
            let index = fees.partition_point(|(_, gas)| *gas < gas_threshold);
            fees.get(index).map_or(highest_fee, |(fee, _)| *fee)
        })
        .collect()
}

/// The blocks a fee history covers and what it needs to compute it, on any thread: the
/// computation without the cache, which the cached one must match.
#[cfg(test)]
struct FeeHistoryScan {
    storage: Store,
    config: ChainConfig,
    start_block: BlockNumber,
    end_block: BlockNumber,
    reward_percentiles: Vec<f64>,
    gas_ceil: u64,
}

#[cfg(test)]
impl FeeHistoryScan {
    /// The fee history of blocks `start_block..=end_block`, or the first block whose body
    /// the rewards need and the store does not hold. Reads the store on the calling thread.
    fn run(self) -> Result<Result<FeeHistoryResponse, BlockNumber>, RpcErr> {
        let Self {
            storage,
            config,
            start_block,
            end_block,
            reward_percentiles,
            gas_ceil,
        } = self;
        let oldest_block = start_block;
        let block_count = (end_block - start_block + 1) as usize;
        let mut base_fee_per_gas = vec![0_u64; block_count + 1];
        let mut base_fee_per_blob_gas = vec![U256::zero(); block_count + 1];
        let mut gas_used_ratio = vec![0_f64; block_count];
        let mut blob_gas_used_ratio = vec![0_f64; block_count];
        let mut reward = Vec::<Vec<U256>>::with_capacity(block_count);

        for block_number in start_block..=end_block {
            let idx: usize = (block_number - start_block) as usize;
            let header = storage
                .get_block_header(block_number)?
                .ok_or(RpcErr::Internal(format!(
                    "Could not get header for block {block_number}"
                )))?;

            let blob_schedule_opt = config.get_fork_blob_schedule(header.timestamp);
            let max_blob_gas_per_block =
                blob_schedule_opt.map(|schedule| schedule.max * GAS_PER_BLOB);
            let blob_gas_used_r = match (header.blob_gas_used, max_blob_gas_per_block) {
                (Some(blob_gas_used), Some(max_blob_gas)) => {
                    blob_gas_used as f64 / max_blob_gas as f64
                }
                _ => 0.0,
            };

            let fork = config.get_fork(header.timestamp);

            let blob_base_fee = blob_base_fee(&header, &config).ok_or_else(no_blob_base_fee)?;

            base_fee_per_gas[idx] = header.base_fee_per_gas.unwrap_or_default();
            base_fee_per_blob_gas[idx] = blob_base_fee;
            gas_used_ratio[idx] = header.gas_used as f64 / header.gas_limit as f64;
            blob_gas_used_ratio[idx] = blob_gas_used_r;

            if block_number == end_block {
                (base_fee_per_gas[idx + 1], base_fee_per_blob_gas[idx + 1]) =
                    project_next_block_base_fee_values(&header, blob_schedule_opt, fork, gas_ceil)?;
            }
            // Only the rewards need the block's transactions, so its body is read
            // only when percentiles are requested.
            if !reward_percentiles.is_empty() {
                let body = match storage.get_canonical_block_hash_sync(block_number)? {
                    Some(block_hash) => storage.get_block_body_by_hash_sync(block_hash)?,
                    None => None,
                };
                let Some(body) = body else {
                    return Ok(Err(block_number));
                };
                let receipts = storage.get_receipts_for_block_sync(&header.hash())?;
                reward.push(calculate_percentiles_for_block(
                    Block::new(header, body),
                    &receipts,
                    &reward_percentiles,
                ));
            }
        }

        let u64_to_hex_str = |x: u64| format!("0x{x:x}");
        let u256_to_hex_str = |x: U256| format!("{x:#x}");
        Ok(Ok(FeeHistoryResponse {
            oldest_block: u64_to_hex_str(oldest_block),
            base_fee_per_gas: base_fee_per_gas.into_iter().map(u64_to_hex_str).collect(),
            base_fee_per_blob_gas: base_fee_per_blob_gas
                .into_iter()
                .map(u256_to_hex_str)
                .collect(),
            gas_used_ratio,
            blob_gas_used_ratio,
            reward: reward
                .into_iter()
                .map(|v| v.into_iter().map(u256_to_hex_str).collect())
                .collect(),
        }))
    }
}

// Project base_fee_per_gas and base_fee_per_blob_gas of next block, from provided block
fn project_next_block_base_fee_values(
    header: &BlockHeader,
    schedule: Option<ForkBlobSchedule>,
    fork: Fork,
    gas_ceil: u64,
) -> Result<(u64, U256), RpcErr> {
    // NOTE: Given that this client supports the Paris fork and later versions, we are sure that the next block
    // will have the London update active, so the base fee calculation makes sense
    // Geth performs a validation for this case:
    // -> https://github.com/ethereum/go-ethereum/blob/master/eth/gasprice/feehistory.go#L93
    let next_gas_limit = calc_gas_limit(header.gas_limit, gas_ceil);
    let base_fee_per_gas = calculate_base_fee_per_gas(
        next_gas_limit,
        header.gas_limit,
        header.gas_used,
        header.base_fee_per_gas.unwrap_or_default(),
        ELASTICITY_MULTIPLIER,
    )
    .ok_or_else(|| RpcErr::Internal("the next block has no valid base fee".to_owned()))?;
    let base_fee_per_blob = match schedule {
        Some(schedule) => {
            let excess_blob_gas =
                calc_excess_blob_gas(header, schedule, fork).ok_or_else(|| {
                    RpcErr::Internal("the next block has no valid excess blob gas".to_owned())
                })?;
            calculate_base_fee_per_blob_gas(excess_blob_gas, schedule.base_fee_update_fraction)
                .ok_or_else(no_blob_base_fee)?
        }
        None => U256::zero(),
    };
    Ok((base_fee_per_gas, base_fee_per_blob))
}

async fn get_range(
    storage: &Store,
    block_count: u64,
    expected_finish_block: &BlockIdentifier,
    with_rewards: bool,
) -> Result<(u64, u64), RpcErr> {
    // NOTE: The amount of blocks to retrieve is capped by MAX_BLOCK_COUNT

    // Get latest block
    let latest_block_num = storage.get_latest_block_number()?;
    // Get the expected finish block number from the parameter
    let expected_finish_block_num = expected_finish_block
        .resolve_block_number(storage)
        .await?
        .ok_or(RpcErr::Internal(
            "Could not resolve block number".to_owned(),
        ))?;
    // Calculate start and finish block numbers, considering finish block inclusion
    let finish_block_num = expected_finish_block_num.min(latest_block_num);
    let mut start_block_num = (finish_block_num + 1).saturating_sub(block_count);
    // Rewards need bodies and receipts, so they start at the earliest block with both.
    // Header fields alone are served below it.
    if with_rewards {
        let earliest = storage.get_earliest_block_number().await?;
        if start_block_num <= earliest {
            let with_receipts = oldest_block_with_receipts(storage, earliest).await?;
            // The earliest block has a body and no receipts only as a snap pivot. Without
            // either it is missing data, which reading it reports.
            let is_pivot =
                with_receipts > earliest && storage.get_block_body(earliest).await?.is_some();
            start_block_num = if is_pivot { with_receipts } else { earliest };
            if finish_block_num < start_block_num {
                return Err(pruned_history(finish_block_num, start_block_num));
            }
        }
    }

    Ok((start_block_num, finish_block_num))
}

#[cfg(test)]
fn calculate_percentiles_for_block(
    block: Block,
    receipts: &[Receipt],
    percentiles: &[f64],
) -> Vec<U256> {
    let base_fee_per_gas = block.header.base_fee_per_gas.unwrap_or_default();
    rewards_at_percentiles(
        &sorted_priority_fees(&block.body.transactions, receipts, base_fee_per_gas, 0),
        percentiles,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_utils::{add_eip1559_tx_blocks, default_context_with_storage, setup_store};

    #[test]
    fn trailing_zero_preserves_reward_percentile() {
        let params =
            serde_json::from_str(r#"["0x1","latest",[99.911714336229110,99.91171433622911]]"#)
                .unwrap();
        let request = FeeHistoryRequest::parse(&params).unwrap();
        assert_eq!(request.reward_percentiles, [99.91171433622911; 2]);
    }

    /// Receipts of `transactions` that used `gas_used` gas each, in order.
    fn receipts_using(transactions: &[Transaction], gas_used: &[u64]) -> Vec<Receipt> {
        assert_eq!(transactions.len(), gas_used.len());
        let mut cumulative_gas_used = 0;
        transactions
            .iter()
            .zip(gas_used)
            .map(|(tx, gas_used)| {
                cumulative_gas_used += gas_used;
                Receipt::new(tx.tx_type(), true, cumulative_gas_used, vec![])
            })
            .collect()
    }

    /// Receipts of `transactions` in a block at `number`, whose gas varies between them.
    fn varied_receipts(number: u64, transactions: &[Transaction]) -> Vec<Receipt> {
        let gas_used: Vec<u64> = (1..=transactions.len() as u64)
            .map(|i| 21_000 + (number * i * 7_919) % 400_000)
            .collect();
        receipts_using(transactions, &gas_used)
    }

    /// Stores [`varied_receipts`] of the canonical blocks `numbers`.
    async fn store_varied_receipts(storage: &Store, numbers: std::ops::RangeInclusive<u64>) {
        for number in numbers {
            let hash = storage
                .get_canonical_block_hash_sync(number)
                .unwrap()
                .unwrap();
            let body = storage.get_block_body(number).await.unwrap().unwrap();
            storage
                .add_receipts(hash, varied_receipts(number, &body.transactions))
                .await
                .unwrap();
        }
    }

    async fn fee_history(context: &RpcApiContext, reward_percentiles: Vec<f64>) -> Value {
        FeeHistoryRequest {
            block_count: 5,
            newest_block: BlockIdentifier::Number(5),
            reward_percentiles,
        }
        .handle(context.clone())
        .await
        .unwrap()
    }

    /// Requesting rewards adds the `reward` field and leaves every other field as
    /// it is without them, which are computed from the headers alone.
    #[tokio::test]
    async fn rewards_only_add_the_reward_field() {
        let storage = setup_store().await;
        add_eip1559_tx_blocks(&storage, 5, 10).await;
        store_varied_receipts(&storage, 1..=5).await;
        let context = default_context_with_storage(storage).await;

        let without_rewards = fee_history(&context, vec![]).await;
        let mut with_rewards = fee_history(&context, vec![25.0, 75.0]).await;

        let rewards = with_rewards
            .as_object_mut()
            .unwrap()
            .remove("reward")
            .unwrap();
        assert_eq!(rewards.as_array().unwrap().len(), 5);
        assert!(
            rewards
                .as_array()
                .unwrap()
                .iter()
                .all(|block| block.as_array().unwrap().len() == 2)
        );
        let mut without_rewards = without_rewards;
        assert_eq!(
            without_rewards
                .as_object_mut()
                .unwrap()
                .remove("reward")
                .unwrap(),
            serde_json::json!([])
        );
        assert_eq!(without_rewards, with_rewards);
        assert_eq!(without_rewards["gasUsedRatio"].as_array().unwrap().len(), 5);
    }

    /// A fee history SHALL hold each block's fields as its header has them and its rewards
    /// as its body gives them, and SHALL be serialized as the response is, byte for byte,
    /// whether computed in place or on a blocking thread.
    #[tokio::test]
    async fn fee_history_matches_the_stored_blocks() {
        let storage = setup_store().await;
        add_eip1559_tx_blocks(&storage, 5, 10).await;
        store_varied_receipts(&storage, 1..=5).await;
        let context = default_context_with_storage(storage.clone()).await;
        let percentiles = vec![10.0, 50.0, 90.0];
        for (block_count, reward_percentiles) in [
            (1, vec![]),
            (1, percentiles.clone()),
            (3, vec![]),
            (5, percentiles.clone()),
        ] {
            let request = FeeHistoryRequest {
                block_count,
                newest_block: BlockIdentifier::Number(5),
                reward_percentiles: reward_percentiles.clone(),
            };
            let RpcOutput::Raw(raw) = request.handle_raw(&context).await.unwrap() else {
                panic!("expected a serialized result");
            };
            let value = request.handle(context.clone()).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), value);
            let oldest = 6 - block_count;
            assert_eq!(value["oldestBlock"], format!("{oldest:#x}"));
            for (index, number) in (oldest..=5).enumerate() {
                let header = storage.get_block_header(number).unwrap().unwrap();
                assert_eq!(
                    value["baseFeePerGas"][index],
                    format!("{:#x}", header.base_fee_per_gas.unwrap_or_default())
                );
                assert_eq!(
                    value["gasUsedRatio"][index],
                    header.gas_used as f64 / header.gas_limit as f64
                );
                if !reward_percentiles.is_empty() {
                    let body = storage.get_block_body(number).await.unwrap().unwrap();
                    let receipts = varied_receipts(number, &body.transactions);
                    let rewards: Vec<String> = calculate_percentiles_for_block(
                        Block::new(header, body),
                        &receipts,
                        &reward_percentiles,
                    )
                    .into_iter()
                    .map(|reward| format!("{reward:#x}"))
                    .collect();
                    assert_eq!(value["reward"][index], serde_json::json!(rewards));
                }
            }
            let response: FeeHistoryResponse = {
                let scan = FeeHistoryScan {
                    storage: storage.clone(),
                    config: storage.get_chain_config(),
                    start_block: oldest,
                    end_block: 5,
                    reward_percentiles,
                    gas_ceil: context.gas_ceil,
                };
                scan.run().unwrap().unwrap()
            };
            assert_eq!(
                raw.as_ref(),
                serde_json::to_vec(&response).unwrap().as_slice()
            );
        }
    }

    /// A header of block `number` whose fee fields vary with it and with `tag`, which also
    /// sets it apart from another block at the same height.
    fn varied_header(number: u64, tag: u8) -> BlockHeader {
        let tag_value = u64::from(tag);
        BlockHeader {
            number,
            timestamp: number * 12,
            base_fee_per_gas: Some(1_000_000_000 + number * 7_919 + tag_value * 13),
            gas_limit: 30_000_000,
            gas_used: (number * 1_234_567 + tag_value * 99_991) % 30_000_000,
            blob_gas_used: Some((number % 7) * 131_072),
            excess_blob_gas: Some(number * 65_536),
            extra_data: vec![tag].into(),
            ..Default::default()
        }
    }

    /// The transactions of a block at `number`: none for some, legacy ones and EIP-1559
    /// ones with fees above and below the base fee for the others.
    fn varied_transactions(number: u64, tag: u8) -> Vec<Transaction> {
        use ethrex_common::types::{EIP1559Transaction, LegacyTransaction};
        (0..(number + u64::from(tag)) % 6)
            .map(|i| {
                if i % 3 == 2 {
                    return Transaction::LegacyTransaction(LegacyTransaction {
                        nonce: i,
                        ..Default::default()
                    });
                }
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    nonce: i,
                    max_fee_per_gas: U256::from(
                        999_000_000 + (number * (i + 1) * 31_337) % 500_000_000,
                    ),
                    max_priority_fee_per_gas: U256::from((number + i + u64::from(tag)) * 1_000),
                    ..Default::default()
                })
            })
            .collect()
    }

    /// Stores blocks `numbers` tagged `tag` as canonical, each in full except the ones
    /// `headers_only` lists, stored without their bodies and receipts, and returns their
    /// hashes.
    async fn store_fee_blocks(
        storage: &Store,
        numbers: std::ops::RangeInclusive<u64>,
        tag: u8,
        headers_only: &[u64],
    ) -> Vec<(u64, BlockHash)> {
        use ethrex_common::types::BlockBody;
        let mut canonical = Vec::new();
        for number in numbers {
            let block = Block::new(
                varied_header(number, tag),
                BlockBody {
                    transactions: varied_transactions(number, tag),
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            );
            let hash = block.hash();
            canonical.push((number, hash));
            if headers_only.contains(&number) {
                storage.add_block_headers(vec![block.header]).await.unwrap();
            } else {
                let receipts = varied_receipts(number, &block.body.transactions);
                storage.add_block(block).await.unwrap();
                storage.add_receipts(hash, receipts).await.unwrap();
            }
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical.clone(), head_number, head_hash, None, None)
            .await
            .unwrap();
        canonical
    }

    /// The next block after a full one at the highest base fee has a base fee past 64 bits, which
    /// no header can hold: the fee history up to it is an error, and not a next base fee of 0.
    #[tokio::test]
    async fn next_base_fee_past_64_bits_is_an_error() {
        use ethrex_common::types::BlockBody;
        let gas_limit = 30_000_000;
        for (gas_used, next_base_fee) in [(gas_limit / 2, Some(u64::MAX)), (gas_limit, None)] {
            let storage = setup_store().await;
            let header = BlockHeader {
                gas_limit,
                gas_used,
                base_fee_per_gas: Some(u64::MAX),
                ..varied_header(1, 0)
            };
            let hash = header.hash();
            let block = Block::new(header, BlockBody::default());
            storage.add_block(block).await.unwrap();
            storage
                .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
                .await
                .unwrap();
            let context = default_context_with_storage(storage).await;
            let request = FeeHistoryRequest {
                block_count: 1,
                newest_block: BlockIdentifier::Number(1),
                reward_percentiles: vec![],
            };
            let result = request.handle(context.clone()).await;
            match next_base_fee {
                Some(fee) => {
                    let fee = format!("{fee:#x}");
                    let fees = &result.unwrap()["baseFeePerGas"];
                    assert_eq!(*fees, serde_json::json!([fee.clone(), fee]));
                }
                None => assert!(
                    matches!(&result, Err(RpcErr::Internal(error)) if error.contains("base fee")),
                    "{result:?}"
                ),
            }
        }
    }

    /// The fee history of `block_count` blocks up to `newest` computed without the cache,
    /// serialized.
    async fn uncached(
        context: &RpcApiContext,
        block_count: u64,
        newest: u64,
        reward_percentiles: &[f64],
    ) -> Vec<u8> {
        let storage = &context.storage;
        let (start_block, end_block) = get_range(
            storage,
            block_count,
            &BlockIdentifier::Number(newest),
            !reward_percentiles.is_empty(),
        )
        .await
        .unwrap();
        let response = FeeHistoryScan {
            storage: storage.clone(),
            config: storage.get_chain_config(),
            start_block,
            end_block,
            reward_percentiles: reward_percentiles.to_vec(),
            gas_ceil: context.gas_ceil,
        }
        .run()
        .unwrap()
        .unwrap();
        serde_json::to_vec(&response).unwrap()
    }

    /// `eth_feeHistory`'s serialized answer.
    async fn served(
        context: &RpcApiContext,
        block_count: u64,
        newest: u64,
        reward_percentiles: &[f64],
    ) -> Result<Vec<u8>, RpcErr> {
        let request = FeeHistoryRequest {
            block_count,
            newest_block: BlockIdentifier::Number(newest),
            reward_percentiles: reward_percentiles.to_vec(),
        };
        match request.handle_raw(context).await? {
            RpcOutput::Raw(raw) => Ok(raw.to_vec()),
            RpcOutput::Value(_) => panic!("expected a serialized result"),
        }
    }

    /// The entries kept for blocks `from..=to`: how many there are, and how many of them
    /// hold their sorted fees.
    fn kept_entries(context: &RpcApiContext, from: u64, to: u64) -> (usize, usize) {
        (from..=to).fold((0, 0), |(kept, with_fees), number| {
            let hash = context
                .storage
                .get_canonical_block_hash_sync(number)
                .unwrap()
                .unwrap();
            match context.result_cache.cached_fee_history(&hash) {
                Some(entry) => (
                    kept + 1,
                    with_fees + usize::from(entry.sorted_priority_fees.is_some()),
                ),
                None => (kept, with_fees),
            }
        })
    }

    /// A fee history SHALL be byte for byte what the computation without the cache gives,
    /// whether its blocks are all missing from the cache and filled in parallel, all kept
    /// and answered in place, kept without the fees its rewards need and filled again, or
    /// some kept and some not, for any reward percentiles; and filling SHALL keep each
    /// block's entry, with its fees once rewards were asked for.
    #[tokio::test]
    async fn fee_histories_from_the_cache_match_the_uncached_computation() {
        let storage = setup_store().await;
        store_fee_blocks(&storage, 1..=40, 0, &[]).await;
        let context = default_context_with_storage(storage).await;
        let percentiles: Vec<f64> = vec![0.0, 10.0, 25.5, 50.0, 90.0, 99.9, 100.0];

        // Cold, 40 blocks missing at once, without rewards: kept without fees.
        assert_eq!(kept_entries(&context, 1, 40), (0, 0));
        let cold = served(&context, 40, 40, &[]).await.unwrap();
        assert_eq!(cold, uncached(&context, 40, 40, &[]).await);
        assert_eq!(kept_entries(&context, 1, 40), (40, 0));
        // Warm: answered in place.
        let (start, end) = (1, 40);
        let in_place = in_place_fee_history(
            &context.storage,
            &context.result_cache,
            start,
            end,
            &[],
            context.gas_ceil,
        )
        .unwrap()
        .unwrap();
        assert_eq!(serde_json::to_vec(&in_place).unwrap(), cold);
        assert_eq!(served(&context, 40, 40, &[]).await.unwrap(), cold);
        // Kept without fees, so rewards fill every entry again, with its fees.
        assert!(
            in_place_fee_history(
                &context.storage,
                &context.result_cache,
                start,
                end,
                &percentiles,
                context.gas_ceil,
            )
            .unwrap()
            .is_none()
        );
        let with_rewards = served(&context, 40, 40, &percentiles).await.unwrap();
        assert_eq!(with_rewards, uncached(&context, 40, 40, &percentiles).await);
        assert_eq!(kept_entries(&context, 1, 40), (40, 40));
        // Any percentiles, any sub-range, answered from the entries kept.
        for (block_count, newest, reward_percentiles) in [
            (1, 40, vec![]),
            (1, 40, vec![50.0]),
            (5, 33, vec![1.0, 2.0, 3.0]),
            (17, 17, percentiles.clone()),
            (40, 40, vec![33.3, 66.6]),
            (40, 40, vec![]),
        ] {
            let expected = uncached(&context, block_count, newest, &reward_percentiles).await;
            assert_eq!(
                served(&context, block_count, newest, &reward_percentiles)
                    .await
                    .unwrap(),
                expected,
                "{block_count} {newest} {reward_percentiles:?}"
            );
        }
        // Too many reward values to answer in place, still answered from the entries.
        let many: Vec<f64> = (0..100).map(f64::from).collect();
        assert!(
            in_place_fee_history(
                &context.storage,
                &context.result_cache,
                start,
                end,
                &many,
                context.gas_ceil,
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            served(&context, 40, 40, &many).await.unwrap(),
            uncached(&context, 40, 40, &many).await
        );

        // Partly kept: the blocks after 40 are not.
        store_fee_blocks(&context.storage, 41..=60, 0, &[]).await;
        assert_eq!(kept_entries(&context, 41, 60), (0, 0));
        assert_eq!(
            served(&context, 30, 60, &percentiles).await.unwrap(),
            uncached(&context, 30, 60, &percentiles).await
        );
        assert_eq!(kept_entries(&context, 31, 60), (30, 30));
    }

    /// After a reorg, a fee history SHALL hold the blocks now canonical, never entries kept
    /// for the blocks the reorg replaced at the same heights.
    #[tokio::test]
    async fn fee_histories_follow_a_reorg() {
        let storage = setup_store().await;
        let before = store_fee_blocks(&storage, 1..=20, 0, &[]).await;
        let context = default_context_with_storage(storage).await;
        let percentiles = vec![20.0, 80.0];
        let old = served(&context, 20, 20, &percentiles).await.unwrap();
        assert_eq!(old, uncached(&context, 20, 20, &percentiles).await);

        let after = store_fee_blocks(&context.storage, 12..=20, 1, &[]).await;
        assert_ne!(before[11..], after[..]);
        let new = served(&context, 20, 20, &percentiles).await.unwrap();
        assert_eq!(new, uncached(&context, 20, 20, &percentiles).await);
        assert_ne!(new, old);
        // Both chains' entries are kept, each by its own hash.
        let (_, replaced) = before[19];
        assert!(context.result_cache.cached_fee_history(&replaced).is_some());
    }

    /// A body the rewards need and the store does not hold SHALL fail the fee history at
    /// the first such block, as without the cache, leaving the history without rewards
    /// answered, and so SHALL missing receipts; once both are stored, the rewards SHALL be
    /// answered.
    #[tokio::test]
    async fn missing_bodies_and_receipts_fail_the_rewards_until_they_are_stored() {
        let storage = setup_store().await;
        let blocks = store_fee_blocks(&storage, 1..=30, 0, &[7, 9]).await;
        let context = default_context_with_storage(storage).await;
        let percentiles = vec![50.0];

        let error = served(&context, 30, 30, &percentiles).await.unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == "Could not get body for block 7"),
            "{error:?}"
        );
        assert_eq!(
            served(&context, 30, 30, &[]).await.unwrap(),
            uncached(&context, 30, 30, &[]).await
        );

        for number in [7, 9] {
            let (_, hash) = blocks[number as usize - 1];
            context
                .storage
                .add_block_body(
                    hash,
                    ethrex_common::types::BlockBody {
                        transactions: varied_transactions(number, 0),
                        ommers: Default::default(),
                        withdrawals: Default::default(),
                    },
                )
                .await
                .unwrap();
        }
        let error = served(&context, 30, 30, &percentiles).await.unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == "Expected 1 receipts for block 7, got 0"),
            "{error:?}"
        );

        store_varied_receipts(&context.storage, 7..=7).await;
        store_varied_receipts(&context.storage, 9..=9).await;
        assert_eq!(
            served(&context, 30, 30, &percentiles).await.unwrap(),
            uncached(&context, 30, 30, &percentiles).await
        );
    }

    /// `eth_feeHistory`'s rewards for a block of `transactions` with a base fee of 10 wei,
    /// which used `gas_used` gas each.
    async fn rewards_of_a_block(
        transactions: Vec<Transaction>,
        gas_used: &[u64],
        reward_percentiles: &[f64],
    ) -> Value {
        use ethrex_common::types::BlockBody;
        let storage = setup_store().await;
        let receipts = receipts_using(&transactions, gas_used);
        let header = BlockHeader {
            number: 1,
            base_fee_per_gas: Some(10),
            gas_limit: 30_000_000,
            gas_used: gas_used.iter().sum(),
            ..Default::default()
        };
        let body = BlockBody {
            transactions,
            ommers: Default::default(),
            withdrawals: Default::default(),
        };
        let block = Block::new(header, body);
        let hash = block.hash();
        storage.add_block(block).await.unwrap();
        storage.add_receipts(hash, receipts).await.unwrap();
        storage
            .forkchoice_update(vec![], 1, hash, None, None)
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;
        let response = served(&context, 1, 1, reward_percentiles).await.unwrap();
        let response: Value = serde_json::from_slice(&response).unwrap();
        response["reward"].clone()
    }

    fn legacy_tx(gas_price: u64) -> Transaction {
        Transaction::LegacyTransaction(ethrex_common::types::LegacyTransaction {
            gas_price: gas_price.into(),
            ..Default::default()
        })
    }

    fn eip2930_tx(gas_price: u64) -> Transaction {
        Transaction::EIP2930Transaction(ethrex_common::types::EIP2930Transaction {
            gas_price: gas_price.into(),
            ..Default::default()
        })
    }

    fn eip1559_tx(tip: u64, fee_cap: u64, gas_limit: u64) -> Transaction {
        Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
            max_priority_fee_per_gas: tip.into(),
            max_fee_per_gas: fee_cap.into(),
            gas_limit,
            ..Default::default()
        })
    }

    /// Every percentile of a block with one transaction, the 100th included, is that
    /// transaction's effective tip, whatever its type; and `0` for an empty block.
    #[tokio::test]
    async fn every_percentile_of_a_single_transaction_block_is_its_tip() {
        // At a base fee of 10: 15 - 10, 30 - 10, min(3, 100 - 10) and min(8, 12 - 10).
        for (tx, tip) in [
            (legacy_tx(15), "0x5"),
            (eip2930_tx(30), "0x14"),
            (eip1559_tx(3, 100, 21_000), "0x3"),
            (eip1559_tx(8, 12, 21_000), "0x2"),
        ] {
            let rewards = rewards_of_a_block(vec![tx.clone()], &[21_000], &[0.0, 50.0, 100.0]);
            assert_eq!(
                rewards.await,
                serde_json::json!([[tip, tip, tip]]),
                "{tx:?}"
            );
        }
        assert_eq!(
            rewards_of_a_block(vec![], &[], &[0.0, 50.0, 100.0]).await,
            serde_json::json!([["0x0", "0x0", "0x0"]])
        );
    }

    /// The percentiles are of the gas the block's transactions used: a transaction covers as
    /// many of them as its share of that gas, not of the transactions nor of the gas limits.
    #[tokio::test]
    async fn rewards_are_weighted_by_gas_used() {
        // Sorted by tip: 1 on 21,000 gas, 5 on 100,000 and 20 on 21,000, 142,000 in all. The
        // first ends at 14.79% of it and the second at 85.21%.
        let transactions = vec![
            legacy_tx(15),
            eip1559_tx(1, 100, 10_000_000),
            eip2930_tx(30),
        ];
        assert_eq!(
            rewards_of_a_block(
                transactions,
                &[100_000, 21_000, 21_000],
                &[0.0, 14.0, 15.0, 50.0, 85.0, 86.0, 100.0],
            )
            .await,
            serde_json::json!([["0x1", "0x1", "0x5", "0x5", "0x5", "0x14", "0x14"]])
        );
    }

    /// A percentile that falls exactly on the end of a transaction's gas is that
    /// transaction's, however many transactions there are.
    #[test]
    fn a_percentile_at_the_end_of_a_transaction_does_not_reach_the_next() {
        // 10,000 transactions of 21,000 gas each and tips 1 to 10,000.
        let fees: Vec<(U256, u64)> = (1..=10_000_u64)
            .map(|tip| (tip.into(), tip * 21_000))
            .collect();
        assert_eq!(
            rewards_at_percentiles(&fees, &[33.3, 99.9]),
            vec![U256::from(3_330), U256::from(9_990)]
        );
    }

    #[test]
    fn reward_of_fee_caps_of_2_pow_64_is_cap_minus_base_fee() {
        // Fixture state: one type-2 tx with tip = cap = 2^64, and a legacy tx, at base fee 1.
        let two_pow_64 = U256::from(u64::MAX) + 1;
        let wide = Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
            max_priority_fee_per_gas: two_pow_64,
            max_fee_per_gas: two_pow_64,
            ..Default::default()
        });
        let transactions = [wide, legacy_tx(1)];
        let receipts = receipts_using(&transactions, &[30_000, 21_000]);
        // Expected outcome: the legacy tx earns 0 and the wide one min(2^64, 2^64 - 1).
        assert_eq!(
            sorted_priority_fees(&transactions, &receipts, 1, 0),
            vec![(U256::zero(), 21_000), (U256::from(u64::MAX), 51_000)]
        );
        // At base fee 0 the reward is the full 2^64, which a fee saturated to u64 cannot reach.
        assert_eq!(
            sorted_priority_fees(&transactions[..1], &receipts[..1], 0, 0),
            vec![(two_pow_64, 30_000)]
        );
    }

    /// A privileged transaction pays no tip, whatever its fee caps, and the gas it used counts
    /// as gas that paid none.
    #[tokio::test]
    async fn a_privileged_transaction_earns_no_reward() {
        let privileged =
            Transaction::PrivilegedL2Transaction(ethrex_common::types::PrivilegedL2Transaction {
                max_priority_fee_per_gas: 15,
                max_fee_per_gas: 15,
                gas_limit: 21_000,
                ..Default::default()
            });
        assert_eq!(
            rewards_of_a_block(vec![privileged.clone()], &[21_000], &[0.0, 50.0, 100.0]).await,
            serde_json::json!([["0x0", "0x0", "0x0"]])
        );
        // 40,000 of the 100,000 gas used is the privileged transaction's.
        assert_eq!(
            rewards_of_a_block(
                vec![legacy_tx(15), privileged],
                &[60_000, 40_000],
                &[40.0, 41.0],
            )
            .await,
            serde_json::json!([["0x0", "0x5"]])
        );
    }

    /// The operator fee comes out of the fee cap along with the base fee, in 256 bits, and
    /// lowers the tip only once the cap no longer covers both and the whole tip cap.
    #[test]
    fn the_operator_fee_comes_out_of_the_fee_cap() {
        let tip = |tx: Transaction, base_fee, operator_fee| {
            let receipts = receipts_using(std::slice::from_ref(&tx), &[21_000]);
            sorted_priority_fees(&[tx], &receipts, base_fee, operator_fee)[0].0
        };
        // min(5, 15 - 10 - 3), then a cap that covers everything, then one that covers
        // neither fee in full.
        assert_eq!(tip(eip1559_tx(5, 15, 21_000), 10, 3), 2.into());
        assert_eq!(tip(eip1559_tx(5, 100, 21_000), 10, 3), 5.into());
        assert_eq!(tip(eip1559_tx(5, 12, 21_000), 10, 3), 0.into());
        assert_eq!(tip(legacy_tx(15), 10, 3), 2.into());
        // Two fees whose sum does not fit in a u64.
        assert_eq!(tip(legacy_tx(u64::MAX), u64::MAX, u64::MAX), 0.into());
    }
}
