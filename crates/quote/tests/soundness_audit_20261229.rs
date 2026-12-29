//! Independent soundness audit (2026-12-29) failing reproduction tests for `ethrex-quote`.
//!
//! Each test asserts the required sound invariant and FAILS against `1d9fd957c` to prove
//! the corresponding High finding without modifying any product code.

use std::sync::Arc;

use ethrex_quote::{
    AnyPool, EkuboPool, V2Pool,
    ekubo::{EkuboState, MAX_TICK as EKUBO_MAX_TICK, sqrt_price_at_tick as ekubo_sqrt_price},
    v3::Ticks,
};

/// HIGH-5 (`crates/quote/src/limit.rs:122-134, 203`):
/// In `AnyPool::trade_at_price`, when `!good(guess)` and the exponential probe `below` walks
/// past `guess / 2`, `.chain([guess / 2, 0])` breaks monotonicity: `high` is already `< guess / 2`,
/// then `amount = guess / 2` succeeds `good(amount)` and breaks with `low > high`.
/// Calling `last(low, high, good)` evaluates `bad - good`, panicking on subtraction underflow
/// in debug builds and wrapping to ~u128::MAX (corrupting the binary search) in release builds.
#[test]
fn high_limit_trade_at_price_must_not_underflow() {
    // Deterministic small V2 pool reproduction extracted from `limit.rs` search space:
    // sweep a tiny deterministic range so the exact non-power-of-two `guess` case triggers.
    let mut seed = 3u64;
    let mut random = move |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for _ in 0..3_000 {
        let reserves = [0; 2].map(|_: u64| 1_000 + u128::from(random(3_000_000)));
        let pool = V2Pool::new(reserves[0], reserves[1]);
        let pool = AnyPool::V2(&pool);
        let limit = pool.price(true) * (1.0 - random(1_000) as f64 / 40_000.0);
        let price = ((limit * 1e9) as u128, 10u128.pow(9));
        // Must never panic on underflow in `last(low, high, good)`.
        let _ = pool.trade_at_price(price, true);
    }
}

/// HIGH-6 (`crates/quote/src/ekubo.rs:202`):
/// `Ekubo::absorbed` computes `(input * liquidity as f64 / Self::keep(fee) * 1.01) as u128 + 8`.
/// Near `-MAX_TICK` (`-88_722_835`), `input ≈ 4.0`; for untrusted on-chain single-sided
/// `liquidity >= 8.5e37`, the `f64 as u128` cast saturates to `u128::MAX` and `+ 8` panics
/// on arithmetic overflow (debug/overflow-checked) or wraps to `7` (release).
#[test]
fn high_ekubo_huge_liquidity_near_min_tick_must_not_panic() {
    let tick = -EKUBO_MAX_TICK;
    let sqrt_price = ekubo_sqrt_price(tick).expect("valid Ekubo -MAX_TICK");
    let liquidity: u128 = 100_000_000_000_000_000_000_000_000_000_000_000_000; // 1e38
    let state = EkuboState {
        sqrt_price,
        tick,
        liquidity,
        fees: [0; 2],
        ticks: Arc::new(Ticks {
            spacing: 1,
            lo: -EKUBO_MAX_TICK,
            hi: EKUBO_MAX_TICK,
            list: vec![],
        }),
    };
    // Constructing a pool from untrusted on-chain Ekubo state must never panic.
    let _ = EkuboPool::new(&state);
}
