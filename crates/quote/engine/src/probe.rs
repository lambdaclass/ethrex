//! Pools whose rules are not written down here, followed by trying swaps in them.
//!
//! V4 pools with hooks that run around a swap are one sort, vaults (ERC-4626), which turn a
//! token into shares and back, another. A few swaps each way give a curve to search with. The
//! storage those swaps read is watched, and only when some of it changes are they run again.

use crate::{
    Kind, Pool, QuoteError, State,
    ask::NextBlock,
    asked::Pairs,
    convert, find,
    load::{View, read},
    swap::Bench,
};
use ethrex_common::{Address, H256, U256};
use ethrex_quote::SampledPool;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
use tracing::debug;

/// Selectors of `asset()` and `decimals()`.
const ASSET: [u8; 4] = [0x38, 0xd5, 0x2e, 0x0f];
const DECIMALS: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67];

/// Pools followed at most: each can take milliseconds.
const MAX_POOLS: usize = 128;
/// Pools sampled at once.
const THREADS: usize = 8;
/// The first sample is this part of a token, and the next ones each this many times the last.
const FIRST: u128 = 1_000;
const STEP: u128 = 4;
const MAX_STEPS: usize = 20;
/// Sampling ends once the rate has fallen this far.
const FAR: f64 = 0.5;
/// Samples are added until the line between two is this close to what lies between.
const FINE: f64 = 1e-5;
/// Or until there are this many each way.
const MAX_SAMPLES: usize = 160;
/// Blocks until a pool that refused every swap is tried again, if nothing changes before.
const REST: u64 = 300;

#[derive(Debug)]
struct Source {
    /// The pool, with its last curve if it has one.
    pool: Pool,
    works: bool,
    /// The storage the samples read, and what was there.
    watched: BTreeMap<(Address, H256), U256>,
    /// The outcome changes with time alone.
    restless: bool,
    sampled_at: Option<u64>,
    decimals: Option<[u32; 2]>,
}

#[derive(Debug, Default)]
pub(crate) struct Known {
    sources: Vec<Source>,
    /// How many to follow beyond [`MAX_POOLS`].
    pub extra: usize,
}

impl Known {
    /// Adds a pool to follow. It has no curve until [`Self::refresh`].
    pub fn add(&mut self, address: Address, [token0, token1]: [Address; 2], kind: Kind) {
        // One pool of many tokens counts once for each pair of them.
        let known = |s: &Source| {
            let pool = &s.pool;
            (pool.address, pool.kind, pool.token0, pool.token1) == (address, kind, token0, token1)
        };
        if self.sources.iter().any(known) {
            return;
        }
        if self.sources.len() >= MAX_POOLS + self.extra {
            debug!(pool = ?address, "No room for another pool that needs trying");
            return;
        }
        self.sources.push(Source {
            pool: Pool {
                address,
                token0,
                token1,
                kind,
                state: State::Unknown,
            },
            works: false,
            watched: BTreeMap::new(),
            restless: true,
            sampled_at: None,
            decimals: None,
        });
    }

    /// Whether one of the pools does.
    pub fn trades(&self, on: impl Fn(&Pool) -> bool) -> bool {
        self.sources.iter().any(|source| on(&source.pool))
    }

    /// Drops the pools that trade none of `pairs`.
    pub fn keep(&mut self, pairs: &Pairs) {
        self.sources
            .retain(|source| pairs.has(source.pool.token0, source.pool.token1));
    }

    /// Whether there is anything to refresh.
    pub fn waiting(&self) -> bool {
        !self.sources.is_empty()
    }

    /// Looks for vaults: a token of a pair that holds the other.
    pub fn find_vaults(&mut self, next: &mut NextBlock, pairs: &[(Address, Address)]) {
        for (a, b) in pairs {
            for (vault, asset) in [(*a, *b), (*b, *a)] {
                if next.word(vault, ASSET) == Some(U256::from_big_endian(asset.as_bytes())) {
                    self.add(vault, [asset, vault], Kind::Vault);
                }
            }
        }
    }

    /// Adds the contracts that turn one token of a pair into the other.
    pub fn find_converters(&mut self, pairs: &[(Address, Address)]) {
        for (a, b) in pairs {
            for (address, tokens, kind) in convert::between(*a, *b) {
                self.add(address, tokens, kind);
            }
        }
    }

