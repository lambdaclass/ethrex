//! Pools known only by samples: what they gave for a few inputs.
//!
//! This serves pools whose rules are not written down here. Between two samples the output is
//! taken from the line that joins them, which for any pool that gives less and less is a little
//! under what it really gives. The search needs a marginal rate that falls smoothly, so there
//! each stretch bends slightly.

use crate::{math::float_below, route::Trade, wire};
use ruint::aliases::U256;
use serde::{Deserialize, Serialize};

/// How much the rate falls over a stretch at least, so that a constant price has a direction.
const BEND: f64 = 1e-7;

#[derive(Clone, Debug, Default)]
struct Curve {
    /// Inputs in rising order, and the output of each.
    points: Box<[(u128, u128)]>,
    /// Marginal rate at the start, and at each point.
    rates: Box<[f64]>,
    /// Inputs in rising order, and the gas each took. May be empty.
    gas: Box<[(u128, u32)]>,
}

/// What a pool gave when it was tried, selling token0 and then token1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Samples {
    /// Inputs in rising order, and the output of each.
    #[serde(with = "wire")]
    pub points: [Vec<(u128, u128)>; 2],
    /// Inputs in rising order, and the gas each took. May be empty.
    #[serde(with = "wire")]
    pub gas: [Vec<(u128, u32)>; 2],
    /// The contract, if others that trade in it under other tokens are the same pool: a route
    /// can swap in only one of them.
    #[serde(default, with = "wire", skip_serializing_if = "Option::is_none")]
    pub owner: Option<[u8; 20]>,
}

#[derive(Clone, Debug)]
pub struct SampledPool {
    /// Selling token0, then token1.
    curves: [Curve; 2],
    /// The contract, if others that trade in it under other tokens are the same pool.
    owner: Option<[u8; 20]>,
}

impl SampledPool {
    /// From inputs and outputs selling token0, and then token1. Points that give nothing more
    /// than a smaller one are dropped. `None` if there is nothing left either way.
    pub fn new(samples: [Vec<(u128, u128)>; 2]) -> Option<Self> {
        let curves = samples.map(Curve::new);
        let some = curves.iter().any(|curve| !curve.points.is_empty());
        some.then_some(Self {
            curves,
            owner: None,
        })
    }

    /// The samples it is made of, to make it again with [`Self::from_samples`].
    pub fn samples(&self) -> Samples {
        let each = [&self.curves[0], &self.curves[1]];
        Samples {
            points: each.map(|curve| curve.points.to_vec()),
            gas: each.map(|curve| curve.gas.to_vec()),
            owner: self.owner,
        }
    }

    pub fn from_samples(samples: Samples) -> Option<Self> {
        let pool = Self::new(samples.points)?.with_gas(samples.gas);
        Some(Self {
            owner: samples.owner,
            ..pool
        })
    }

    /// Whether it has the same samples as another.
    pub fn same(&self, other: &Self) -> bool {
        let curves = self.curves.iter().zip(&other.curves);
        self.owner == other.owner
            && curves
                .into_iter()
                .all(|(a, b)| a.points == b.points && a.gas == b.gas)
    }

    /// Names the contract behind the curve. A swap in one of its curves moves the others.
    pub fn owned_by(mut self, owner: [u8; 20]) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Whether this is the same pool, seen through other tokens.
    pub(crate) fn shares(&self, other: &Self) -> bool {
        self.owner.is_some() && self.owner == other.owner
    }

    /// Adds the gas that some inputs took, selling token0 and then token1.
    pub fn with_gas(mut self, gas: [Vec<(u128, u32)>; 2]) -> Self {
        for (curve, mut gas) in self.curves.iter_mut().zip(gas) {
            gas.sort_unstable();
            // Where the next one took the same, it says all: see [`Self::gas`].
            let mut kept: Vec<(u128, u32)> = Vec::new();
            for sample in gas {
                if kept.last().is_some_and(|last| last.1 == sample.1) {
                    kept.pop();
                }
                kept.push(sample);
            }
            curve.gas = kept.into();
        }
        self
    }

