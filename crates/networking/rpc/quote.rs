//! `quote_*`: swap quotes from the node's own pool engine (`--quote.pairs`).

use crate::{RpcApiContext, RpcErr, RpcHandler};
use ethrex_common::{Address, U256};
use ethrex_quote_engine::{Exchange, Kind, Pool, Snapshot, State};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;

fn snapshot(context: &RpcApiContext) -> Result<Arc<Snapshot>, RpcErr> {
    let engine = context.quotes.as_ref().ok_or_else(|| {
        RpcErr::ServerError("quotes are off; start the node with --quote.pairs".to_string())
    })?;
    engine.snapshot().ok_or_else(|| {
        RpcErr::ServerError("no quotes yet; the node has no state for its head".to_string())
    })
}

fn parse_one<T: DeserializeOwned>(params: &Option<Vec<Box<RawValue>>>) -> Result<T, RpcErr> {
    let [request] = params.as_deref().unwrap_or_default() else {
        return Err(RpcErr::BadParams("expected 1 param".to_owned()));
    };
    serde_json::from_str(request.get()).map_err(|e| RpcErr::BadParams(e.to_string()))
}

fn in_128_bits(amount: U256, name: &str) -> Result<u128, RpcErr> {
    u128::try_from(amount)
        .map_err(|_| RpcErr::BadParams(format!("{name} does not fit in 128 bits")))
}

fn describe(pool: &Pool) -> Value {
    let (protocol, fee) = match pool.kind {
        Kind::V2 { exchange } => match exchange {
            Exchange::Sushi => ("sushiswap_v2", 3_000),
            _ => ("uniswap_v2", 3_000),
        },
        Kind::V3 { exchange, fee, .. } => match exchange {
            Exchange::Uniswap => ("uniswap_v3", fee),
            Exchange::Sushi => ("sushiswap_v3", fee),
            Exchange::Pancake => ("pancakeswap_v3", fee),
            Exchange::Slipstream => ("slipstream", fee),
        },
        Kind::V4 { fee, .. } => ("uniswap_v4", fee),
        Kind::Curve { .. } => ("curve_stableswap", 0),
        Kind::Fluid { fee } => ("fluid_dex", fee),
    };
    let mut described = json!({
        "address": pool.address,
        "protocol": protocol,
        "feePpm": fee,
        "token0": pool.token0,
        "token1": pool.token1,
    });
    if let Kind::V4 {
        id, spacing, hooks, ..
    } = pool.kind
    {
        // What it takes to call the pool, which is not a contract of its own.
        described["id"] = json!(id);
        described["tickSpacing"] = json!(spacing);
        described["hooks"] = json!(hooks);
    }
    if let (Kind::Curve { tokens }, State::Stable(stable)) = (pool.kind, &pool.state) {
        let state = stable.state();
        // In units of 1e-10. Some pools charge more as they leave balance, up to this many times.
        described["feePpm"] = json!(state.fee as f64 / 1e4);
        if state.offpeg > 0 {
            described["maxFeeMultiplier"] = json!(state.offpeg as f64 / 1e10);
        }
        // What `exchange` takes for token0 and token1.
        described["tokenIndexes"] = json!(tokens);
    }
    described
}

/// `quote_exactInput`: the pool giving the most for an exact input, as of the block in the
/// answer.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExactInputRequest {
    token_in: Address,
    token_out: Address,
    amount_in: U256,
}

impl RpcHandler for ExactInputRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        parse_one(params)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let amount = in_128_bits(self.amount_in, "amountIn")?;
        let snapshot = snapshot(&context)?;
        let (pool, out) = snapshot
            .best(self.token_in, self.token_out, amount)
            .ok_or_else(|| RpcErr::ServerError("no pool can fill this swap".to_string()))?;
        Ok(json!({
            "blockNumber": format!("{:#x}", snapshot.number),
            "blockHash": snapshot.hash,
            "amountOut": format!("{out:#x}"),
            "pool": describe(pool),
        }))
    }
}

/// `quote_route`: the best way to spend an exact input over all the pools, split between them
/// and through other tokens where that pays. Legs come in an order that can be executed. A
/// `borrowed` leg spends a token before it is in hand, so it takes a flash loan or flash swap.
/// ETH (address zero, in V4 and Fluid pools) and WETH count as one token, so a leg may need wrapping first.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteRequest {
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    /// What one swap costs in `tokenOut`, so pools that do not earn their gas are left out.
    /// `amountOut` is before this cost.
    #[serde(default)]
    leg_cost: U256,
}

impl RpcHandler for RouteRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        parse_one(params)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let amount = in_128_bits(self.amount_in, "amountIn")?;
        let leg_cost = in_128_bits(self.leg_cost, "legCost")?;
        if amount == 0 {
            return Err(RpcErr::BadParams("amountIn is zero".to_owned()));
        }
        let snapshot = snapshot(&context)?;
        let route = snapshot
            .route(self.token_in, self.token_out, amount, leg_cost)
            .ok_or_else(|| RpcErr::ServerError("no route can fill this swap".to_string()))?;
        let legs = route.legs.iter().filter_map(|leg| {
            let pool = snapshot.pools.get(leg.pool)?;
            let (token_in, token_out) = if leg.zero_for_one {
                (pool.token0, pool.token1)
            } else {
                (pool.token1, pool.token0)
            };
            Some(json!({
                "pool": describe(pool),
                "tokenIn": token_in,
                "tokenOut": token_out,
                "amountIn": format!("{:#x}", leg.amount_in),
                "amountOut": format!("{:#x}", leg.amount_out),
                "borrowed": leg.borrowed,
            }))
        });
        Ok(json!({
            "blockNumber": format!("{:#x}", snapshot.number),
            "blockHash": snapshot.hash,
            "amountOut": format!("{:#x}", route.amount_out),
            "legs": legs.collect::<Vec<_>>(),
        }))
    }
}

/// `quote_pools`: the pools quoted, and the block they are at.
#[derive(Debug)]
pub struct PoolsRequest;

impl RpcHandler for PoolsRequest {
    fn parse(_: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(Self)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let snapshot = snapshot(&context)?;
        Ok(json!({
            "blockNumber": format!("{:#x}", snapshot.number),
            "blockHash": snapshot.hash,
            "pools": snapshot.pools.iter().map(describe).collect::<Vec<_>>(),
        }))
    }
}
