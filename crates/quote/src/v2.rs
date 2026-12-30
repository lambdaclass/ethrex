use crate::route::Trade;
use ruint::aliases::U256;

/// What [`V2Pool::keep`] is a part of.
const WHOLE: u32 = 10_000;
/// A pair keeps its reserves in 112 bits, and reverts rather than hold more.
pub(crate) const MAX_RESERVE: u128 = (1 << 112) - 1;

/// Constant-product pool: Uniswap V2 and those like it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V2Pool {
    pub reserve0: u128,
    pub reserve1: u128,
    /// Share of the input left after the fee, in 1e-4.
    pub keep: u32,
    /// The most it can pay of each token, if that is less than its reserves.
    pub most: [u128; 2],
}

impl V2Pool {
    /// A pool with Uniswap's fee of 0.3%.
    pub fn new(reserve0: u128, reserve1: u128) -> Self {
        Self {
            reserve0,
            reserve1,
            keep: 9_970,
            most: [u128::MAX; 2],
        }
    }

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
        rin.checked_add(amount_in).filter(|r| *r <= MAX_RESERVE)?;
        let out = self.out(amount_in, rin, rout)?;
        // It also refuses to pay nothing.
        (out > 0 && out <= self.most[usize::from(zero_for_one)]).then_some(out)
    }

    fn out(&self, amount_in: u128, rin: u128, rout: u128) -> Option<u128> {
        // Common sizes fit in 128 bits, where division is several times cheaper.
        if let Some(with_fee) = amount_in.checked_mul(self.keep.into())
            && let Some(num) = with_fee.checked_mul(rout)
            && let Some(den) = rin
                .checked_mul(WHOLE.into())
                .and_then(|r| r.checked_add(with_fee))
        {
            return Some(num / den);
        }
        let with_fee = U256::from(amount_in) * U256::from(self.keep);
        let num = with_fee.checked_mul(U256::from(rout))?;
        let den = U256::from(rin) * U256::from(WHOLE) + with_fee;
        u128::try_from(num / den).ok()
    }

    fn sides(&self, zero_for_one: bool) -> (f64, f64) {
        if zero_for_one {
            (self.reserve0 as f64, self.reserve1 as f64)
        } else {
            (self.reserve1 as f64, self.reserve0 as f64)
        }
    }

    fn kept(&self) -> f64 {
        f64::from(self.keep) / f64::from(WHOLE)
    }

    /// Approximate output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, zero_for_one: bool) -> f64 {
        let (rin, rout) = self.sides(zero_for_one);
        if rin > 0.0 && self.most[usize::from(zero_for_one)] > 0 {
            self.kept() * rout / rin
        } else {
            0.0
        }
    }

    /// Approximate trade that brings that rate down to `rate`, which must not be above it.
    pub(crate) fn trade_to(&self, rate: f64, zero_for_one: bool) -> Trade {
        let (rin, rout) = self.sides(zero_for_one);
        let keep = self.kept();
        let after = (keep * rin * rout / rate).sqrt();
        let kept = (after - rin).max(0.0);
        let output = kept * rout / after;
        // A little under, so that rounding does not go past it.
        let most = self.most[usize::from(zero_for_one)] as f64 * (1.0 - 1e-9);
        if output > most {
            return Trade {
                input: rin * most / (rout - most) / keep,
                output: most,
                slope: 0.0,
                gas: 0,
            };
        }
        Trade {
            input: kept / keep,
            output,
            slope: after / (2.0 * keep),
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
        let mut most = self.most;
        let paid = &mut most[usize::from(zero_for_one)];
        if *paid != u128::MAX {
            *paid -= out;
        }
        Some((
            out,
            Self {
                reserve0,
                reserve1,
                most,
                ..*self
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnyPool, Edge, route};

    #[test]
    fn refuses_what_the_pair_refuses() {
        let full = V2Pool::new(MAX_RESERVE - 10, 1 << 100);
        assert!(full.quote(10, true).is_none());
        assert!(
            V2Pool::new(MAX_RESERVE - (1 << 20), 1 << 111)
                .quote(1 << 20, true)
                .is_some()
        );
        assert!(
            V2Pool::new(MAX_RESERVE - (1 << 20), 1 << 111)
                .quote((1 << 20) + 1, true)
                .is_none()
        );
        // One unit in is worth less than one out.
        assert!(V2Pool::new(1_000_000, 1_000).quote(1, true).is_none());
        assert_eq!(V2Pool::new(1_000, 1_000_000).quote(1, true), Some(996));
    }

    #[test]
    fn routes_keep_to_what_a_pool_can_pay() {
        const E18: u128 = 10u128.pow(18);
        let deep = V2Pool {
            most: [E18, 5 * E18],
            ..V2Pool::new(100_000 * E18, 100_000 * E18)
        };
        let shallow = V2Pool::new(300 * E18, 300 * E18);
        assert_eq!(deep.quote(6 * E18, true), None);
        let edges = [&deep, &shallow].map(|pool| Edge {
            pool: AnyPool::V2(pool),
            token0: 0,
            token1: 1,
            gas: 0,
        });
        for amount in [E18, 5 * E18, 6 * E18, 50 * E18] {
            let found = route(&edges, 0, 1, amount, 0.0, &[]).unwrap();
            let sold: u128 = found.legs.iter().map(|leg| leg.amount_in).sum();
            assert_eq!(sold, amount);
            let of = |pool| found.legs.iter().find(|leg| leg.pool == pool);
            assert!(of(0).is_some_and(|leg| leg.amount_out <= 5 * E18));
            if amount > 5 * E18 {
                // It gives all it can: nothing else is as cheap.
                assert!(of(0).unwrap().amount_out > 5 * E18 - E18 / 1_000);
                let rest = amount - of(0).unwrap().amount_in;
                assert_eq!(of(1).unwrap().amount_in, rest);
            }
        }
    }
}
