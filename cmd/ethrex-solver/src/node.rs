//! Routes from a node, over JSON-RPC.

use crate::Options;
use ethereum_types::{Address, U256};
use ethrex_solver_core::{Quote, Quotes, Swap};
use reqwest::Client;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tracing::{debug, warn};

/// Longer than any answer should take.
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Node {
    client: Client,
    url: String,
    settlement: Address,
    slippage_bps: u32,
    without_router: bool,
    told: AtomicBool,
}

#[derive(Deserialize)]
struct Response<T> {
    result: Option<T>,
    error: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteAnswer {
    amount_out: U256,
    gas: U256,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwapAnswer {
    amount_out: U256,
    gas_used: U256,
    to: Address,
    data: String,
    router_deployed: bool,
}

impl Node {
    pub fn new(options: &Options) -> reqwest::Result<Self> {
        Ok(Self {
            client: Client::builder().timeout(TIMEOUT).build()?,
            url: options.node.clone(),
            settlement: options.settlement,
            slippage_bps: options.slippage_bps,
            without_router: options.without_router,
            told: AtomicBool::new(false),
        })
    }

    /// `None` when there is no route, and when the node does not answer, which is logged.
    async fn ask<T: DeserializeOwned>(&self, method: &str, request: Value) -> Option<T> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": [request]});
        let response = async {
            let response = self.client.post(&self.url).json(&body).send().await?;
            response.json::<Response<T>>().await
        };
        match response.await {
            Ok(Response { result, error }) => {
                if let Some(error) = error {
                    debug!(method, %error, "The node refused");
                }
                result
            }
            Err(error) => {
                warn!(method, %error, "The node did not answer");
                None
            }
        }
    }
}

impl Quotes for Node {
    async fn route(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
        gas_price: U256,
    ) -> Option<Quote> {
        let request = json!({"tokenIn": token_in, "tokenOut": token_out, "amountIn": amount,
            "gasPrice": gas_price});
        let route: RouteAnswer = self.ask("quote_route", request).await?;
        Some(Quote {
            amount_out: route.amount_out,
            gas: route.gas.try_into().ok()?,
        })
    }

    async fn swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
        gas_price: U256,
    ) -> Option<Swap> {
        let request = json!({"tokenIn": token_in, "tokenOut": token_out, "amountIn": amount,
            "gasPrice": gas_price, "sender": self.settlement,
            "slippageBps": self.slippage_bps});
        let swap: SwapAnswer = self.ask("quote_swap", request).await?;
        if !swap.router_deployed && !self.without_router {
            if !self.told.swap(true, Ordering::Relaxed) {
                warn!("The router is not deployed, so there is nothing to answer");
            }
            return None;
        }
        Some(Swap {
            quote: Quote {
                amount_out: swap.amount_out,
                gas: swap.gas_used.try_into().ok()?,
            },
            to: swap.to,
            data: swap.data,
        })
    }
}
