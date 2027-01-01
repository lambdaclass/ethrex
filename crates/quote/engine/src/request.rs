//! Market makers that give a price to those who ask, as a signed order.
//!
//! The order is for one trade, one trader and some seconds, and is filled at a contract of its own,
//! not through the router. So it stands for a whole swap: no route has it as a leg. The maker is
//! only asked once the price it shows would beat the best route, as asking tells it of the trade.

use crate::{
    QuoteEngine, SwapError,
    ask::{NextBlock, next_header},
    swap::{Bench, GAS, Order, PATIENCE, Swap},
};
use bytes::Bytes;
use ethrex_common::Address;
use ethrex_quote::Route;
use tracing::debug;

/// About what it takes to fill an order, beyond what a transaction takes anyway.
const FILL_GAS: u64 = 110_000;

/// What a maker is asked to sign for.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub sold: Address,
    pub bought: Address,
    pub amount: u128,
    /// Who will send the transaction: nobody else gets to fill the order.
    pub sender: Address,
    pub recipient: Address,
}

/// A signed order as a transaction, checked to be for the trade asked for.
#[derive(Clone, Debug)]
pub struct Signed {
    /// The contract to call, which takes the token sold.
    pub to: Address,
    pub data: Bytes,
    /// What it pays, no more and no less.
    pub amount_out: u128,
    /// Unix time after which it fails.
    pub until: u64,
}

/// The maker behind a swap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filled {
    pub maker: &'static str,
    pub until: u64,
}

/// A maker to ask. Both calls can wait for a network.
pub trait MakerByRequest: Send + Sync {
    fn name(&self) -> &'static str;
    /// Whether it trades the two tokens at all. Asked before anything is asked of the tokens, which
    /// can be contracts of anybody.
    fn trades(&self, request: &Request) -> bool;
    /// About what it gives, from prices that it shows everybody. `decimals` are those of the token
    /// sold and of the one bought.
    fn about(&self, request: &Request, decimals: [u32; 2]) -> Option<u128>;
    fn sign(&self, request: &Request) -> Option<Signed>;
}

impl QuoteEngine {
    /// Names the maker that [`Self::or_by_request`] asks. Only the first call counts.
    pub fn ask_maker(&self, maker: Box<dyn MakerByRequest>) {
        let _ = self.requested.set(maker);
    }

    /// The better one of a swap found and an order of the maker's, after gas. The order has been
    /// run on the head's state then, like any swap. What was found stays without a maker, without a
    /// sender to sign for, for ETH itself, and if anything goes wrong on the way.
    pub fn or_by_request(
        &self,
        order: &Order,
        found: Result<Swap, SwapError>,
    ) -> Result<Swap, SwapError> {
        match self.by_request(order, &found) {
            Ok(Some(swap)) => Ok(swap),
            Ok(None) => found,
            Err(error) => {
                debug!(%error, "No order by request");
                found
            }
        }
    }

    /// An order that beats what was found, if there is one.
    fn by_request(
        &self,
        order: &Order,
        found: &Result<Swap, SwapError>,
    ) -> Result<Option<Swap>, SwapError> {
        let (Some(maker), Some(sender)) = (self.requested.get(), order.sender) else {
            return Ok(None);
        };
        if order.token_in.is_zero() || order.token_out.is_zero() {
            return Ok(None);
        }
        let worth = |out: u128, gas: u64| out as f64 - gas as f64 * order.gas_price;
        let least = match found {
            Ok(swap) => worth(swap.amount_out, swap.gas),
            Err(SwapError::NoRoute | SwapError::Failed(_)) => 0.0,
            Err(_) => return Ok(None),
        };
        let request = Request {
            sold: order.token_in,
            bought: order.token_out,
            amount: order.amount_in,
            sender,
            recipient: order.recipient.unwrap_or(sender),
        };
        let snapshot = self.snapshot().ok_or(SwapError::NotReady)?;
        let header = self.header(&snapshot)?;
        // The order must not outlive the sender's patience, nor be too late for the next block.
        let latest = order.deadline.unwrap_or(header.timestamp + PATIENCE);
        if latest < next_header(&header).timestamp {
            return Ok(None);
        }
        if !maker.trades(&request) {
            return Ok(None);
        }
        let mut next = NextBlock::after(&self.store, &header)?;
        let decimals = [request.sold, request.bought].map(|token| next.decimals(token));
        let [Some(sold), Some(bought)] = decimals else {
            return Ok(None);
        };
        let gas = crate::SWAP_GAS + FILL_GAS;
        let promising = maker
            .about(&request, [sold, bought])
            .is_some_and(|out| worth(out, gas) > least);
        if !promising {
            return Ok(None);
        }
        let Some(signed) = maker.sign(&request).filter(|signed| signed.until <= latest) else {
            return Ok(None);
        };
        let bench = Bench::new(self, &header)?;
        let Ok((amount_out, gas)) = bench.fill(order, sender, &signed)? else {
            return Ok(None);
        };
        if amount_out < signed.amount_out || worth(amount_out, gas) <= least {
            return Ok(None);
        }
        let lacks = bench.lacks(order.token_in, order.amount_in, sender, signed.to)?;
        Ok(Some(Swap {
            route: Route::default(),
            to: signed.to,
            value: Default::default(),
            data: signed.data,
            min_out: signed.amount_out,
            amount_out,
            gas,
            gas_limit: (gas + gas / 2).min(GAS),
            fallback: None,
            filled: Some(Filled {
                maker: maker.name(),
                until: signed.until,
            }),
            undeployed: false,
            lacks: Some(lacks),
            snapshot,
        }))
    }
}
