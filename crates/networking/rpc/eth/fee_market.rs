use ethrex_blockchain::payload::calc_gas_limit;
use ethrex_common::{
    U256,
    constants::GAS_PER_BLOB,
    types::{
        Block, BlockHeader, BlockNumber, ChainConfig, ELASTICITY_MULTIPLIER, Fork,
        ForkBlobSchedule, Transaction, calc_excess_blob_gas, calculate_base_fee_per_blob_gas,
        calculate_base_fee_per_gas,
    },
};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    eth::block::{get_block_body, pruned_history, run_build},
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler},
    types::block_identifier::BlockIdentifier,
    utils::{RpcErr, parse_json_hex},
};
use ethrex_storage::Store;

// Those are some offspec constants
const MAX_PERCENTILE_ARRAY_LEN: usize = 128;
const MAX_BLOCK_COUNT: u64 = 1024;

#[derive(Clone, Debug)]
pub struct FeeHistoryRequest {
    pub block_count: u64,
    pub newest_block: BlockIdentifier,
    pub reward_percentiles: Vec<f32>,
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
        let rp: Vec<f32> = serde_json::from_str(params[2].get())?;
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
    /// The request's fee history, handed to `finish`. A history of more than one block, or
    /// with rewards, is read, computed and finished on a blocking thread once a build
    /// permit is free, so its header and body reads, its sorts and its serialization stay
    /// off the async workers.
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
        let inline = start_block == end_block && self.reward_percentiles.is_empty();
        let mut retried = false;
        loop {
            let scan = FeeHistoryScan {
                storage: storage.clone(),
                config: storage.get_chain_config(),
                start_block,
                end_block,
                reward_percentiles: self.reward_percentiles.clone(),
                gas_ceil: context.gas_ceil,
            };
            let missing_body =
                match run_build(context, inline, move || Ok(scan.run()?.map(finish))).await? {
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

/// The blocks a fee history covers and what it needs to compute it, on any thread.
struct FeeHistoryScan {
    storage: Store,
    config: ChainConfig,
    start_block: BlockNumber,
    end_block: BlockNumber,
    reward_percentiles: Vec<f32>,
    gas_ceil: u64,
}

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
        let mut reward = Vec::<Vec<u64>>::with_capacity(block_count);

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
                reward.push(calculate_percentiles_for_block(
                    Block::new(header, body),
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
                .map(|v| v.into_iter().map(u64_to_hex_str).collect())
                .collect(),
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

fn calculate_percentiles_for_block(block: Block, percentiles: &[f32]) -> Vec<u64> {
    let base_fee_per_gas = block.header.base_fee_per_gas.unwrap_or_default();
    let mut effective_priority_fees: Vec<u64> = block
        .body
        .transactions
        .into_iter()
        .map(|t: Transaction| match t {
            Transaction::LegacyTransaction(_) | Transaction::EIP2930Transaction(_) => 0,
            Transaction::EIP1559Transaction(t) => t
                .max_priority_fee_per_gas
                .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas)),
            Transaction::EIP4844Transaction(t) => t
                .max_priority_fee_per_gas
                .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas)),
            Transaction::EIP7702Transaction(t) => t
                .max_priority_fee_per_gas
                .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas)),
            Transaction::PrivilegedL2Transaction(t) => t
                .max_priority_fee_per_gas
                .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas)),
            Transaction::FeeTokenTransaction(t) => t
                .max_priority_fee_per_gas
                .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas)),
            Transaction::FrameTransaction(t) => t
                .max_priority_fee_per_gas
                .min(t.max_fee_per_gas.saturating_sub(base_fee_per_gas)),
        })
        .collect();

    effective_priority_fees.sort();
    let t_len = effective_priority_fees.len() as f32;

    percentiles
        .iter()
        .map(|x: &f32| {
            let i = (x * t_len / 100_f32) as usize;
            effective_priority_fees.get(i).cloned().unwrap_or_default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_utils::{add_eip1559_tx_blocks, default_context_with_storage, setup_store};

    async fn fee_history(context: &RpcApiContext, reward_percentiles: Vec<f32>) -> Value {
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
                    let rewards: Vec<String> = calculate_percentiles_for_block(
                        Block::new(header, body),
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
}
