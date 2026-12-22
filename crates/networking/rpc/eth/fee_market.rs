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
    eth::block::{get_block_body, pruned_history, run_scan},
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler},
    types::{block_identifier::BlockIdentifier, receipt::frame_tx_priority_fee_paid},
    utils::{RpcErr, parse_json_hex},
};
use ethrex_storage::Store;

// Those are some offspec constants
pub const MAX_PERCENTILE_ARRAY_LEN: usize = 128;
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
    /// fees too once asked for. A short history all of whose blocks are kept is answered in
    /// place. Any other history of more than one block, or with rewards, is read, computed
    /// and finished on a blocking thread once a scan permit is free, so its header and
    /// body reads, its sorts and its serialization stay off the async workers; there the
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
            .filter(|entry| !need_rewards || entry.sorted_rewards.is_some())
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
    /// the rewards need and the store does not hold, as [`FeeHistoryScan::run`] gives
    /// them. Each block's entry is taken from the cache when kept, with its sorted fees if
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
                .filter(|entry| !need_rewards || entry.sorted_rewards.is_some());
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
/// block's number when its body is needed and not stored.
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
    let max_blob_gas_per_block = blob_schedule_opt
        .map(|schedule| u64::from(schedule.max).saturating_mul(u64::from(GAS_PER_BLOB)));
    let blob_gas_used_ratio = match (header.blob_gas_used, max_blob_gas_per_block) {
        (Some(blob_gas_used), Some(max_blob_gas)) => blob_gas_used as f64 / max_blob_gas as f64,
        _ => 0.0,
    };
    let blob_schedule = blob_schedule_opt.unwrap_or_default();
    let base_fee_per_gas = header.base_fee_per_gas.unwrap_or_default();
    let base_fee_per_blob_gas = calculate_base_fee_per_blob_gas(
        header.excess_blob_gas.unwrap_or_default(),
        blob_schedule.base_fee_update_fraction,
    );
    let sorted_rewards = if need_rewards {
        let Some(body) = storage.get_block_body_by_hash_sync(hash)? else {
            return Ok(Err(block_number));
        };
        let receipts = block_receipts(storage, hash, block_number, body.transactions.len())?;
        Some(
            sorted_rewards(
                &body.transactions,
                &receipts,
                base_fee_per_gas,
                base_fee_per_blob_gas,
            )
            .into(),
        )
    } else {
        None
    };
    Ok(Ok((
        hash,
        FeeHistoryBlockEntry {
            base_fee_per_gas,
            base_fee_per_blob_gas,
            gas_used_ratio: header.gas_used as f64 / header.gas_limit as f64,
            blob_gas_used_ratio,
            sorted_rewards,
        },
    )))
}

