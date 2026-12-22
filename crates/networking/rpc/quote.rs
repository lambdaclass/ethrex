//! `quote_*`: swap quotes from the node's own pool engine (`--quote.pairs`).

use crate::{RpcApiContext, RpcErr, RpcHandler};
use ethrex_common::{Address, U256};
use ethrex_quote_engine::{Kind, Pool, Snapshot};
use serde::Deserialize;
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

fn describe(pool: &Pool) -> Value {
    let (protocol, fee) = match pool.kind {
        Kind::V2 => ("uniswap_v2", 3_000),
        Kind::V3 { fee, .. } => ("uniswap_v3", fee),
    };
    json!({
        "address": pool.address,
        "protocol": protocol,
        "feePpm": fee,
        "token0": pool.token0,
        "token1": pool.token1,
    })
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
        let [request] = params.as_deref().unwrap_or_default() else {
            return Err(RpcErr::BadParams("expected 1 param".to_owned()));
        };
        serde_json::from_str(request.get()).map_err(|e| RpcErr::BadParams(e.to_string()))
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let amount = u128::try_from(self.amount_in)
            .map_err(|_| RpcErr::BadParams("amountIn does not fit in 128 bits".to_owned()))?;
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
