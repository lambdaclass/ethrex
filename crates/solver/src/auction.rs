//! The auction a solver gets and the answer it gives, as in CoW Protocol's solver interface.
//! Only the fields used here are read.

use ethereum_types::{Address, U256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Numbers are decimal text there, and hex with `ethereum_types`.
mod decimal {
    use ethereum_types::U256;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(number: &U256, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(number)
    }

    pub fn deserialize<'a, D: Deserializer<'a>>(from: D) -> Result<U256, D::Error> {
        let text = String::deserialize(from)?;
        U256::from_dec_str(&text).map_err(D::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct Decimal(#[serde(with = "decimal")] U256);

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Auction {
    pub id: Option<String>,
    pub tokens: BTreeMap<Address, Token>,
    pub orders: Vec<Order>,
    /// Wei for a unit of gas.
    #[serde(with = "decimal")]
    pub effective_gas_price: U256,
    /// ISO 8601.
    pub deadline: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    reference_price: Option<Decimal>,
}

impl Token {
    /// What 1e18 units are worth in wei.
    pub fn price(&self) -> Option<U256> {
        let price = self.reference_price?.0;
        (!price.is_zero()).then_some(price)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Sell,
    Buy,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub uid: String,
    pub sell_token: Address,
    pub buy_token: Address,
    /// What is left to sell, and the least to get for it. For a buy order, the most to sell
    /// and what is left to buy.
    #[serde(with = "decimal")]
    pub sell_amount: U256,
    #[serde(with = "decimal")]
    pub buy_amount: U256,
    pub kind: Side,
    #[serde(default)]
    pub partially_fillable: bool,
    #[serde(default)]
    sell_token_source: Place,
    #[serde(default)]
    buy_token_destination: Place,
    flashloan_hint: Option<serde::de::IgnoredAny>,
}

impl Order {
    /// Whether filling it takes no more than a swap.
    pub fn plain(&self) -> bool {
        self.sell_token_source == Place::Erc20
            && self.buy_token_destination == Place::Erc20
            && self.flashloan_hint.is_none()
            && self.sell_token != self.buy_token
            && !self.sell_amount.is_zero()
            && !self.buy_amount.is_zero()
    }
}

/// Where an order's tokens come from or go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Place {
    #[default]
    Erc20,
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Answer {
    pub solutions: Vec<Solution>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Solution {
    pub id: u64,
    pub prices: BTreeMap<Address, Amount>,
    pub trades: Vec<Trade>,
    pub interactions: Vec<Interaction>,
    pub gas: u64,
    /// What it should score, in wei. Not part of the interface.
    #[serde(skip)]
    pub score: U256,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Amount(#[serde(with = "decimal")] pub U256);

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Trade {
    Fulfillment {
        order: String,
        /// Of the token sold in a sell order, without the fee, and of the one bought in a buy
        /// order.
        executed_amount: Amount,
        /// For the gas, of the token sold.
        fee: Amount,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Interaction {
    Custom {
        internalize: bool,
        target: Address,
        value: Amount,
        call_data: String,
        allowances: Vec<Allowance>,
        inputs: Vec<Asset>,
        outputs: Vec<Asset>,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct Allowance {
    pub token: Address,
    pub spender: Address,
    pub amount: Amount,
}

#[derive(Clone, Debug, Serialize)]
pub struct Asset {
    pub token: Address,
    pub amount: Amount,
}
