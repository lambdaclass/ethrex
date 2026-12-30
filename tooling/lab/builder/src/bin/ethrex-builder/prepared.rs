//! Prepare immutable transaction inputs once, as for the REVM adapter. This
//! module is scoped to the signed mainnet transactions of the Osaka fixtures.
use anyhow::{Result, ensure};
use ethrex_common::{
    Address,
    types::{Block, ChainConfig, Fork},
};
use ethrex_levm::{EVMConfig, Environment, utils::get_base_fee_per_blob_gas, vm::VMType};
use ethrex_vm::backends::levm::calculate_gas_price_for_tx;

pub fn environments(
    block: &Block,
    chain: &ChainConfig,
    senders: &[Address],
) -> Result<Vec<Environment>> {
    let h = &block.header;
    let config = EVMConfig::new_from_chain_config(chain, h);
    ensure!(matches!(config.fork, Fork::Osaka | Fork::BPO1 | Fork::BPO2));
    ensure!(senders.len() == block.body.transactions.len());
    let base = h.base_fee_per_gas.unwrap_or_default();
    let blob_fee = get_base_fee_per_blob_gas(h.excess_blob_gas, &config)?;
    block
        .body
        .transactions
        .iter()
        .zip(senders)
        .map(|(tx, &origin)| {
            ensure!(!tx.is_privileged());
            Ok(Environment {
                config,
                origin,
                block_number: h.number,
                coinbase: h.coinbase,
                timestamp: h.timestamp,
                prev_randao: Some(h.prev_randao),
                difficulty: h.difficulty,
                block_gas_limit: h.gas_limit,
                chain_id: chain.chain_id.into(),
                base_fee_per_gas: base.into(),
                base_blob_fee_per_gas: blob_fee,
                block_excess_blob_gas: h.excess_blob_gas,
                block_blob_gas_used: h.blob_gas_used,
                tx_nonce: tx.nonce(),
                gas_limit: tx.gas_limit(),
                gas_price: calculate_gas_price_for_tx(tx, base, &VMType::L1)?,
                tx_max_priority_fee_per_gas: tx.max_priority_fee(),
                tx_max_fee_per_gas: tx.max_fee_per_gas(),
                tx_max_fee_per_blob_gas: tx.max_fee_per_blob_gas(),
                tx_blob_hashes: tx.blob_versioned_hashes(),
                ..Default::default()
            })
        })
        .collect()
}
