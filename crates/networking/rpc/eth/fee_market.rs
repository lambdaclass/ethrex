use std::sync::Arc;

use ethrex_blockchain::payload::calc_gas_limit;
#[cfg(test)]
use ethrex_common::types::Block;
use ethrex_common::{
    U256,
    constants::GAS_PER_BLOB,
    types::{
        BlockHash, BlockHeader, BlockNumber, ChainConfig, ELASTICITY_MULTIPLIER, Fork,
        ForkBlobSchedule, Receipt, Transaction, calc_excess_blob_gas,
        calculate_base_fee_per_blob_gas, calculate_base_fee_per_gas,
    },
};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    cache::{FeeHistoryBlockEntry, RpcResultCache, map_each_in_order},
    eth::block::{ensure_receipts_retained, get_block_body, pruned_history, run_build},
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler},
    types::block_identifier::BlockIdentifier,
    utils::{RpcErr, parse_json_hex},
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
    /// Left out when no reward percentile is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward: Option<Vec<Vec<String>>>,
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
        // `rewardPercentiles` is optional: absent or `null`, no reward is requested.
        if !(2..=3).contains(&params.len()) {
            return Err(RpcErr::BadParams(format!(
                "Expected 2 or 3 params, got {}",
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
        let rp: Vec<f64> = match params.get(2) {
            Some(percentiles) => {
                serde_json::from_str::<Option<Vec<f64>>>(percentiles.get())?.unwrap_or_default()
            }
            None => Vec::new(),
        };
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
        self.fee_history(&context, |response| {
            serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
        })
        .await
    }
}

impl RawRpcHandler for FeeHistoryRequest {
    async fn handle_raw(&self, context: RpcApiContext) -> Result<RpcOutput, RpcErr> {
        self.fee_history(&context, |response| RpcOutput::serialize(&response))
            .await
    }
}

impl FeeHistoryRequest {
    /// The request's fee history, handed to `finish`.
    ///
    /// Each block's fields are kept by its hash (see [`crate::cache`]), its rewards' sorted
    /// tips too once asked for. A short history all of whose blocks are kept is answered in
    /// place. Any other history of more than one block, or with rewards, is read, computed
    /// and finished on a blocking thread once a build permit is free, so its header, body
    /// and receipt reads, its sorts and its serialization stay off the async workers; there the
    /// entries missing are built, in parallel when many are, and kept.
    async fn fee_history<T: Send + 'static>(
        &self,
        context: &RpcApiContext,
        finish: fn(FeeHistoryResponse) -> Result<T, RpcErr>,
    ) -> Result<T, RpcErr> {
        let storage = &context.storage;
        debug!(
            "Requested fee history for {} blocks starting from {}",
            self.block_count, self.newest_block
        );

        if self.block_count == 0 {
            return finish(FeeHistoryResponse {
                oldest_block: "0x0".to_owned(),
                ..Default::default()
            });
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
            };
            let missing =
                match run_build(context, inline, move || Ok(fill.run()?.map(finish))).await? {
                    Ok(output) => return output,
                    Err(block_number) => block_number,
                };
            // Read as `get_block_body` reads a body it cannot find: pruned history is an
            // error, and backfill may have stored it since, which a second scan then sees.
            if get_block_body(storage, missing).await?.is_none() {
                return Err(RpcErr::Internal(format!(
                    "Could not get body for block {missing}"
                )));
            }
            // With its body stored, the block lacks the receipts the rewards weigh by: pruned
            // history at or below the earliest block, a snap pivot stored without them, as
            // the receipt methods report it, and missing data above it.
            if retried {
                ensure_receipts_retained(storage, missing).await?;
                return Err(RpcErr::Internal(format!(
                    "Could not get receipts for block {missing}"
                )));
            }
            retried = true;
        }
    }
}

/// The fee history of blocks `start_block..=end_block` if every block's entry is kept, with
/// its sorted tips when `reward_percentiles` asks for rewards, and the history is short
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
            .filter(|entry| !need_rewards || entry.sorted_tips.is_some())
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
}

