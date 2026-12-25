use crate::route::Trade;
use ruint::aliases::U256;

/// Share of the input left after the fee.
const KEEP: f64 = 0.997;

/// Constant-product pool with the 0.3% Uniswap V2 fee.
#[derive(Clone, Copy, Debug)]
pub struct V2Pool {
    pub reserve0: u128,
    pub reserve1: u128,
}

impl V2Pool {
    /// Output for an exact input. `None` where the contract reverts, or on overflow.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        let (rin, rout) = if zero_for_one {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };
        if amount_in == 0 || rin == 0 || rout == 0 {
            return None;
        }
        // Common sizes fit in 128 bits, where division is several times cheaper.
        if let Some(with_fee) = amount_in.checked_mul(997)
            && let Some(num) = with_fee.checked_mul(rout)
            && let Some(den) = rin.checked_mul(1000).and_then(|r| r.checked_add(with_fee))
        {
            return Some(num / den);
        }
        let with_fee = U256::from(amount_in) * U256::from(997u32);
        let num = with_fee.checked_mul(U256::from(rout))?;
        let den = U256::from(rin) * U256::from(1000u32) + with_fee;
        u128::try_from(num / den).ok()
    }

    fn sides(&self, zero_for_one: bool) -> (f64, f64) {
        if zero_for_one {
            (self.reserve0 as f64, self.reserve1 as f64)
        } else {
            (self.reserve1 as f64, self.reserve0 as f64)
        }
    }

    /// Approximate output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, zero_for_one: bool) -> f64 {
        let (rin, rout) = self.sides(zero_for_one);
        if rin > 0.0 { KEEP * rout / rin } else { 0.0 }
    }

    /// Approximate trade that brings that rate down to `rate`, which must not be above it.
    pub(crate) fn trade_to(&self, rate: f64, zero_for_one: bool) -> Trade {
        let (rin, rout) = self.sides(zero_for_one);
        let after = (KEEP * rin * rout / rate).sqrt();
        let kept = (after - rin).max(0.0);
        Trade {
            input: kept / KEEP,
            output: kept * rout / after,
            slope: after / (2.0 * KEEP),
            gas: 0,
        }
    }

    /// Output for an exact input, and the pool after that swap.
    pub fn swap(&self, amount_in: u128, zero_for_one: bool) -> Option<(u128, Self)> {
        let out = self.quote(amount_in, zero_for_one)?;
        let (reserve0, reserve1) = if zero_for_one {
            (
                self.reserve0.checked_add(amount_in)?,
                self.reserve1.checked_sub(out)?,
            )
        } else {
            (
                self.reserve0.checked_sub(out)?,
                self.reserve1.checked_add(amount_in)?,
            )
        };
        Some((out, Self { reserve0, reserve1 }))
    }
}
