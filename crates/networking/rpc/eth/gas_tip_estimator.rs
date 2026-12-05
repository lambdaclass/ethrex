use ethrex_common::{H256, U256, types::MIN_GAS_TIP};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use tracing::error;

use crate::utils::RpcErr;

// TODO: Maybe these constants should be some kind of config.
/// How many transactions to take as a price sample from a block.
const TXS_SAMPLE_SIZE: usize = 3;
/// How many blocks we'll go back to calculate the estimate.
const BLOCK_RANGE_LOWER_BOUND_DEC: u64 = 20;
/// Tips below this are not sampled, like geth's default `--gpo.ignoreprice`.
const IGNORE_TIP_BELOW: u64 = 2;

#[derive(Debug, Clone)]
/// Struct in charge of performing gas tip estimations & saving latest results for following estimations
pub struct GasTipEstimator {
    // The latest block hash for which the gas tip estimation was performed
    pub last_hash: H256,
    // The latest estimated gas tip
    pub last_tip: u64,
}

impl GasTipEstimator {
    // Creates a new GasTipEstimator with default tip
    pub fn new() -> GasTipEstimator {
        Self {
            last_hash: H256::default(),
            last_tip: MIN_GAS_TIP,
        }
    }

    // The following comment is taken from the implementation of gas_price and is still valid, the logic was just moved here.

    // Disclaimer:
    // This estimation is somewhat based on how currently go-ethereum does it.
    // Reference: https://github.com/ethereum/go-ethereum/blob/368e16f39d6c7e5cce72a92ec289adbfbaed4854/eth/gasprice/gasprice.go#L153
    // Although it will (probably) not yield the same result.
    // The idea here is to:
    // - Take the last 20 blocks (100% arbitrary, this could be more or less blocks)
    // - For each block, take the 3 txs with the lowest gas price (100% arbitrary)
    // - Join every fetched tx into a single vec and sort it.
    // - Return the one in the middle (what is also known as the 'median sample')
    // The intuition here is that we're sampling already accepted transactions,
    // fetched from recent blocks, so they should be real, representative values.
    // This specific implementation probably is not the best way to do this
    // but it works for now for a simple estimation, in the future
    // we can look into more sophisticated estimation methods, if needed.
    /// Estimate Gas Price based on already accepted transactions,
    /// as per the spec, this will be returned in wei.
    /// `min_tip_wei` is the node's mempool admission floor
    /// (`--mempool.min-tip`). The estimate is clamped up to it so this RPC can
    /// never suggest a tip our own admission would then reject: the samples are
    /// historical effective tips, which can sit below the floor on a quiet
    /// chain, right after an operator raises the floor, or via the empty-block
    /// fallback to `last_tip`.
    pub async fn estimate_gas_tip(
        &mut self,
        storage: &Store,
        min_tip_wei: u64,
    ) -> Result<u64, RpcErr> {
        let latest_block_number = storage.get_latest_block_number()?;
        let latest_block_hash = storage
            .get_canonical_block_hash(latest_block_number)
            .await?
            .ok_or(RpcErr::Internal(format!(
                "Latest Block {latest_block_number} not cannonical"
            )))?;
        // Check if we already estimated the gas tip for this block
        if self.last_hash == latest_block_hash {
            return Ok(self.last_tip.max(min_tip_wei));
        }
        let block_range_lower_bound =
            latest_block_number.saturating_sub(BLOCK_RANGE_LOWER_BOUND_DEC);
        // These are the blocks we'll use to estimate the price.
        let block_range = block_range_lower_bound..=latest_block_number;
        if block_range.is_empty() {
            error!(
                "Calculated block range from block {} \
                up to block {} for gas price estimation is empty",
                block_range_lower_bound, latest_block_number
            );
            return Err(RpcErr::Internal("Error calculating gas price".to_string()));
        }
        let mut results: Vec<U256> = vec![];
        // TODO: Estimating gas price involves querying multiple blocks
        // and doing some calculations with each of them, let's consider
        // caching this result, also we can have a specific DB method
        // that returns a block range to not query them one-by-one.
        for block_num in block_range {
            let Some(block_body) = storage.get_block_body(block_num).await? else {
                error!(
                    "Block body for block number {block_num} is missing but is below the latest known block!"
                );
                return Err(RpcErr::Internal(
                    "Error calculating gas price: missing data".to_string(),
                ));
            };

            let header = storage.get_block_header(block_num).ok().flatten();
            let base_fee = header.as_ref().and_then(|header| header.base_fee_per_gas);
            let coinbase = header.as_ref().map(|header| header.coinbase);

            // Previously we took the gas_price, now we take the effective_gas_tip and add the base_fee in the RPC
            // call if needed.
            let mut tips = block_body
                .transactions
                .into_iter()
                .filter_map(|tx| Some((tx.effective_gas_tip(base_fee)?, tx)))
                .filter(|(tip, _)| *tip >= U256::from(IGNORE_TIP_BELOW))
                .collect::<Vec<_>>();
            tips.sort_by_key(|(tip, _)| *tip);

            // Like geth, skip the block producer's own transactions: builders pay the
            // proposer from the coinbase with a zero tip, so the cheapest transactions of
            // almost every mainnet block would otherwise be those payments. Senders are
            // recovered lazily, only until the sample is full; a canonical block's senders
            // always recover.
            results.extend(
                tips.into_iter()
                    .filter(|(_, tx)| {
                        coinbase.is_none_or(|coinbase| {
                            tx.sender(&NativeCrypto)
                                .ok()
                                .is_none_or(|sender| sender != coinbase)
                        })
                    })
                    .map(|(tip, _)| tip)
                    .take(TXS_SAMPLE_SIZE),
            );
        }
        results.sort();

        // If we cannot get a median sample due to blocks being empty, use the last calculated tip
        let last_tip_u256 = U256::from(self.last_tip);
        let estimated_tip = *results.get(results.len() / 2).unwrap_or(&last_tip_u256);
        // Gas tips in practice always fit in u64; clamp to u64::MAX if somehow larger
        let estimated_tip = u64::try_from(estimated_tip).unwrap_or(u64::MAX);

        // Update last estimation results
        self.last_hash = latest_block_hash;
        self.last_tip = estimated_tip;

        // Cache the raw estimate but return the floored value, so a later change
        // to `--mempool.min-tip` is reflected without waiting for a new block.
        Ok(estimated_tip.max(min_tip_wei))
    }
}

