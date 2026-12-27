//! Gas price estimation for `eth_gasPrice` RPC method.
//!
//! This module implements the gas price oracle that estimates a reasonable
//! gas price based on recent block history and network conditions.

use crate::eth::gas_tip_estimator::estimate_gas_tip;
use crate::rpc::{RpcApiContext, RpcHandler, TypedRpcHandler};
use crate::utils::RpcErr;
use ethrex_blockchain::BlockchainType;
use ethrex_common::U256;
use serde_json::{Value, value::RawValue};

/// Handler for the `eth_gasPrice` RPC method.
///
/// Returns the current gas price in wei as a hexadecimal string.
/// The price is calculated as: `base_fee + estimated_priority_fee + operator_fee (L2 only)`.
///
/// # Algorithm
///
/// 1. Gets the base fee from the latest block header
/// 2. Estimates a reasonable priority fee (gas tip) by analyzing recent transactions
/// 3. For L2 nodes, adds the operator fee if configured
///
/// # Example Response
///
/// ```json
/// "0x3b9aca00"  // 1 Gwei in hexadecimal
/// ```
#[derive(Debug, Clone)]
pub struct GasPrice;

impl RpcHandler for GasPrice {
    fn parse(_: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(GasPrice {})
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(&context).await.map(Value::String)
    }
}

impl TypedRpcHandler for GasPrice {
    type Output = String;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<String, RpcErr> {
        // The canonical head, from memory: the same header the latest number resolves to.
        let latest_header = context.storage.try_get_latest_block_header()?;
        let Some(base_fee) = latest_header.base_fee_per_gas else {
            return Err(RpcErr::Internal(
                "Error calculating gas price: missing base_fee on block".to_string(),
            ));
        };
        let estimated_gas_tip = estimate_gas_tip(
            &context.gas_tip_estimator,
            &context.storage,
            context.blockchain.options.min_tip_wei,
        )
        .await?;
        // To complete the gas price, we need to add the base fee to the estimated gas tip.
        let mut gas_price = estimated_gas_tip.saturating_add(U256::from(base_fee));

        // Add the operator fee to the gas price if configured
        if let BlockchainType::L2(l2_config) = &context.blockchain.options.r#type {
            let fee_config = *l2_config
                .fee_config
                .read()
                .map_err(|_| RpcErr::Internal("Fee config lock was poisoned".to_string()))?;
            if let Some(operator_fee_config) = &fee_config.operator_fee_config {
                gas_price =
                    gas_price.saturating_add(U256::from(operator_fee_config.operator_fee_per_gas));
            }
        }

        Ok(format!("0x{gas_price:x}"))
    }
}

#[cfg(test)]
mod tests {
    use super::GasPrice;
    use crate::test_utils::{
        BASE_PRICE_IN_WEI, add_blocks_with_transactions, add_eip1559_tx_blocks,
        add_legacy_tx_blocks, add_mixed_tx_blocks, setup_store, tx_with_tip,
    };

    use crate::test_utils::default_context_with_storage;
    use crate::{
        rpc::{RpcApiContext, RpcHandler, map_http_requests},
        utils::{RpcRequest, parse_json_hex, value_to_raw},
    };
    use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType, L2Config};
    use ethrex_common::{
        U256,
        types::{
            MIN_GAS_TIP,
            fee_config::{FeeConfig, OperatorFeeConfig},
        },
    };
    use serde_json::json;

    #[tokio::test]
    async fn test_for_legacy_txs() {
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;

        add_legacy_tx_blocks(&context.storage, 100, 10).await;

        let gas_price = GasPrice {};
        let response = gas_price.handle(context.clone()).await.unwrap();
        let parsed_result = parse_json_hex(&value_to_raw(&response)).unwrap();
        assert_eq!(parsed_result, 2 * BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_for_eip_1559_txs() {
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;

        add_eip1559_tx_blocks(&context.storage, 100, 10).await;

        let gas_price = GasPrice {};
        let response = gas_price.handle(context.clone()).await.unwrap();
        let parsed_result = parse_json_hex(&value_to_raw(&response)).unwrap();
        assert_eq!(parsed_result, 2 * BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_with_mixed_transactions() {
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;

        add_mixed_tx_blocks(&context.storage, 100, 10).await;

        let gas_price = GasPrice {};
        let response = gas_price.handle(context.clone()).await.unwrap();
        let parsed_result = parse_json_hex(&value_to_raw(&response)).unwrap();
        assert_eq!(parsed_result, 2 * BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_with_not_enough_blocks_or_transactions() {
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;

        add_mixed_tx_blocks(&context.storage, 100, 0).await;

        let gas_price = GasPrice {};
        let response = gas_price.handle(context.clone()).await.unwrap();
        let parsed_result = parse_json_hex(&value_to_raw(&response)).unwrap();
        assert_eq!(parsed_result, BASE_PRICE_IN_WEI + MIN_GAS_TIP);
    }

    #[tokio::test]
    async fn test_with_no_blocks_but_genesis() {
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;
        let gas_price = GasPrice {};
        // genesis base fee is = BASE_PRICE_IN_WEI
        let expected_gas_price = BASE_PRICE_IN_WEI + MIN_GAS_TIP;
        let response = gas_price.handle(context.clone()).await.unwrap();
        let parsed_result = parse_json_hex(&value_to_raw(&response)).unwrap();
        assert_eq!(parsed_result, expected_gas_price);
    }

    #[tokio::test]
    async fn a_price_above_u64_is_returned_in_full() {
        let context = default_context_with_storage(setup_store().await).await;
        // The base fee is 10^9 wei, so tip plus base fee is 2^64 + 10^9 - 1: a sum of u64s wraps.
        let tip = U256::from(u64::MAX);
        add_blocks_with_transactions(&context.storage, 1, vec![tx_with_tip(tip)]).await;
        let response = GasPrice {}.handle(context.clone()).await.unwrap();
        assert_eq!(response, json!("0x1000000003b9ac9ff"));

        // On an L2 the operator fee is added too.
        let fee_config = FeeConfig {
            operator_fee_config: Some(OperatorFeeConfig {
                operator_fee_vault: Default::default(),
                operator_fee_per_gas: u64::MAX,
            }),
            ..Default::default()
        };
        let mut l2_context = RpcApiContext::clone(&context);
        l2_context.blockchain = std::sync::Arc::new(Blockchain::new(
            context.storage.clone(),
            BlockchainOptions {
                r#type: BlockchainType::L2(L2Config {
                    fee_config: std::sync::Arc::new(std::sync::RwLock::new(fee_config)),
                }),
                ..Default::default()
            },
        ));
        let response = GasPrice {}.handle(l2_context).await.unwrap();
        assert_eq!(response, json!("0x2000000003b9ac9fe"));
    }

    #[tokio::test]
    async fn request_smoke_test() {
        let raw_json = json!(
        {
            "jsonrpc":"2.0",
            "method":"eth_gasPrice",
            "id":1
        });
        // base_fee (0x3b9aca00) + the estimated tip, which the node floors at
        // `--mempool.min-tip` (shipped default 1 wei) so this RPC can never
        // suggest a price its own mempool would reject. The sampled txs here
        // have a 0 effective tip, so the floor is what shows up in the total.
        let expected_response = json!("0x3b9aca01");
        let request: RpcRequest = serde_json::from_value(raw_json).expect("Test json is not valid");
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;

        add_legacy_tx_blocks(&context.storage, 100, 1).await;

        let response = map_http_requests(&request, context.clone()).await.unwrap();
        assert_eq!(response, expected_response)
    }
}
