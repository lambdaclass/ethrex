// Build as an additional binary in the pinned, otherwise unchanged Flashbots workspace.
// Only code-free 21,000-gas transfers from the trace exporter are admissible here.
use alloy_primitives::{Address, Bytes, U256};
use rbuilder::{
    backtest::{OrdersWithTimestamp, execute::backtest_prepare_orders_from_building_context},
    building::{
        NullPartialBlockExecutionTracer,
        builders::BacktestSimulateBlockInput,
        testing::test_chain_state::{BlockArgs, TestChainState},
    },
    live_builder::{cli::LiveBuilderConfig, config::Config},
    provider::state_provider_factory_from_provider_factory::StateProviderFactoryFromProviderFactory,
};
use rbuilder_primitives::serialize::{RawOrder, RawTx, TxEncoding};
use reth_db::{cursor::DbCursorRW, tables, transaction::DbTxMut};
use reth_primitives_traits::Account;
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc};

#[derive(Deserialize)]
struct Input {
    timestamp: u64,
    base_fee: u64,
    capacity: u64,
    accounts: Vec<(Address, u64, U256)>,
    orders: Vec<(u64, Bytes)>,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let input: Input = serde_json::from_reader(std::io::stdin())?;
    let mut args = std::env::args().skip(1);
    let config: Config = rbuilder_config::load_toml_config(PathBuf::from(args.next().unwrap()))?;
    let builder_name = args.next().unwrap();
    // TestChainState stores only block zero. A transfer cannot inspect NUMBER,
    // COINBASE or other context. Both sides charge the recorded base fee.
    let test = TestChainState::new(
        BlockArgs::default()
            .with_number(1)
            .with_timestamp(input.timestamp),
    )?;
    let db = test.provider_factory();
    let writer = db.provider_rw()?;
    for (address, nonce, balance) in input.accounts {
        writer
            .tx_ref()
            .cursor_write::<tables::PlainAccountState>()?
            .upsert(
                address,
                &Account {
                    nonce,
                    balance,
                    bytecode_hash: None,
                },
            )?;
    }
    writer.commit()?;
    let provider = StateProviderFactoryFromProviderFactory::new(db.clone(), None);
    let mut ctx = test.block_building_context().clone();
    ctx.attributes.payload_attributes.parent_beacon_block_root = Some(Default::default());
    ctx.excess_blob_gas = Some(0);
    ctx.evm_env.block_env.prevrandao = Some(Default::default());
    ctx.evm_env
        .block_env
        .set_blob_excess_gas_and_price(0, 5007716);
    ctx.evm_env.block_env.basefee = input.base_fee;
    ctx.evm_env.block_env.gas_limit = (input.capacity + 1) * 21000;
    let mut orders = vec![];
    for (timestamp_ms, tx) in input.orders {
        let order = RawOrder::Tx(RawTx { tx }).decode(TxEncoding::WithBlobData)?;
        orders.push(OrdersWithTimestamp {
            timestamp_ms,
            order: Arc::new(order),
        });
    }
    let prepared =
        backtest_prepare_orders_from_building_context(ctx.clone(), orders, provider.clone())?;
    let block = config.build_backtest_block(
        &builder_name,
        BacktestSimulateBlockInput {
            ctx,
            builder_name: builder_name.clone(),
            sim_orders: &prepared.sim_orders,
            provider,
        },
        NullPartialBlockExecutionTracer {},
    )?;
    let mut gross = U256::ZERO;
    let mut hashes = vec![];
    for result in &block.trace.included_orders {
        gross += result.coinbase_profit;
        for (tx, _) in result.order.list_txs() {
            hashes.push(tx.hash());
        }
    }
    println!(
        "{}",
        serde_json::json!({"builder":builder_name,"gross":gross.to_string(),"bid":block.trace.bid_value.to_string(),"hashes":hashes,"simulation_errors":prepared.sim_errors.len()})
    );
    Ok(())
}