impl Default for GasTipEstimator {
    fn default() -> Self {
        Self::new()
    }
}

// Tests for the estimate_gas_tip function.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        BASE_PRICE_IN_WEI, add_blocks_with_coinbase, add_eip1559_tx_blocks, add_empty_blocks,
        add_legacy_tx_blocks, add_mixed_tx_blocks, setup_store,
    };
    use ethrex_common::{
        Address,
        types::{EIP1559Transaction, Transaction, TxKind},
    };
    use ethrex_crypto::Crypto;
    use secp256k1::SecretKey;

    #[tokio::test]
    async fn test_for_legacy_txs() {
        let storage = setup_store().await;
        add_legacy_tx_blocks(&storage, 20, 10).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        // The first transaction of each block tips 0 and is not sampled, so the
        // samples are 1, 2 and 3 gwei.
        assert_eq!(gas_tip, 2 * BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_for_eip1559_txs() {
        let storage = setup_store().await;
        add_eip1559_tx_blocks(&storage, 20, 10).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        // The first transaction of each block tips 0 and is not sampled, so the
        // samples are 1, 2 and 3 gwei.
        assert_eq!(gas_tip, 2 * BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_for_mixed_txs() {
        let storage = setup_store().await;
        add_mixed_tx_blocks(&storage, 20, 10).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        // The first transaction of each block tips 0 and is not sampled, so the
        // samples are 1, 2 and 3 gwei.
        assert_eq!(gas_tip, 2 * BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_for_no_blocks() {
        let storage = setup_store().await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, MIN_GAS_TIP);
    }

    #[tokio::test]
    async fn estimate_is_floored_at_the_mempool_min_tip() {
        // The suggestion this RPC returns must never sit below the node's own
        // admission floor, or a client following it would have its tx rejected
        // by our mempool. Samples here are far below the floor, and the
        // empty-block fallback path is exercised too.
        let storage = setup_store().await;
        add_empty_blocks(&storage, 20).await;

        const FLOOR: u64 = 1_000_000;
        let mut estimator = GasTipEstimator::new();
        let floored = estimator.estimate_gas_tip(&storage, FLOOR).await.unwrap();
        assert!(
            floored >= FLOOR,
            "estimate {floored} must not be below the configured floor {FLOOR}"
        );

        // The cached value is the raw estimate, so lowering the floor on a
        // later call returns the unfloored estimate rather than a stale clamp.
        let unfloored = estimator.estimate_gas_tip(&storage, 0).await.unwrap();
        assert_eq!(
            unfloored, MIN_GAS_TIP,
            "cache must hold the raw estimate, not the previously floored value"
        );
    }

    fn signed_tx(secret: &SecretKey, nonce: u64, tip: u64) -> Transaction {
        let mut tx = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: tip,
            max_fee_per_gas: BASE_PRICE_IN_WEI + tip,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0xaa)),
            ..Default::default()
        };
        let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
            .signing_payload()
            .unwrap()
            .unwrap();
        let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, secret)
            .serialize_compact();
        tx.signature_r = U256::from_big_endian(&signature[..32]);
        tx.signature_s = U256::from_big_endian(&signature[32..]);
        tx.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
        Transaction::EIP1559Transaction(tx)
    }

    /// Builders pay the proposer from the block's coinbase with a zero tip, so those
    /// payments are among the cheapest transactions of most mainnet blocks. Like geth,
    /// the estimate skips them and tips below 2 wei instead of sampling them.
    #[tokio::test]
    async fn skips_coinbase_payments_and_dust_tips() {
        let storage = setup_store().await;
        let builder = SecretKey::from_byte_array(&[0x11; 32]).unwrap();
        let user = SecretKey::from_byte_array(&[0x22; 32]).unwrap();
        let coinbase = signed_tx(&builder, 0, 0).sender(&NativeCrypto).unwrap();
        // Each filter alone still leaves a cheap sample in every block: the builder
        // payments tip 10 wei, above the dust threshold, and the dust tips 1 wei.
        let txs = vec![
            signed_tx(&builder, 0, 10),
            signed_tx(&builder, 1, 10),
            signed_tx(&user, 0, 1),
            signed_tx(&user, 1, 1),
            signed_tx(&user, 2, BASE_PRICE_IN_WEI),
            signed_tx(&user, 3, BASE_PRICE_IN_WEI),
            signed_tx(&user, 4, BASE_PRICE_IN_WEI),
        ];
        add_blocks_with_coinbase(&storage, 20, coinbase, txs).await;

        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, BASE_PRICE_IN_WEI);
    }

    #[tokio::test]
    async fn test_for_empty_blocks() {
        let storage = setup_store().await;
        add_empty_blocks(&storage, 20).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, MIN_GAS_TIP);
    }
}