    /// The gas of the next larger input tried, or of the largest.
    pub fn gas(&self, amount_in: u128, zero_for_one: bool) -> u32 {
        let gas = &self.curve(zero_for_one).gas;
        let i = gas.partition_point(|g| g.0 < amount_in);
        gas.get(i).or(gas.last()).map_or(0, |g| g.1)
    }

    fn curve(&self, zero_for_one: bool) -> &Curve {
        &self.curves[usize::from(!zero_for_one)]
    }

    /// The largest input sampled. Zero if the pool cannot swap this way.
    pub fn max_in(&self, zero_for_one: bool) -> u128 {
        self.curve(zero_for_one).points.last().map_or(0, |p| p.0)
    }

    /// About what an input gives, exact at the samples. `None` past the last of them.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        let points = &self.curve(zero_for_one).points;
        let i = points.partition_point(|p| p.0 < amount_in);
        let (to, high) = *points.get(i)?;
        let (from, low) = i.checked_sub(1).map_or((0, 0), |i| points[i]);
        let part = U256::from(amount_in - from) * U256::from(high - low) / U256::from(to - from);
        let out = low + u128::try_from(part).ok()?;
        (out > 0).then_some(out)
    }

    pub(crate) fn rate(&self, zero_for_one: bool) -> f64 {
        self.curve(zero_for_one)
            .rates
            .first()
            .copied()
            .unwrap_or(0.0)
    }

    pub(crate) fn trade_to(&self, rate: f64, zero_for_one: bool) -> Trade {
        let Curve { points, rates, .. } = self.curve(zero_for_one);
        // The stretch where the marginal rate passes `rate`.
        let i = rates.partition_point(|r| *r > rate).max(1);
        let point = |i: usize| i.checked_sub(1).map_or((0, 0), |i| points[i]);
        let Some(end) = rates.get(i) else {
            let last = point(points.len());
            return Trade {
                input: float_below(last.0),
                output: last.1 as f64,
                slope: 0.0,
                gas: self.gas(last.0, zero_for_one),
            };
        };
        let ((x0, y0), (x1, y1)) = (point(i - 1), point(i));
        let slope = (x1 - x0) as f64 / (rates[i - 1] / end).ln();
        let input = (slope * (rates[i - 1] / rate).ln()).clamp(0.0, (x1 - x0) as f64);
        Trade {
            gas: self.gas(x1, zero_for_one),
            input: x0 as f64 + input,
            output: y0 as f64 + input * (y1 - y0) as f64 / (x1 - x0) as f64,
            slope,
        }
    }
}