impl FeeHistoryFill {
    /// The fee history of blocks `start_block..=end_block`, or the first block whose body
    /// or receipts the rewards need and the store does not hold, as [`FeeHistoryScan::run`]
    /// gives them. Each block's entry is taken from the cache when kept, with its sorted tips if
    /// rewards are asked for, and otherwise read, on the build pool when many are, and
    /// kept. Reads the store on the calling thread, so call from a blocking context.
    fn run(self) -> Result<Result<FeeHistoryResponse, BlockNumber>, RpcErr> {
        let Self {
            storage,
            cache,
            start_block,
            end_block,
            reward_percentiles,
            gas_ceil,
        } = self;
        let config = storage.get_chain_config();
        let need_rewards = !reward_percentiles.is_empty();
        let mut blocks = Vec::with_capacity((end_block - start_block + 1) as usize);
        let mut missing = Vec::new();
        for block_number in start_block..=end_block {
            let hash = storage.get_canonical_block_hash_sync(block_number)?;
            let kept = hash
                .and_then(|hash| cache.cached_fee_history(&hash))
                .filter(|entry| !need_rewards || entry.sorted_tips.is_some());
            if kept.is_none() {
                missing.push((block_number, hash));
            }
            blocks.push((hash, kept));
        }
        let mut built = map_each_in_order(
            &missing,
            PARALLEL_FILL_MIN_BLOCKS,
            |&(block_number, hash)| {
                fee_history_entry(&storage, &config, block_number, hash, need_rewards)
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
                    let (hash, entry) = match entry? {
                        Ok(built) => built,
                        Err(block_number) => return Ok(Err(block_number)),
                    };
                    let entry = Arc::new(entry);
                    cache.insert_fee_history(hash, entry.clone());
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

/// The fee history entry of block `block_number`, whose canonical hash is `hash`, read from
/// its header and, when `need_rewards`, from its body and receipts, with its hash; or the
/// block's number when its body or receipts are needed and not stored.
fn fee_history_entry(
    storage: &Store,
    config: &ChainConfig,
    block_number: BlockNumber,
    hash: Option<BlockHash>,
    need_rewards: bool,
) -> Result<Result<(BlockHash, FeeHistoryBlockEntry), BlockNumber>, RpcErr> {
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
    let blob_schedule = blob_schedule_opt.unwrap_or_default();
    let base_fee_per_gas = header.base_fee_per_gas.unwrap_or_default();
    let sorted_tips = if need_rewards {
        let Some(body) = storage.get_block_body_by_hash_sync(hash)? else {
            return Ok(Err(block_number));
        };
        let receipts = if body.transactions.is_empty() {
            Vec::new()
        } else {
            storage.get_receipts_for_block_sync(&hash)?
        };
        let Some(tips) = sorted_tips(&body.transactions, &receipts, base_fee_per_gas) else {
            return Ok(Err(block_number));
        };
        Some(tips.into())
    } else {
        None
    };
    Ok(Ok((
        hash,
        FeeHistoryBlockEntry {
            base_fee_per_gas,
            base_fee_per_blob_gas: calculate_base_fee_per_blob_gas(
                header.excess_blob_gas.unwrap_or_default(),
                blob_schedule.base_fee_update_fraction,
            ),
            gas_used_ratio: header.gas_used as f64 / header.gas_limit as f64,
            blob_gas_used_ratio,
            sorted_tips,
        },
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
    let blob_schedule = config
        .get_fork_blob_schedule(end_header.timestamp)
        .unwrap_or_default();
    let fork = config.get_fork(end_header.timestamp);
    let (next_base_fee_per_gas, next_base_fee_per_blob_gas) =
        project_next_block_base_fee_values(end_header, blob_schedule, fork, gas_ceil)?;
    let u64_to_hex_str = |x: u64| format!("0x{x:x}");
    let u256_to_hex_str = |x: U256| format!("{x:#x}");
    let reward = (!reward_percentiles.is_empty()).then(|| {
        entries
            .iter()
            .map(|entry| {
                let tips = entry.sorted_tips.as_deref().unwrap_or_default();
                percentiles_of(tips, reward_percentiles)
                    .into_iter()
                    .map(u256_to_hex_str)
                    .collect()
            })
            .collect()
    });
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

/// Each of `transactions`, in a block whose base fee is `base_fee_per_gas`, as its effective
/// priority fee per gas, the price it pays per gas less the base fee for every type, with
/// the gas its receipt records (the growth of the cumulative gas used), sorted by fee.
/// `None` when `receipts` does not hold one receipt per transaction.
fn sorted_tips(
    transactions: &[Transaction],
    receipts: &[Receipt],
    base_fee_per_gas: u64,
) -> Option<Vec<(U256, u64)>> {
    if receipts.len() != transactions.len() {
        return None;
    }
    let mut cumulative_gas_used = 0;
    let mut tips: Vec<(U256, u64)> = transactions
        .iter()
        .zip(receipts)
        .map(|(transaction, receipt)| {
            let gas_used = receipt
                .cumulative_gas_used
                .saturating_sub(cumulative_gas_used);
            cumulative_gas_used = receipt.cumulative_gas_used;
            // A fee cap below the base fee, which no included transaction has, pays no tip.
            let tip = transaction
                .effective_gas_tip(Some(base_fee_per_gas))
                .unwrap_or_default();
            (tip, gas_used)
        })
        .collect();
    tips.sort_by_key(|&(tip, _)| tip);
    Some(tips)
}

/// The tip at each of `percentiles` of a block whose transactions are `sorted` by tip, each
/// with its gas used: the tip of the first transaction at which the gas used so far reaches
/// the percentile of the gas all of them used, or of the last one when none before it does.
/// The gas used so far is compared against the `f64` threshold
/// `(total_gas_used as f64 * percentile) / 100.0`, multiplied before dividing: `0.1` of
/// 21,000,000 gas is exactly 21,000 that way.
/// `0` for a block without transactions.
fn percentiles_of(sorted: &[(U256, u64)], percentiles: &[f64]) -> Vec<U256> {
    let Some(last) = sorted.len().checked_sub(1) else {
        return vec![U256::zero(); percentiles.len()];
    };
    let total_gas_used = sorted.iter().fold(0_u64, |total, &(_, gas_used)| {
        total.saturating_add(gas_used)
    });
    // One walk serves increasing percentiles, as the request has them; a lower one, which
    // only a request built in place can hold, starts over.
    let mut index = 0;
    let mut gas_used_so_far = sorted[0].1;
    let mut previous = f64::NEG_INFINITY;
    percentiles
        .iter()
        .map(|&percentile| {
            if percentile < previous {
                index = 0;
                gas_used_so_far = sorted[0].1;
            }
            previous = percentile;
            let threshold = (total_gas_used as f64 * percentile) / 100.0;
            while (gas_used_so_far as f64) < threshold && index < last {
                index += 1;
                gas_used_so_far = gas_used_so_far.saturating_add(sorted[index].1);
            }
            sorted[index].0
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
    /// or receipts the rewards need and the store does not hold. Reads the store on the
    /// calling thread.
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

            let blob_schedule = blob_schedule_opt.unwrap_or_default();

            let fork = config.get_fork(header.timestamp);

            let blob_base_fee = calculate_base_fee_per_blob_gas(
                header.excess_blob_gas.unwrap_or_default(),
                blob_schedule.base_fee_update_fraction,
            );

            base_fee_per_gas[idx] = header.base_fee_per_gas.unwrap_or_default();
            base_fee_per_blob_gas[idx] = blob_base_fee;
            gas_used_ratio[idx] = header.gas_used as f64 / header.gas_limit as f64;
            blob_gas_used_ratio[idx] = blob_gas_used_r;

            if block_number == end_block {
                (base_fee_per_gas[idx + 1], base_fee_per_blob_gas[idx + 1]) =
                    project_next_block_base_fee_values(&header, blob_schedule, fork, gas_ceil)?;
            }
            // Only the rewards need the block's transactions and receipts, so they are read
            // only when percentiles are requested.
            if !reward_percentiles.is_empty() {
                let Some(block_hash) = storage.get_canonical_block_hash_sync(block_number)? else {
                    return Ok(Err(block_number));
                };
                let Some(body) = storage.get_block_body_by_hash_sync(block_hash)? else {
                    return Ok(Err(block_number));
                };
                let receipts = storage.get_receipts_for_block_sync(&block_hash)?;
                if receipts.len() != body.transactions.len() {
                    return Ok(Err(block_number));
                }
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
            reward: (!reward_percentiles.is_empty()).then(|| {
                reward
                    .into_iter()
                    .map(|v| v.into_iter().map(u256_to_hex_str).collect())
                    .collect()
            }),
        }))
    }
}

// Project base_fee_per_gas and base_fee_per_blob_gas of next block, from provided block
fn project_next_block_base_fee_values(
    header: &BlockHeader,
    schedule: ForkBlobSchedule,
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
    .unwrap_or_default();
    let next_excess_blob_gas = calc_excess_blob_gas(header, schedule, fork);
    let base_fee_per_blob =
        calculate_base_fee_per_blob_gas(next_excess_blob_gas, schedule.base_fee_update_fraction);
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
    // Rewards need bodies, so they start at the earliest block with history. Header
    // fields alone are served below it.
    if with_rewards {
        let earliest = storage.get_earliest_block_number().await?;
        if finish_block_num < earliest {
            return Err(pruned_history(finish_block_num, earliest));
        }
        start_block_num = start_block_num.max(earliest);
    }

    Ok((start_block_num, finish_block_num))
}

/// The rewards of `block`, whose receipts are `receipts`, at `percentiles`, computed one
/// percentile at a time: each transaction's tip is its fee cap less the base fee, capped by
/// its tip cap, weighted by the gas its receipt records; a percentile takes the tip of the
/// first transaction, in increasing tip order, at which the gas so far reaches that share
/// of the receipts' total, or the last tip.
#[cfg(test)]
fn calculate_percentiles_for_block(
    block: Block,
    receipts: &[Receipt],
    percentiles: &[f64],
) -> Vec<U256> {
    let base_fee_per_gas = U256::from(block.header.base_fee_per_gas.unwrap_or_default());
    let mut previous_cumulative = 0;
    let mut tips: Vec<(U256, u64)> = block
        .body
        .transactions
        .iter()
        .zip(receipts)
        .map(|(transaction, receipt)| {
            let gas_used = receipt.cumulative_gas_used - previous_cumulative;
            previous_cumulative = receipt.cumulative_gas_used;
            let above_base_fee = transaction.gas_fee_cap().saturating_sub(base_fee_per_gas);
            (above_base_fee.min(transaction.gas_tip_cap()), gas_used)
        })
        .collect();
    tips.sort_by_key(|&(tip, _)| tip);
    let total: u64 = tips.iter().map(|&(_, gas_used)| gas_used).sum();

    percentiles
        .iter()
        .map(|&percentile| {
            let share = total as f64 * percentile / 100.0;
            let mut so_far = 0;
            for (position, &(tip, gas_used)) in tips.iter().enumerate() {
                so_far += gas_used;
                if so_far as f64 >= share || position + 1 == tips.len() {
                    return tip;
                }
            }
            U256::zero()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_utils::{
        add_eip1559_tx_blocks, default_context_with_storage, raw_params, setup_store,
    };
    use ethrex_common::types::BlockBody;

    /// Receipts for `transactions`, the transaction at each index using `gas_used(index)`.
    fn receipts_for(transactions: &[Transaction], gas_used: impl Fn(usize) -> u64) -> Vec<Receipt> {
        let mut cumulative_gas_used = 0;
        transactions
            .iter()
            .enumerate()
            .map(|(index, transaction)| {
                cumulative_gas_used += gas_used(index);
                Receipt::new(transaction.tx_type(), true, cumulative_gas_used, vec![])
            })
            .collect()
    }

    /// Stores receipts for the canonical blocks `numbers`, each transaction using 21000 gas.
    async fn store_plain_receipts(storage: &Store, numbers: std::ops::RangeInclusive<u64>) {
        for number in numbers {
            let hash = storage
                .get_canonical_block_hash_sync(number)
                .unwrap()
                .unwrap();
            let body = storage.get_block_body(number).await.unwrap().unwrap();
            storage
                .add_receipts(hash, receipts_for(&body.transactions, |_| 21_000))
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
        store_plain_receipts(&storage, 1..=5).await;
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
        assert!(
            without_rewards.get("reward").is_none(),
            "no reward is requested, so the field is left out: {without_rewards}"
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
        store_plain_receipts(&storage, 1..=5).await;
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
            let RpcOutput::Raw(raw) = request.handle_raw(context.clone()).await.unwrap() else {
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
                    let receipts = storage
                        .get_receipts_for_block(&header.hash())
                        .await
                        .unwrap();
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

    /// The receipts of `varied_transactions(number, tag)`, each transaction using a gas that
    /// varies with its block and index, so the rewards weigh them differently.
    fn varied_receipts(number: u64, tag: u8) -> Vec<Receipt> {
        receipts_for(&varied_transactions(number, tag), |index| {
            21_000 + (number * 7_919 + index as u64 * 104_729 + u64::from(tag) * 31) % 400_000
        })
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
                    max_fee_per_gas: 999_000_000 + (number * (i + 1) * 31_337) % 500_000_000,
                    max_priority_fee_per_gas: (number + i + u64::from(tag)) * 1_000,
                    ..Default::default()
                })
            })
            .collect()
    }

    /// Stores blocks `numbers` tagged `tag` as canonical, each in full except the ones
    /// `headers_only` lists, stored without their bodies, and returns their hashes.
    async fn store_fee_blocks(
        storage: &Store,
        numbers: std::ops::RangeInclusive<u64>,
        tag: u8,
        headers_only: &[u64],
    ) -> Vec<(u64, BlockHash)> {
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
                storage.add_block(block).await.unwrap();
                storage
                    .add_receipts(hash, varied_receipts(number, tag))
                    .await
                    .unwrap();
            }
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical.clone(), head_number, head_hash, None, None)
            .await
            .unwrap();
        canonical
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
        match request.handle_raw(context.clone()).await? {
            RpcOutput::Raw(raw) => Ok(raw.to_vec()),
            RpcOutput::Value(_) => panic!("expected a serialized result"),
        }
    }

    /// The entries kept for blocks `from..=to`: how many there are, and how many of them
    /// hold their sorted tips.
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
                    with_fees + usize::from(entry.sorted_tips.is_some()),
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
        let many: Vec<f64> = (0..100_u32).map(f64::from).collect();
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
    /// answered; once the body is stored, the rewards SHALL be answered.
    #[tokio::test]
    async fn a_missing_body_fails_the_rewards_until_it_is_stored() {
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
            context
                .storage
                .add_receipts(hash, varied_receipts(number, 0))
                .await
                .unwrap();
        }
        assert_eq!(
            served(&context, 30, 30, &percentiles).await.unwrap(),
            uncached(&context, 30, 30, &percentiles).await
        );
    }

    /// Stores `transactions` as canonical block `number`, with base fee `base_fee_per_gas`
    /// and receipts where the transaction at each index used `gas_used[index]`; its receipts
    /// are left out when `gas_used` is `None`.
    async fn store_block(
        storage: &Store,
        number: u64,
        base_fee_per_gas: u64,
        transactions: Vec<Transaction>,
        gas_used: Option<&[u64]>,
    ) {
        let block = Block::new(
            BlockHeader {
                number,
                timestamp: number * 12,
                base_fee_per_gas: Some(base_fee_per_gas),
                gas_limit: 30_000_000,
                gas_used: gas_used.map_or(0, |gas_used| gas_used.iter().sum()),
                ..Default::default()
            },
            BlockBody {
                transactions,
                ommers: Default::default(),
                withdrawals: Default::default(),
            },
        );
        let hash = block.hash();
        let receipts =
            gas_used.map(|gas_used| receipts_for(&block.body.transactions, |i| gas_used[i]));
        storage.add_block(block).await.unwrap();
        if let Some(receipts) = receipts {
            storage.add_receipts(hash, receipts).await.unwrap();
        }
        storage
            .forkchoice_update(vec![], number, hash, None, None)
            .await
            .unwrap();
    }

    /// An EIP-1559 transaction paying `tip` above `base_fee_per_gas`.
    fn tipping(base_fee_per_gas: u64, tip: u64) -> Transaction {
        use ethrex_common::types::EIP1559Transaction;
        Transaction::EIP1559Transaction(EIP1559Transaction {
            max_fee_per_gas: base_fee_per_gas + tip,
            max_priority_fee_per_gas: tip,
            ..Default::default()
        })
    }

    /// The `reward` the served fee history of `block_count` blocks up to `newest` holds.
    async fn rewards(
        context: &RpcApiContext,
        block_count: u64,
        newest: u64,
        reward_percentiles: &[f64],
    ) -> Value {
        let raw = served(context, block_count, newest, reward_percentiles)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&raw).unwrap()["reward"].clone()
    }

    /// A legacy or EIP-2930 transaction SHALL report its gas price less the base fee as its
    /// priority fee, as every other type reports its own, not 0, exactly even above `u64`.
    #[tokio::test]
    async fn every_transaction_type_pays_its_price_above_the_base_fee() {
        use ethrex_common::types::{EIP2930Transaction, LegacyTransaction};
        let storage = setup_store().await;
        let huge_price = U256::from(u64::MAX) * 4;
        store_block(
            &storage,
            1,
            1_000,
            vec![
                Transaction::LegacyTransaction(LegacyTransaction {
                    gas_price: U256::from(1_500),
                    ..Default::default()
                }),
                Transaction::EIP2930Transaction(EIP2930Transaction {
                    gas_price: U256::from(3_000),
                    ..Default::default()
                }),
                tipping(1_000, 100),
                Transaction::LegacyTransaction(LegacyTransaction {
                    gas_price: huge_price,
                    nonce: 1,
                    ..Default::default()
                }),
            ],
            Some(&[21_000; 4]),
        )
        .await;
        let context = default_context_with_storage(storage).await;

        // Tips in order: 100 (EIP-1559), 500 (legacy), 2000 (EIP-2930), the huge legacy one,
        // each a quarter of the gas.
        assert_eq!(
            rewards(&context, 1, 1, &[0.0, 25.0, 50.0, 75.0, 100.0]).await,
            serde_json::json!([[
                "0x64",
                "0x64",
                "0x1f4",
                "0x7d0",
                format!("{:#x}", huge_price - 1_000)
            ]])
        );
    }

    /// The rewards SHALL be weighted by the gas each transaction's receipt records, not by
    /// transaction count: one large transaction with a low tip holds most of the block's gas,
    /// so it answers the median. `100` SHALL give the highest tip, never `0`.
    #[tokio::test]
    async fn rewards_are_weighted_by_the_gas_each_transaction_used() {
        let storage = setup_store().await;
        store_block(
            &storage,
            1,
            1_000,
            vec![tipping(1_000, 200), tipping(1_000, 1), tipping(1_000, 100)],
            Some(&[21_000, 1_000_000, 21_000]),
        )
        .await;
        let context = default_context_with_storage(storage).await;

        // Sorted: tip 1 (1,000,000 gas), tip 100 (21,000), tip 200 (21,000), of 1,042,000.
        // 97% is 1,010,740 gas, reached by the second; 99% is 1,031,580, by the third.
        assert_eq!(
            rewards(&context, 1, 1, &[0.0, 50.0, 97.0, 99.0, 100.0]).await,
            serde_json::json!([["0x1", "0x1", "0x64", "0xc8", "0xc8"]])
        );
    }

    /// A fractional percentile whose share of the gas is a whole amount SHALL stop at the
    /// transaction whose gas reaches it: `0.1` of 21,000,000 gas is 21,000, the gas of the
    /// lowest tip's transaction, so that tip answers, not the next one. Read as an `f32`,
    /// `0.1` put the threshold at 21,000.0003 and answered 10.
    #[test]
    fn a_fractional_percentile_stops_where_its_share_is_reached() {
        assert_eq!((21_000_000.0_f64 * 0.1) / 100.0, 21_000.0);
        let sorted = [
            (U256::from(1), 21_000),
            (U256::from(10), 10_000_000),
            (U256::from(20), 10_979_000),
        ];
        assert_eq!(percentiles_of(&sorted, &[0.1]), vec![U256::from(1)]);
    }

    /// The same boundary SHALL hold through the request: `0.1` parsed from the JSON
    /// parameters and served from the stored block's receipts.
    #[tokio::test]
    async fn a_fractional_percentile_from_the_request_stops_where_its_share_is_reached() {
        let storage = setup_store().await;
        store_block(
            &storage,
            1,
            1_000,
            vec![tipping(1_000, 20), tipping(1_000, 1), tipping(1_000, 10)],
            Some(&[10_979_000, 21_000, 10_000_000]),
        )
        .await;
        let context = default_context_with_storage(storage).await;
        let params = vec![
            serde_json::json!("0x1"),
            serde_json::json!("0x1"),
            serde_json::json!([0.1]),
        ];
        let request = FeeHistoryRequest::parse(&raw_params(&Some(params))).unwrap();
        let RpcOutput::Raw(raw) = request.handle_raw(context.clone()).await.unwrap() else {
            panic!("expected a serialized result");
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap()["reward"],
            serde_json::json!([["0x1"]])
        );
    }

    /// A block without transactions SHALL reward 0 at every percentile, and a single
    /// transaction SHALL give its tip at every percentile, 100 included.
    #[tokio::test]
    async fn empty_and_single_transaction_blocks_at_the_extremes() {
        let storage = setup_store().await;
        store_block(&storage, 1, 1_000, vec![], Some(&[])).await;
        store_block(&storage, 2, 1_000, vec![tipping(1_000, 7)], Some(&[21_000])).await;
        let context = default_context_with_storage(storage).await;

        assert_eq!(
            rewards(&context, 2, 2, &[0.0, 100.0]).await,
            serde_json::json!([["0x0", "0x0"], ["0x7", "0x7"]])
        );
    }

    /// `rewardPercentiles` SHALL be optional: absent, `null` or empty, no reward is asked for.
    #[test]
    fn reward_percentiles_are_optional() {
        let parse = |params: Value| {
            let Value::Array(params) = params else {
                unreachable!("params are an array");
            };
            FeeHistoryRequest::parse(&raw_params(&Some(params)))
        };
        for params in [
            serde_json::json!(["0x5", "latest"]),
            serde_json::json!(["0x5", "latest", null]),
            serde_json::json!(["0x5", "latest", []]),
        ] {
            let request = parse(params.clone()).unwrap();
            assert!(request.reward_percentiles.is_empty(), "{params}");
            assert_eq!(request.block_count, 5);
        }
        assert_eq!(
            parse(serde_json::json!(["0x5", "latest", [25.0, 75.0]]))
                .unwrap()
                .reward_percentiles,
            vec![25.0, 75.0]
        );
        for params in [
            serde_json::json!(["0x5"]),
            serde_json::json!(["0x5", "latest", [], "extra"]),
        ] {
            assert!(
                matches!(parse(params.clone()), Err(RpcErr::BadParams(_))),
                "{params}"
            );
        }
    }

    /// A fee history of 0 blocks SHALL report `oldestBlock` as the quantity `0x0`, with
    /// empty lists and no `reward`, whether percentiles are asked for or not.
    #[tokio::test]
    async fn zero_blocks_give_oldest_block_zero_and_no_reward() {
        let storage = setup_store().await;
        add_eip1559_tx_blocks(&storage, 3, 2).await;
        let context = default_context_with_storage(storage).await;
        for reward_percentiles in [vec![], vec![50.0]] {
            let request = FeeHistoryRequest {
                block_count: 0,
                newest_block: BlockIdentifier::Number(3),
                reward_percentiles: reward_percentiles.clone(),
            };
            let value = request.handle(context.clone()).await.unwrap();
            assert_eq!(
                value,
                serde_json::json!({
                    "oldestBlock": "0x0",
                    "baseFeePerGas": [],
                    "baseFeePerBlobGas": [],
                    "gasUsedRatio": [],
                    "blobGasUsedRatio": [],
                }),
                "{reward_percentiles:?}"
            );
            let RpcOutput::Raw(raw) = request.handle_raw(context.clone()).await.unwrap() else {
                panic!("expected a serialized result");
            };
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), value);
        }
    }

    /// Rewards over a block whose body is stored but whose receipts are not SHALL fail,
    /// never weigh it by nothing: as missing data above the earliest block with history,
    /// and as pruned history at it, where a snap pivot keeps no receipts. The history
    /// without rewards does not need them.
    #[tokio::test]
    async fn rewards_over_a_block_without_receipts_fail() {
        let storage = setup_store().await;
        store_block(&storage, 1, 1_000, vec![tipping(1_000, 1)], Some(&[21_000])).await;
        store_block(&storage, 2, 1_000, vec![tipping(1_000, 2)], None).await;
        store_block(&storage, 3, 1_000, vec![tipping(1_000, 3)], Some(&[21_000])).await;
        let context = default_context_with_storage(storage).await;

        let error = served(&context, 3, 3, &[50.0]).await.unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == "Could not get receipts for block 2"),
            "{error:?}"
        );
        assert!(served(&context, 3, 3, &[]).await.is_ok());

        context
            .storage
            .update_earliest_block_number(2)
            .await
            .unwrap();
        let error = served(&context, 3, 3, &[50.0]).await.unwrap_err();
        assert!(
            matches!(error, RpcErr::PrunedHistoryUnavailable(_)),
            "{error:?}"
        );
    }
}