    /// Adds the pools that registries on chain know for the pairs. `followed` tells the Curve
    /// pools that need no trying.
    pub fn find_pools(
        &mut self,
        next: &mut NextBlock,
        pairs: &[(Address, Address)],
        followed: impl Fn(Address) -> bool,
    ) {
        for pair in pairs {
            for (address, tokens, kind) in find::pools(next, *pair, &followed) {
                self.add(address, tokens, kind);
            }
        }
    }

    /// The pools whose curves still hold. Time alone moves some, unless this is the block they
    /// were sampled in.
    pub fn settled(&self, view: &View, same_block: bool) -> Result<Vec<Pool>, QuoteError> {
        let mut pools = Vec::new();
        for source in &self.sources {
            if source.works && (same_block || !source.restless) && source.unchanged(view)? {
                pools.push(source.pool.clone());
            }
        }
        Ok(pools)
    }

    /// Samples the other pools again, and gives those that work.
    pub fn refresh(
        &mut self,
        bench: &Bench,
        next: &mut NextBlock,
        view: &View,
        number: u64,
    ) -> Result<Vec<Pool>, QuoteError> {
        let mut stale = Vec::new();
        for source in &mut self.sources {
            let holds = match source.sampled_at {
                None => false,
                Some(_) if source.works => !source.restless,
                Some(at) => number.abs_diff(at) < REST,
            };
            if !holds || !source.unchanged(view)? {
                stale.push(source);
            }
        }
        for source in &mut stale {
            if source.decimals.is_none() {
                let tokens = [source.pool.token0, source.pool.token1];
                // ETH itself has no contract to ask, and 18 of them.
                source.decimals = Some(tokens.map(|token| next.decimals(token).unwrap_or(18)));
            }
        }
        let share = stale.len().div_ceil(THREADS).max(1);
        std::thread::scope(|scope| {
            let threads: Vec<_> = stale
                .chunks_mut(share)
                .map(|sources| {
                    scope.spawn(move || {
                        let mut sources = sources.iter_mut();
                        sources.try_for_each(|source| source.sample(bench, view))
                    })
                })
                .collect();
            for thread in threads {
                thread.join().map_err(|_| QuoteError::Panicked)??;
            }
            Ok::<_, QuoteError>(())
        })?;
        for source in &mut stale {
            source.sampled_at = Some(number);
        }
        let working = stale.iter().filter(|source| source.works);
        Ok(working.map(|source| source.pool.clone()).collect())
    }
}