/// The receipts of block `block_number`, whose hash is `hash`, one for each of its
/// `tx_count` transactions: rewards weigh each transaction by the gas it used.
fn block_receipts(
    storage: &Store,
    hash: BlockHash,
    block_number: BlockNumber,
    tx_count: usize,
) -> Result<Vec<Receipt>, RpcErr> {
    let receipts = storage.get_receipts_for_block_from_index_sync(&hash, 0, Some(tx_count))?;
    if receipts.len() != tx_count {
        return Err(RpcErr::Internal(format!(
            "Expected {tx_count} receipts for block {block_number}, got {}",
            receipts.len()
        )));
    }
    Ok(receipts)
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
                let rewards = entry.sorted_rewards.as_deref().unwrap_or_default();
                percentiles_of(rewards, reward_percentiles)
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

/// The effective priority fee per gas of each of `transactions` in a block whose base fee
/// is `base_fee_per_gas` and whose blob base fee is `base_fee_per_blob_gas`, with the gas
/// it used, which its receipt among `receipts` gives, sorted by the fee: the rewards
/// `eth_feeHistory` reports a block's percentiles of with [`percentiles_of`].
pub fn sorted_rewards(
    transactions: &[Transaction],
    receipts: &[Receipt],
    base_fee_per_gas: u64,
    base_fee_per_blob_gas: U256,
) -> Vec<(U256, u64)> {
    let mut cumulative_gas_used = 0;
    let mut rewards: Vec<(U256, u64)> = transactions
        .iter()
        .zip(receipts)
        .map(|(transaction, receipt)| {
            let gas_used = receipt
                .cumulative_gas_used
                .saturating_sub(cumulative_gas_used);
            cumulative_gas_used = receipt.cumulative_gas_used;
            let reward = match transaction {
                // What its gas price pays over the base fee, zero for one the base fee
                // leaves invalid.
                Transaction::LegacyTransaction(_) | Transaction::EIP2930Transaction(_) => {
                    transaction
                        .gas_price()
                        .saturating_sub(U256::from(base_fee_per_gas))
                }
                Transaction::EIP1559Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::EIP4844Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::EIP7702Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::PrivilegedL2Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::FeeTokenTransaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                // EIP-8141: the priority fee per gas its settlement paid, which its fee
                // fields, reaching 2**128, keep at 256 bits; zero for a transaction the
                // block's base fees leave invalid.
                Transaction::FrameTransaction(t) => frame_tx_priority_fee_paid(
                    t,
                    gas_used,
                    U256::from(base_fee_per_gas),
                    base_fee_per_blob_gas,
                )
                .unwrap_or_default(),
            };
            (reward, gas_used)
        })
        .collect();
    rewards.sort_by_key(|&(reward, _)| reward);
    rewards
}

/// The reward at each of `percentiles`, in increasing order, among a block's `sorted`
/// rewards, each with the gas its transaction used: weighted by that gas, as
/// `eth_feeHistory` asks, the reward of the first transaction in reward order at which
/// the gas used so far reaches the percentile of the gas the block's transactions used,
/// or of the last one. `0` for a block without transactions.
pub fn percentiles_of(sorted: &[(U256, u64)], percentiles: &[f64]) -> Vec<U256> {
    let total_gas_used = sorted
        .iter()
        .fold(0u64, |total, &(_, gas_used)| total.saturating_add(gas_used));
    let mut index = 0;
    let mut gas_used_so_far = sorted.first().map_or(0, |&(_, gas_used)| gas_used);
    percentiles
        .iter()
        .map(|&percentile| {
            let threshold = (total_gas_used as f64 * percentile / 100.0) as u64;
            while gas_used_so_far < threshold
                && let Some(&(_, gas_used)) = sorted.get(index + 1)
            {
                index += 1;
                gas_used_so_far = gas_used_so_far.saturating_add(gas_used);
            }
            sorted
                .get(index)
                .map_or_else(U256::zero, |&(reward, _)| reward)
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
            let max_blob_gas_per_block = blob_schedule_opt
                .map(|schedule| u64::from(schedule.max).saturating_mul(u64::from(GAS_PER_BLOB)));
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
                    project_next_block_base_fee_values(&header, blob_schedule_opt, fork, gas_ceil)?;
            }
            // Only the rewards need the block's transactions and receipts, so they are
            // read only when percentiles are requested.
            if !reward_percentiles.is_empty() {
                let block_hash = storage.get_canonical_block_hash_sync(block_number)?;
                let body = match block_hash {
                    Some(block_hash) => storage.get_block_body_by_hash_sync(block_hash)?,
                    None => None,
                };
                let (Some(block_hash), Some(body)) = (block_hash, body) else {
                    return Ok(Err(block_number));
                };
                let receipts = storage.get_receipts_for_block_sync(&block_hash)?;
                if receipts.len() != body.transactions.len() {
                    return Err(RpcErr::Internal(format!(
                        "Expected {} receipts for block {block_number}, got {}",
                        body.transactions.len(),
                        receipts.len()
                    )));
                }
                reward.push(calculate_percentiles_for_block(
                    Block::new(header, body),
                    &receipts,
                    blob_base_fee,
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

// Project base_fee_per_gas and base_fee_per_blob_gas of next block, from provided block. The
// blob base fee is zero without a blob schedule, and an error when no block can follow the
// provided one because its excess blob gas has no next one.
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
    .unwrap_or_default();
    let base_fee_per_blob = match schedule {
        Some(schedule) => {
            let next_excess_blob_gas =
                calc_excess_blob_gas(header, schedule, fork).ok_or_else(|| {
                    RpcErr::Internal(format!(
                        "No excess blob gas follows the one of block {}",
                        header.number
                    ))
                })?;
            calculate_base_fee_per_blob_gas(next_excess_blob_gas, schedule.base_fee_update_fraction)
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
    // Rewards need bodies and receipts, so they start at the earliest block with history,
    // or the one after it when it is a snap pivot, whose body is stored without its
    // receipts. Header fields alone are served below it. Only a range that reaches the
    // earliest block reads whether it is one.
    if with_rewards {
        let mut earliest = storage.get_earliest_block_number().await?;
        if start_block_num <= earliest && has_body_without_receipts(storage, earliest).await? {
            earliest = earliest.saturating_add(1);
        }
        if finish_block_num < earliest {
            return Err(pruned_history(finish_block_num, earliest));
        }
        start_block_num = start_block_num.max(earliest);
    }

    Ok((start_block_num, finish_block_num))
}

/// The rewards at `percentiles` of `block`, whose receipts are `receipts`: each
/// transaction's tip per gas, weighted by the gas it used, which the difference of the
/// cumulative gas of its receipt and the one before gives.
/// Whether block `number`'s body is stored with transactions and their receipts are not,
/// as a snap pivot's until history backfill stores them.
async fn has_body_without_receipts(storage: &Store, number: BlockNumber) -> Result<bool, RpcErr> {
    let Some(body) = storage.get_block_body(number).await? else {
        return Ok(false);
    };
    Ok(!body.transactions.is_empty() && storage.get_receipt(number, 0).await?.is_none())
}

#[cfg(test)]
fn calculate_percentiles_for_block(
    block: Block,
    receipts: &[Receipt],
    base_fee_per_blob_gas: U256,
    percentiles: &[f64],
) -> Vec<U256> {
    let base_fee_per_gas = block.header.base_fee_per_gas.unwrap_or_default();
    let gas_used: Vec<u64> = receipts
        .iter()
        .enumerate()
        .map(|(index, receipt)| {
            let before = index
                .checked_sub(1)
                .and_then(|previous| receipts.get(previous))
                .map_or(0, |previous| previous.cumulative_gas_used);
            receipt.cumulative_gas_used - before
        })
        .collect();
    let mut rewards: Vec<(U256, u64)> = block
        .body
        .transactions
        .into_iter()
        .zip(gas_used)
        .map(|(t, gas_used): (Transaction, u64)| {
            let tip = match t {
                Transaction::LegacyTransaction(_) | Transaction::EIP2930Transaction(_) => {
                    t.gas_price().saturating_sub(U256::from(base_fee_per_gas))
                }
                Transaction::EIP1559Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::EIP4844Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::EIP7702Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::PrivilegedL2Transaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                Transaction::FeeTokenTransaction(t) => t
                    .max_priority_fee_per_gas
                    .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas))
                    .into(),
                // A frame transaction's tip per gas is what its settlement credited the
                // coinbase for the gas it used, at both base fees, its blob gas included.
                Transaction::FrameTransaction(t) => {
                    let base_fee_per_gas = U256::from(base_fee_per_gas);
                    t.fee_budget(base_fee_per_gas, base_fee_per_blob_gas)
                        .map(|budget| {
                            let paid = budget
                                .settle(&t, gas_used, base_fee_per_gas, base_fee_per_blob_gas)
                                .priority_fee_paid;
                            if gas_used == 0 {
                                U256::zero()
                            } else {
                                paid / U256::from(gas_used)
                            }
                        })
                        .unwrap_or_default()
                }
            };
            (tip, gas_used)
        })
        .collect();
    rewards.sort_by_key(|(reward, _)| *reward);

    // Each percentile's reward is that of the first transaction, in reward order, whose
    // gas and that of every transaction before it reach the percentile of all the gas.
    let total: u64 = rewards.iter().map(|(_, gas_used)| gas_used).sum();
    let mut prefix = Vec::with_capacity(rewards.len());
    let mut sum = 0;
    for (_, gas_used) in &rewards {
        sum += gas_used;
        prefix.push(sum);
    }
    percentiles
        .iter()
        .map(|p| {
            let threshold = (total as f64 * *p / 100.0) as u64;
            let position = prefix
                .iter()
                .position(|&used| used >= threshold)
                .unwrap_or(prefix.len().saturating_sub(1));
            rewards
                .get(position)
                .map(|(reward, _)| *reward)
                .unwrap_or_default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_utils::{add_eip1559_tx_blocks, default_context_with_storage, setup_store};

    /// A receipt of each of `transactions`, the `i`-th using `gas_used[i]`.
    fn receipts_using(transactions: &[Transaction], gas_used: &[u64]) -> Vec<Receipt> {
        let mut cumulative_gas_used = 0;
        transactions
            .iter()
            .zip(gas_used)
            .map(|(transaction, gas_used)| {
                cumulative_gas_used += gas_used;
                Receipt::new(transaction.tx_type(), true, cumulative_gas_used, Vec::new())
            })
            .collect()
    }

    /// EIP-8141: a frame transaction's reward is the tip its settlement pays once both base
    /// fees are covered, its blob gas at the block's blob base fee included, and its fee
    /// fields reach 2**128, so the reward is kept past `u64`.
    #[test]
    fn a_blob_carrying_frame_transaction_reward_covers_its_blob_gas_at_full_width() {
        use ethrex_common::{constants::GAS_PER_BLOB, types::FrameTransaction};
        let (base_fee, blob_base_fee) = (7u64, U256::from(1_000u64));
        let tip = (U256::one() << 64) + 5;
        let mut tx = FrameTransaction {
            max_priority_fee_per_gas: U256::one() << 65,
            blob_versioned_hashes: vec![ethrex_common::H256::repeat_byte(1)],
            ..Default::default()
        };
        let max_gas = tx.max_gas();
        tx.max_fee = U256::from(max_gas) * (U256::from(base_fee) + tip)
            + U256::from(GAS_PER_BLOB) * blob_base_fee;
        let block = vec![Transaction::FrameTransaction(tx)];
        // All of its gas used, so the escrow holds no more than the tip `GASPRICE` reports.
        let receipts = receipts_using(&block, &[max_gas]);

        assert_eq!(
            sorted_rewards(&block, &receipts, base_fee, blob_base_fee),
            [(tip, max_gas)],
            "the reward is the tip left once the blob gas is paid for"
        );
        assert!(
            sorted_rewards(&block, &receipts, base_fee, U256::zero())[0].0 > tip,
            "the blob base fee makes no difference to the reward"
        );
        let header = BlockHeader {
            base_fee_per_gas: Some(base_fee),
            ..Default::default()
        };
        let body = ethrex_common::types::BlockBody {
            transactions: block,
            ..Default::default()
        };
        assert_eq!(
            calculate_percentiles_for_block(
                Block::new(header, body),
                &receipts,
                blob_base_fee,
                &[50.0]
            ),
            [tip]
        );
    }

    /// EIP-8141: a frame transaction that leaves gas unused pays its priority fee out of
    /// the escrow that gas releases, so its reward is the priority fee its settlement paid
    /// per gas used, above the tip `GASPRICE` reported to its frames.
    #[test]
    fn a_frame_transaction_reward_is_the_tip_its_settlement_paid() {
        use ethrex_common::types::FrameTransaction;
        let base_fee = 7u64;
        let mut tx = FrameTransaction {
            max_priority_fee_per_gas: U256::from(10),
            ..Default::default()
        };
        let max_gas = tx.max_gas();
        // One wei per gas over the base fee: `GASPRICE` reports a tip of one.
        tx.max_fee = U256::from(max_gas) * U256::from(base_fee + 1);
        let gas_used = max_gas / 2;
        let budget = tx
            .fee_budget(U256::from(base_fee), U256::zero())
            .expect("the base fee is covered");
        assert_eq!(budget.gas_price, U256::from(base_fee + 1));
        // The escrow left once the gas used is burned, capped by the tip per gas.
        let paid = (U256::from(max_gas) * U256::from(base_fee + 1)
            - U256::from(gas_used) * U256::from(base_fee))
        .min(U256::from(10 * gas_used));
        let expected = paid / U256::from(gas_used);
        assert!(expected > U256::one());

        let block = vec![Transaction::FrameTransaction(tx)];
        let receipts = receipts_using(&block, &[gas_used]);
        assert_eq!(
            sorted_rewards(&block, &receipts, base_fee, U256::zero()),
            [(expected, gas_used)]
        );
        // A frame transaction that used no gas paid no priority fee.
        let receipts = receipts_using(&block, &[0]);
        assert_eq!(
            sorted_rewards(&block, &receipts, base_fee, U256::zero()),
            [(U256::zero(), 0)]
        );
    }

    /// `eth_feeHistory` weighs each reward by the gas its transaction used: a percentile's
    /// reward is that of the first transaction, in reward order, at which the gas used so
    /// far reaches the percentile of the block's gas used. A block's only transaction
    /// gives every percentile, the 100th too, and a block without transactions zero.
    #[test]
    fn reward_percentiles_are_weighted_by_gas_used() {
        let only = [(U256::from(5), 21_000)];
        assert_eq!(
            percentiles_of(&only, &[0.0, 50.0, 100.0]),
            [U256::from(5); 3]
        );

        let rewards = [
            (U256::from(1), 21_000),
            (U256::from(2), 21_000),
            (U256::from(10), 958_000),
        ];
        assert_eq!(
            percentiles_of(&rewards, &[0.0, 2.0, 2.1, 4.2, 50.0, 100.0]),
            [1, 1, 1, 2, 10, 10].map(U256::from),
            "a reward counts for the gas its transaction used, not once"
        );
        assert_eq!(percentiles_of(&[], &[0.0, 100.0]), [U256::zero(); 2]);
    }

    /// A legacy or EIP-2930 transaction's reward is what its gas price pays over the base
    /// fee, as for the other types the priority fee it pays, and zero when its gas price
    /// does not cover the base fee.
    #[test]
    fn a_legacy_or_access_list_transaction_reward_is_its_gas_price_over_the_base_fee() {
        use ethrex_common::types::{EIP1559Transaction, EIP2930Transaction, LegacyTransaction};
        let base_fee = 10;
        let block = vec![
            Transaction::LegacyTransaction(LegacyTransaction {
                gas_price: U256::from(25),
                ..Default::default()
            }),
            Transaction::EIP2930Transaction(EIP2930Transaction {
                gas_price: U256::from(13),
                ..Default::default()
            }),
            Transaction::LegacyTransaction(LegacyTransaction {
                gas_price: U256::from(7),
                ..Default::default()
            }),
            Transaction::EIP1559Transaction(EIP1559Transaction {
                max_fee_per_gas: 20,
                max_priority_fee_per_gas: 4,
                ..Default::default()
            }),
        ];
        let receipts = receipts_using(&block, &[21_000, 30_000, 40_000, 50_000]);
        let sorted = sorted_rewards(&block, &receipts, base_fee, U256::zero());
        assert_eq!(
            sorted,
            [
                (U256::zero(), 40_000),
                (U256::from(3), 30_000),
                (U256::from(4), 50_000),
                (U256::from(15), 21_000),
            ]
        );
        // Of 141,000 gas: 40,000 at zero, 70,000 by three, 120,000 by four, all by 15.
        let percentiles = [0.0, 28.0, 30.0, 85.0, 86.0, 100.0];
        let expected = [0, 0, 3, 4, 15, 15].map(U256::from);
        assert_eq!(percentiles_of(&sorted, &percentiles), expected);
        let header = BlockHeader {
            base_fee_per_gas: Some(base_fee),
            ..Default::default()
        };
        let body = ethrex_common::types::BlockBody {
            transactions: block,
            ..Default::default()
        };
        assert_eq!(
            calculate_percentiles_for_block(
                Block::new(header, body),
                &receipts,
                U256::zero(),
                &percentiles
            ),
            expected
        );
    }

    /// Stores the receipts of canonical blocks `numbers`, each transaction using 21,000
    /// gas more than the one before it: rewards weigh transactions by the gas they used.
    async fn store_receipts(storage: &Store, numbers: std::ops::RangeInclusive<u64>) {
        for number in numbers {
            let hash = storage
                .get_canonical_block_hash_sync(number)
                .unwrap()
                .unwrap();
            let transactions = storage
                .get_block_body(number)
                .await
                .unwrap()
                .unwrap()
                .transactions;
            let gas_used: Vec<u64> = (1..=transactions.len() as u64)
                .map(|index| index * 21_000)
                .collect();
            storage
                .add_receipts(hash, receipts_using(&transactions, &gas_used))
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
        store_receipts(&storage, 1..=5).await;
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
        store_receipts(&storage, 1..=5).await;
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
                    let receipts = storage.get_receipts_for_block_sync(&header.hash()).unwrap();
                    let body = storage.get_block_body(number).await.unwrap().unwrap();
                    let blob_base_fee = calculate_base_fee_per_blob_gas(
                        header.excess_blob_gas.unwrap_or_default(),
                        storage
                            .get_chain_config()
                            .get_fork_blob_schedule(header.timestamp)
                            .unwrap_or_default()
                            .base_fee_update_fraction,
                    );
                    let rewards: Vec<String> = calculate_percentiles_for_block(
                        Block::new(header, body),
                        &receipts,
                        blob_base_fee,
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
                    max_fee_per_gas: 999_000_000 + (number * (i + 1) * 31_337) % 500_000_000,
                    max_priority_fee_per_gas: (number + i + u64::from(tag)) * 1_000,
                    ..Default::default()
                })
            })
            .collect()
    }

    /// The gas the `index`-th transaction of a block at `number` tagged `tag` used.
    fn varied_gas_used(number: u64, tag: u8, index: u64) -> u64 {
        21_000 + ((number * 7 + index * 13 + u64::from(tag)) % 50) * 1_000
    }

    /// Stores blocks `numbers` tagged `tag` as canonical, each with its receipts and in
    /// full except the ones `headers_only` lists, stored without their bodies, and returns
    /// their hashes.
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
            canonical.push((number, block.hash()));
            let gas_used: Vec<u64> = (0..block.body.transactions.len() as u64)
                .map(|index| varied_gas_used(number, tag, index))
                .collect();
            storage
                .add_receipts(
                    block.hash(),
                    receipts_using(&block.body.transactions, &gas_used),
                )
                .await
                .unwrap();
            if headers_only.contains(&number) {
                storage.add_block_headers(vec![block.header]).await.unwrap();
            } else {
                storage.add_block(block).await.unwrap();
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
    /// hold their sorted rewards.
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
                    with_fees + usize::from(entry.sorted_rewards.is_some()),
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

    /// Rewards SHALL start at the first block with receipts, past a snap pivot whose body
    /// is stored without them, while the fields read from headers start at the pivot.
    #[tokio::test]
    async fn rewards_start_past_a_pivot_without_receipts() {
        let storage = setup_store().await;
        add_eip1559_tx_blocks(&storage, 5, 10).await;
        // Block 2 is the pivot: history starts there, and only the blocks executed after
        // it hold receipts.
        storage.update_earliest_block_number(2).await.unwrap();
        store_receipts(&storage, 3..=5).await;
        let context = default_context_with_storage(storage).await;

        let with_rewards = fee_history(&context, vec![50.0]).await;
        assert_eq!(with_rewards["oldestBlock"], "0x3");
        assert_eq!(with_rewards["reward"].as_array().unwrap().len(), 3);
        let without_rewards = fee_history(&context, vec![]).await;
        assert_eq!(without_rewards["oldestBlock"], "0x1");
    }

    /// A reward percentile is kept as the JSON number it was asked as, to double precision:
    /// in a block of two transactions using 30,000,000 gas each, 50.0000017 asks for the
    /// reward at 30,000,001 gas, the second transaction's, where single precision rounds it
    /// to 50 and gives the first's. Computed in place, from the cache or without it.
    #[tokio::test]
    async fn reward_percentiles_keep_double_precision_at_a_gas_boundary() {
        use ethrex_common::types::{BlockBody, EIP1559Transaction};
        use serde_json::value::RawValue;

        let storage = setup_store().await;
        let transactions: Vec<Transaction> = [1, 2]
            .map(|tip| {
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    nonce: tip,
                    max_fee_per_gas: 100,
                    max_priority_fee_per_gas: tip,
                    ..Default::default()
                })
            })
            .to_vec();
        let block = Block::new(
            BlockHeader {
                number: 1,
                timestamp: 12,
                base_fee_per_gas: Some(10),
                gas_limit: 60_000_000,
                gas_used: 60_000_000,
                ..Default::default()
            },
            BlockBody {
                transactions,
                ommers: Default::default(),
                withdrawals: Default::default(),
            },
        );
        let hash = block.hash();
        storage
            .add_receipts(
                hash,
                receipts_using(&block.body.transactions, &[30_000_000, 30_000_000]),
            )
            .await
            .unwrap();
        storage.add_block(block).await.unwrap();
        storage
            .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;

        let params = |percentiles: &str| {
            Some(
                ["\"0x1\"", "\"0x1\"", percentiles]
                    .map(|param| RawValue::from_string(param.to_string()).unwrap())
                    .to_vec(),
            )
        };
        for (percentiles, reward) in [("[50.0000017]", "0x2"), ("[50]", "0x1")] {
            let request = FeeHistoryRequest::parse(&params(percentiles)).unwrap();
            let expected = serde_json::json!([[reward]]);
            let uncached: Value = serde_json::from_slice(
                &uncached(&context, 1, 1, &request.reward_percentiles).await,
            )
            .unwrap();
            assert_eq!(uncached["reward"], expected, "{percentiles} uncached");
            // Filled into the cache, then answered in place from it.
            for _ in 0..2 {
                let RpcOutput::Raw(raw) = request.handle_raw(context.clone()).await.unwrap() else {
                    panic!("expected a serialized result");
                };
                let served: Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(served["reward"], expected, "{percentiles} served");
            }
        }
        assert_eq!(
            FeeHistoryRequest::parse(&params("[50.0000017]"))
                .unwrap()
                .reward_percentiles,
            [50.0000017]
        );
    }

    /// A history up to a block no excess blob gas can follow SHALL be an error, computed or
    /// from kept entries, rather than project a blob base fee that block's child cannot have;
    /// one that ends before it SHALL be answered.
    #[tokio::test]
    async fn a_history_up_to_a_block_without_a_next_excess_blob_gas_is_an_error() {
        let storage = setup_store().await;
        let mut canonical = store_fee_blocks(&storage, 1..=2, 0, &[]).await;
        let last = BlockHeader {
            excess_blob_gas: Some(u64::MAX),
            blob_gas_used: Some(1),
            ..varied_header(3, 0)
        };
        let hash = last.hash();
        canonical.push((3, hash));
        storage.add_block_headers(vec![last]).await.unwrap();
        storage
            .forkchoice_update(canonical, 3, hash, None, None)
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;

        for from in ["the store", "the cache"] {
            let error = served(&context, 3, 3, &[]).await.unwrap_err();
            assert!(
                matches!(&error, RpcErr::Internal(message) if message.contains("excess blob gas")),
                "from {from}: {error:?}"
            );
            assert_eq!(kept_entries(&context, 1, 3), (3, 0), "from {from}");
        }
        served(&context, 2, 2, &[]).await.unwrap();
    }

    /// The blob gas used ratio SHALL be over the exact blob gas limit, also when a schedule
    /// allows so many blobs that their gas passes 32 bits: 2**15 blobs are 2**32 blob gas.
    #[tokio::test]
    async fn the_blob_gas_used_ratio_is_over_a_limit_past_32_bits() {
        let mut storage = setup_store().await;
        let mut config = storage.get_chain_config();
        let timestamp = varied_header(1, 0).timestamp;
        config.blob_schedule.osaka.max = 1 << 15;
        assert_eq!(
            config.get_fork_blob_schedule(timestamp).unwrap().max,
            1 << 15
        );
        storage.set_chain_config(&config).await.unwrap();
        let header = BlockHeader {
            blob_gas_used: Some(1 << 31),
            ..varied_header(1, 0)
        };
        let hash = header.hash();
        storage.add_block_headers(vec![header]).await.unwrap();
        storage
            .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;

        let raw = served(&context, 1, 1, &[]).await.unwrap();
        assert_eq!(raw, uncached(&context, 1, 1, &[]).await);
        let history: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(history["blobGasUsedRatio"], serde_json::json!([0.5]));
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
        }
        assert_eq!(
            served(&context, 30, 30, &percentiles).await.unwrap(),
            uncached(&context, 30, 30, &percentiles).await
        );
    }
}