impl Curve {
    fn new(mut points: Vec<(u128, u128)>) -> Self {
        points.sort_unstable();
        let mut last = (0, 0);
        points.retain(|p| {
            let more = p.0 > last.0 && p.1 > last.1;
            if more {
                last = *p;
            }
            more
        });
        // The average rate over each stretch, never rising.
        let mut falls = Vec::with_capacity(points.len());
        let mut from = (0, 0);
        let mut least = f64::INFINITY;
        for p in &points {
            least = least.min((p.1 - from.1) as f64 / (p.0 - from.0) as f64);
            falls.push(least);
            from = *p;
        }
        // At a point, the rate lies between those of the stretches around it.
        let mut rates = Vec::with_capacity(points.len() + 1);
        for (i, fall) in falls.iter().enumerate() {
            let before = i.checked_sub(1).map_or(*fall, |i| falls[i]);
            rates.push((before * fall).sqrt());
        }
        if let [.., last] = falls[..] {
            rates.push(last);
        }
        for i in 1..rates.len() {
            rates[i] = rates[i].min(rates[i - 1] * (1.0 - BEND));
        }
        Self {
            points: points.into(),
            rates: rates.into(),
            gas: Box::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnyPool, Edge, V2Pool, route};

    fn sampled(pool: &V2Pool) -> SampledPool {
        let samples = |zero_for_one| {
            (0..31)
                .map(|i| 1_000_000 << i)
                .map(|x| (x, pool.quote(x, zero_for_one).unwrap()))
                .collect()
        };
        SampledPool::new([samples(true), samples(false)]).unwrap()
    }

    #[test]
    fn gas_is_that_of_the_next_larger_input_tried() {
        let points = || vec![(100, 100)];
        let gas = vec![(1, 5), (2, 5), (4, 5), (8, 7), (16, 5), (32, 5)];
        let pool = SampledPool::new([points(), points()]).unwrap();
        let pool = pool.with_gas([gas.clone(), vec![]]);
        for amount in 0..40 {
            let next = gas.iter().find(|g| g.0 >= amount).or(gas.last());
            assert_eq!(pool.gas(amount, true), next.unwrap().1, "{amount}");
        }
        assert_eq!(pool.samples().gas[0].len(), 3);
        assert_eq!(pool.gas(9, false), 0);
    }

    #[test]
    fn quotes_a_little_under_the_pool() {
        let pool = V2Pool::new(10u128.pow(14), 3 * 10u128.pow(14));
        let guess = sampled(&pool);
        assert_eq!(guess.quote(64_000_000, true), pool.quote(64_000_000, true));
        for zero_for_one in [true, false] {
            for amount in [1_000, 5_000_000, 10u128.pow(11), 10u128.pow(14)] {
                let real = pool.quote(amount, zero_for_one).unwrap();
                let out = guess.quote(amount, zero_for_one).unwrap();
                assert!(
                    out <= real && out as f64 > real as f64 * 0.8,
                    "{out} {real}"
                );
            }
        }
        assert_eq!(guess.quote(u128::MAX, true), None);
    }

    #[test]
    fn shares_a_trade_with_exact_pools() {
        let pool = |reserve0: u128, reserve1: u128| V2Pool::new(reserve0, reserve1);
        let (a, b) = (
            pool(10u128.pow(14), 2 * 10u128.pow(14)),
            pool(3 * 10u128.pow(14), 6 * 10u128.pow(14)),
        );
        let guess = sampled(&a);
        let edge = |pool| Edge {
            pool,
            gas: 0,
            token0: 0,
            token1: 1,
        };
        let amount = 4 * 10u128.pow(12);
        let best = route(
            &[edge(AnyPool::V2(&a)), edge(AnyPool::V2(&b))],
            0,
            1,
            amount,
            0.0,
            &[],
        )
        .unwrap();
        let ours = [edge(AnyPool::Sampled(&guess)), edge(AnyPool::V2(&b))];
        let ours = route(&ours, 0, 1, amount, 0.0, &[]).unwrap();
        let real: u128 = ours
            .legs
            .iter()
            .map(|leg| [&a, &b][leg.pool].quote(leg.amount_in, true).unwrap())
            .sum();
        assert_eq!(ours.legs.len(), 2);
        assert!(
            real as f64 > best.amount_out as f64 * 0.9999,
            "{real} {best:?}"
        );
    }

    #[test]
    fn handles_a_constant_price() {
        let line = |up: u128, down: u128| {
            (0..10)
                .map(|i| 1_000 << (4 * i))
                .map(|x| (x, x * up / down))
                .collect()
        };
        let pool = SampledPool::new([line(11, 10), line(10, 11)]).unwrap();
        let max = pool.max_in(true);
        let edges = [Edge {
            pool: AnyPool::Sampled(&pool),
            gas: 0,
            token0: 0,
            token1: 1,
        }];
        let found = route(&edges, 0, 1, max / 3, 0.0, &[]).unwrap();
        assert!(found.amount_out.abs_diff(max / 3 * 11 / 10) < 10);
        assert!(route(&edges, 0, 1, max * 2, 0.0, &[]).is_none());
        assert!(SampledPool::new([vec![], vec![(5, 0)]]).is_none());
    }
}