impl Source {
    fn unchanged(&self, view: &View) -> Result<bool, QuoteError> {
        for ((address, slot), value) in &self.watched {
            if read(view, *address, *slot)? != *value {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn sample(&mut self, bench: &Bench, view: &View) -> Result<(), QuoteError> {
        let (state, samples, restless) = trace(bench, &self.pool, self.decimals.unwrap_or([18; 2]));
        // What the smallest and the largest swaps read. The rest read something in between.
        let mut reads = Vec::new();
        for (side, samples) in samples.iter().enumerate() {
            let ends = [samples.first(), samples.last()].into_iter().flatten();
            let ends: Vec<u128> = ends.map(|sample| sample.0).collect();
            let tried = if ends.is_empty() { vec![FIRST] } else { ends };
            for amount in tried {
                reads.extend(bench.reads(&self.pool, side == 0, amount));
            }
        }
        // The balances of the V4 manager and Balancer's vault change with every other pool. They
        // do not set prices.
        let tokens = [self.pool.token0, self.pool.token1];
        let aside = |address: &Address| {
            matches!(self.pool.kind, Kind::V4 { .. } | Kind::Balancer) && tokens.contains(address)
        };
        self.watched.clear();
        for (address, slot) in reads.into_iter().filter(|(address, _)| !aside(address)) {
            self.watched
                .insert((address, slot), read(view, address, slot)?);
        }
        self.restless = restless;
        self.works = matches!(state, State::Sampled(_));
        self.pool.state = state;
        Ok(())
    }
}

/// Inputs tried, and what came out.
type Samples = Vec<(u128, u128)>;

/// A pool's curve both ways, or `Unknown` if it refuses every swap. Also the samples behind it,
/// and whether time alone changes them.
pub(crate) fn trace(bench: &Bench, pool: &Pool, decimals: [u32; 2]) -> (State, [Samples; 2], bool) {
    let mut restless = false;
    let mut gas = [Vec::new(), Vec::new()];
    let samples = [true, false].map(|zero_for_one| {
        let side = usize::from(!zero_for_one);
        let Some(mut sampler) = bench.sampler(pool, zero_for_one) else {
            return Vec::new();
        };
        let samples = explore(|amount| sampler.give(amount), decimals[side]);
        gas[side] = std::mem::take(&mut sampler.gas);
        if let Some((amount, out)) = samples.get(samples.len() / 2) {
            restless |= sampler.give_later(*amount) != Some(*out);
        }
        samples
    });
    let traced = SampledPool::new(samples.clone()).map(|pool| pool.with_gas(gas));
    let state = traced.map_or(State::Unknown, |traced| {
        // V4 pools all live in the manager, but do not move each other.
        let traced = match pool.kind {
            Kind::V4 { .. } => traced,
            _ => traced.owned_by(pool.address.0),
        };
        State::Sampled(Arc::new(traced))
    });
    (state, samples, restless)
}

/// Finds inputs that tell a pool's curve, from a thousandth of a token up.
fn explore(mut give: impl FnMut(u128) -> Option<u128>, decimals: u32) -> Vec<(u128, u128)> {
    let mut give = |amount| Some((amount, give(amount)?));
    let first = (10u128.saturating_pow(decimals) / FIRST).max(1);
    let rate = |a: (u128, u128), b: (u128, u128)| {
        b.1.saturating_sub(a.1) as f64 / b.0.saturating_sub(a.0).max(1) as f64
    };
    let mut samples: Vec<(u128, u128)> = Vec::new();
    let mut amount = first;
    for _ in 0..MAX_STEPS {
        let sample = give(amount).filter(|sample| sample.1 > 0);
        match (sample, samples.last()) {
            (Some(sample), last) => {
                let start = samples.first().map_or(0.0, |first| rate((0, 0), *first));
                let now = rate(last.copied().unwrap_or_default(), sample);
                samples.push(sample);
                if now < start * FAR {
                    break;
                }
            }
            // Too small still.
            (None, None) => {}
            (None, Some((low, _))) => {
                // The largest that fits lies in between.
                let (mut low, mut high) = (*low, amount);
                for _ in 0..7 {
                    let middle = low + (high - low) / 2;
                    match give(middle) {
                        Some(sample) => {
                            samples.push(sample);
                            low = middle;
                        }
                        None => high = middle,
                    }
                }
                break;
            }
        }
        let Some(more) = amount.checked_mul(STEP) else {
            break;
        };
        amount = more;
    }
    // Halve each stretch, by ratio, until lines will do.
    let mut stretches: Vec<_> = samples.windows(2).map(|w| (w[0], w[1])).collect();
    // The widest first, in case the samples run out.
    stretches.reverse();
    let mut stretches = VecDeque::from(stretches);
    while samples.len() < MAX_SAMPLES
        && let Some((from, to)) = stretches.pop_front()
    {
        let middle = (from.0 as f64 * to.0 as f64).sqrt() as u128;
        if middle <= from.0 || middle >= to.0 {
            continue;
        }
        let Some(sample) = give(middle) else { continue };
        samples.push(sample);
        let line = from.1 as f64 + rate(from, to) * (middle - from.0) as f64;
        if (sample.1 as f64 - line).abs() > sample.1 as f64 * FINE {
            stretches.extend([(from, sample), (sample, to)]);
        }
    }
    samples.sort_unstable();
    samples
}

impl NextBlock {
    /// A contract's answer of one word.
    fn word(&mut self, to: Address, question: [u8; 4]) -> Option<U256> {
        let answer = self.call(to, question.to_vec())?.ok()?;
        (answer.len() == 32).then(|| U256::from_big_endian(&answer))
    }

    pub(crate) fn decimals(&mut self, token: Address) -> Option<u32> {
        let decimals = self.word(token, DECIMALS)?;
        u32::try_from(decimals).ok().filter(|n| *n <= 36)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explores_up_to_what_fits() {
        // A pool of a million tokens a side that takes at most 200,000.
        let e6 = 1_000_000u128;
        let give = |x: u128| {
            let all = e6 * e6;
            (x <= 200_000 * e6 && x > 5_000).then(|| all * x / (all + x))
        };
        let samples = explore(give, 6);
        assert!(samples.is_sorted());
        assert!(samples[0].0 < 20_000 && samples.last().unwrap().0 > 180_000 * e6);
        let pool = SampledPool::new([samples, vec![]]).unwrap();
        for amount in [e6, 300 * e6, 20_000 * e6, 150_000 * e6] {
            let real = give(amount).unwrap();
            let guess = pool.quote(amount, true).unwrap();
            assert!(
                guess <= real + 1 && guess as f64 > real as f64 * 0.999,
                "{guess} {real}"
            );
        }
        assert_eq!(explore(|_| None, 18), vec![]);
    }
}
