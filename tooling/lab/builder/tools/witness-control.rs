// Extra binary for the pinned Flashbots rbuilder checkout. State is provided
// over local IPC by the authenticated pre-system-call witness in Ethrex.
use alloy_primitives::{Address, Bytes, B256, U256};
use rbuilder::{
    backtest::{execute::backtest_prepare_orders_from_building_context, OrdersWithTimestamp},
    building::{
        builders::{mock_block_building_helper::MockRootHasher, BacktestSimulateBlockInput},
        testing::test_chain_state::{BlockArgs, TestChainState},
        NullPartialBlockExecutionTracer,
    },
    live_builder::{cli::LiveBuilderConfig, config::Config},
    provider::ipc_state_provider::IpcStateProviderFactory,
};
use rbuilder_primitives::serialize::{RawOrder, RawTx, TxEncoding};
use serde::Deserialize;
use std::{os::unix::net::UnixStream, path::PathBuf, sync::Arc, time::Duration};

#[derive(Deserialize)]
struct Input {
    number: u64,
    timestamp: u64,
    base_fee: u64,
    gas_limit: u64,
    parent: B256,
    beacon: B256,
    randao: B256,
    coinbase: Address,
    excess: u64,
    fraction: u64,
    orders: Vec<(u64, bool, Vec<Bytes>)>,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let mut args = std::env::args().skip(1);
    let config: Config = rbuilder_config::load_toml_config(PathBuf::from(args.next().unwrap()))?;
    let builder_name = args.next().unwrap();
    let socket = PathBuf::from(args.next().unwrap());
    let input: Input = serde_json::from_reader(std::io::stdin())?;
    let test = TestChainState::new(
        BlockArgs::default()
            .with_number(input.number)
            .with_timestamp(input.timestamp),
    )?;
    let mut ctx = test.block_building_context().clone();
    let attrs = &mut ctx.attributes;
    attrs.parent = input.parent;
    attrs.payload_attributes.parent_beacon_block_root = Some(input.beacon);
    attrs.payload_attributes.prev_randao = input.randao;
    ctx.excess_blob_gas = Some(input.excess);
    ctx.evm_env.block_env.beneficiary = input.coinbase;
    ctx.evm_env.block_env.prevrandao = Some(input.randao);
    ctx.evm_env
        .block_env
        .set_blob_excess_gas_and_price(input.excess, input.fraction);
    ctx.evm_env.block_env.basefee = input.base_fee;
    ctx.evm_env.block_env.gas_limit = input.gas_limit;
    ctx.root_hasher = Arc::new(MockRootHasher {});
    eyre::ensure!(ctx.block() == input.number && ctx.timestamp_u64() == input.timestamp);
    // The synthetic payout never enters the scored order list.
    let stream = UnixStream::connect(&socket)?;
    serde_json::to_writer(
        &stream,
        &[
            ctx.builder_signer.address,
            ctx.attributes.suggested_fee_recipient(),
        ],
    )?;
    drop(stream);
    let provider = IpcStateProviderFactory::new(&socket, Duration::from_secs(5));
    let mut orders = Vec::new();
    for (timestamp_ms, allow_reverts, txs) in input.orders {
        let order = if allow_reverts && txs.len() == 1 {
            RawOrder::Tx(RawTx { tx: txs[0].clone() })
        } else {
            eyre::ensure!(!allow_reverts);
            RawOrder::Bundle(serde_json::from_value(
                serde_json::json!({"blockNumber":format!("0x{:x}",input.number),"txs":txs}),
            )?)
        }
        .decode(TxEncoding::WithBlobData)?;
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
    let mut selected = vec![];
    for result in &block.trace.included_orders {
        gross += result.coinbase_profit;
        selected.push(
            result
                .order
                .list_txs()
                .iter()
                .map(|(tx, _)| tx.hash())
                .collect::<Vec<_>>(),
        );
    }
    println!(
        "{}",
        serde_json::json!({"builder":builder_name,"gross":gross.to_string(),"orders":selected,"simulation_errors":prepared.sim_errors.len()})
    );
    Ok(())
}
