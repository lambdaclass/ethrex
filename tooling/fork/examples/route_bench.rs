//! Routes trades over real mainnet pools of six tokens, compares them with simpler choices and
//! times them. With a path as argument, writes every leg there as JSON, to be checked against
//! the contracts.
//!
//! `cargo run --release -p ethrex-fork --example route_bench`

use ethrex_quote::{
    AnyPool, Edge, FluidPool, StablePool, V2Pool, V3Pool,
    fluid::{FluidState, Limits, Reserves},
    resting_prices, route,
    stable::StableState,
    v3::{Ticks, V3State, v4_fees},
};
use serde_json::{Value, json};
use std::{hint::black_box, sync::Arc, time::Instant};

const DATA: &str = include_str!("../testdata/market.json");

fn number<T: std::str::FromStr>(v: &Value) -> T {
    let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    text.parse().unwrap_or_else(|_| panic!("{v}"))
}

enum Pool {
    V2(V2Pool),
    V3(V3Pool),
    Stable(StablePool),
    Fluid(Box<FluidPool>),
}

/// `None` for a pool so uneven that its contract always reverts.
fn pool(p: &Value) -> Option<Pool> {
    if let Some(r) = p.get("reserves") {
        return Some(Pool::V2(V2Pool::new(number(&r[0]), number(&r[1]))));
    }
    if p["stable"] == true {
        let list = |name: &str| p[name].as_array().expect("list").clone();
        let state = StableState {
            balances: list("balances").iter().map(number).collect(),
            rates: list("rates").iter().map(number).collect(),
            amp: number(&p["amp"]),
            fee: number(&p["fee"]),
            offpeg: number(&p["offpeg"]),
            admin_fee: number(&p["admin_fee"]),
            legacy: p["legacy"] == true,
        };
        return StablePool::new(state).map(Pool::Stable);
    }
    if p["fluid"] == true {
        let pair = |v: &Value| [number(&v[0]), number(&v[1])];
        let reserves = |v: &Value| {
            v.is_array().then(|| Reserves {
                real: pair(v),
                imaginary: [number(&v[2]), number(&v[3])],
            })
        };
        let limits = |v: &Value| Limits {
            deposit: number(&v[0]),
            withdraw: number(&v[1]),
            borrow: number(&v[2]),
            pay_back: number(&v[3]),
            least: number(&v[4]),
        };
        let scale = |v: &Value| (number(&v[0]), number(&v[1]));
        let state = FluidState {
            deposits: reserves(&p["deposits"]),
            debts: reserves(&p["debts"]),
            center_price: number(&p["center"]),
            last_price: number(&p["last"]),
            fee: number(&p["fee"]),
            cut: number(&p["cut"]),
            scale: [scale(&p["scale"][0]), scale(&p["scale"][1])],
            limits: [limits(&p["limits"][0]), limits(&p["limits"][1])],
        };
        return FluidPool::new(state).map(|pool| Pool::Fluid(Box::new(pool)));
    }
    let ticks = p["ticks"].as_array().expect("ticks");
    let state = V3State {
        sqrt_price: number(&p["sqrt_price"]),
        tick: number(&p["tick"]),
        liquidity: number(&p["liquidity"]),
        fees: match p.get("protocol_fee") {
            Some(protocol) => v4_fees(number(&p["fee"]), number(protocol)),
            None => [number(&p["fee"]); 2],
        },
        ticks: Arc::new(Ticks {
            spacing: number(&p["spacing"]),
            lo: number(&p["tick_lo"]),
            hi: number(&p["tick_hi"]),
            list: ticks
                .iter()
                .map(|t| (number(&t[0]), number(&t[1])))
                .collect(),
        }),
    };
    Some(Pool::V3(V3Pool::new(&state).expect("pool")))
}

/// The pairs of tokens a pool trades.
fn edges_of<'a>(pool: &'a Pool, p: &Value) -> Vec<Edge<'a>> {
    // As the node counts them.
    let v4 = p.get("protocol_fee").is_some();
    let gas = match (pool, p.get("venue").and_then(Value::as_str)) {
        (Pool::V2(_), _) => 60_000,
        (Pool::V3(_), Some("slip")) => 220_000,
        (Pool::V3(_), _) => {
            if v4 {
                85_000
            } else {
                75_000
            }
        }
        (Pool::Stable(_), _) => 120_000,
        (Pool::Fluid(_), _) => 190_000,
    };
    let one = |any| {
        vec![Edge {
            gas,
            pool: any,
            token0: number(&p["token0"]),
            token1: number(&p["token1"]),
        }]
    };
    match pool {
        Pool::V2(p) => one(AnyPool::V2(p)),
        Pool::V3(p) => one(AnyPool::V3(p)),
        Pool::Fluid(p) => one(AnyPool::Fluid(p)),
        Pool::Stable(stable) => {
            let coins = p["coins"].as_array().expect("coins").iter().enumerate();
            let ours: Vec<(usize, usize)> = coins
                .filter_map(|(at, token)| Some((at, token.as_u64()? as usize)))
                .collect();
            let pairs = ours.iter().enumerate();
            pairs
                .flat_map(|(i, a)| ours[i + 1..].iter().map(move |b| (*a, *b)))
                .map(|(a, b)| Edge {
                    gas,
                    pool: AnyPool::Stable {
                        pool: stable,
                        token0: a.0,
                        token1: b.0,
                    },
                    token0: a.1,
                    token1: b.1,
                })
                .collect()
        }
    }
}

/// The most any single path of up to `hops` pools gives for the whole amount, after gas.
fn best_path(
    edges: &[Edge],
    from: usize,
    to: usize,
    amount: u128,
    hops: usize,
    gas_price: f64,
) -> u128 {
    if from == to {
        return amount;
    }
    if hops == 0 {
        return 0;
    }
    let next = |e: &Edge| {
        let (zero_for_one, next) = match from {
            t if t == e.token0 => (true, e.token1),
            t if t == e.token1 => (false, e.token0),
            _ => return None,
        };
        let out = e.pool.quote(amount, zero_for_one)?;
        let cost = gas_price * e.swap_gas(amount, zero_for_one) as f64;
        best_path(edges, next, to, out, hops - 1, gas_price).checked_sub(cost as u128)
    };
    edges.iter().filter_map(next).max().unwrap_or(0)
}

fn main() {
    let data: Value = serde_json::from_str(DATA).expect("json");
    let names: Vec<&str> = data["tokens"]
        .as_array()
        .expect("tokens")
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    let (pools, listed): (Vec<Pool>, Vec<&Value>) = data["pools"]
        .as_array()
        .expect("pools")
        .iter()
        .filter_map(|p| Some((pool(p)?, p)))
        // The node leaves nearly empty Curve pools out too.
        .filter(|(pool, _)| match pool {
            Pool::Stable(stable) => f64::from(stable.size()) > 1e4 * 1e18,
            _ => true,
        })
        .unzip();
    // Which pool each edge came from.
    let (from_pool, edges): (Vec<usize>, Vec<Edge>) = pools
        .iter()
        .zip(&listed)
        .enumerate()
        .flat_map(|(i, (pool, p))| edges_of(pool, p).into_iter().map(move |e| (i, e)))
        .unzip();
    // The same pools without some of the exchanges.
    let venue = |i: usize| match listed[i].get("venue") {
        Some(name) => name.as_str().expect("venue"),
        None if listed[i]["stable"] == true => "curve",
        None => "uni",
    };
    let without = |names: &[&str]| -> Vec<Edge> {
        let kept = from_pool.iter().zip(&edges);
        kept.filter(|(i, _)| !names.contains(&venue(**i)))
            .map(|(_, e)| *e)
            .collect()
    };
    const GROUPS: [&[&str]; 6] = [
        &["curve"],
        &["sushi"],
        &["cake"],
        &["slip"],
        &["fluid"],
        &["sushi", "cake", "slip", "fluid"],
    ];
    let others = GROUPS.map(without);
    let decimals = |t: usize| match names[t] {
        "USDC" | "USDT" => 6,
        "WBTC" => 8,
        _ => 18,
    };
    let start = resting_prices(&edges);
    let find = |name: &str| names.iter().position(|n| *n == name).expect("token");
    let eth_price = {
        let one = best_path(&edges, find("WETH"), find("USDC"), 10u128.pow(18), 1, 0.0);
        one as f64 / 1e6
    };
    println!(
        "{} pools of {} tokens at block {}, 1 WETH = {eth_price:.2} USDC",
        pools.len(),
        names.len(),
        data["block"]
    );
    println!("gain over the best single pool and the best single path of up to 3 pools, in bps");
    println!(
        "{:<18}{:>12} {:>10} {:>10} {:>5} {:>9}  after gas: {:>10} {:>5} {:>9}  added by Curve, Sushi, Pancake, Aerodrome, Fluid, last four",
        "trade", "amount", "vs pool", "vs path", "legs", "us", "vs path", "legs", "us"
    );
    let mut legs = Vec::new();
    let (mut logs, mut lost, mut count) = ([0.0; 2], 0.0, 0);
    for (from, to, dollars) in [
        ("WETH", "USDC", 3e3),
        ("WETH", "USDC", 3e5),
        ("WETH", "USDC", 3e6),
        ("WETH", "USDC", 3e7),
        ("USDC", "WETH", 3e5),
        ("WBTC", "USDC", 3e4),
        ("WBTC", "USDC", 3e6),
        ("DAI", "WBTC", 3e5),
        ("DAI", "WETH", 3e6),
        ("USDT", "DAI", 1e6),
        ("WBTC", "DAI", 1e6),
        ("USDC", "USDT", 1e4),
        ("USDC", "USDT", 1e7),
        ("USDT", "DAI", 1e7),
        ("DAI", "USDC", 1e6),
        ("WETH", "USDT", 3e6),
        ("WETH", "DAI", 3e6),
        ("USDC", "crvUSD", 1e6),
        ("WETH", "crvUSD", 1e6),
    ] {
        let (a, b) = (find(from), find(to));
        let dollars_of = |t: usize| match names[t] {
            "USDC" | "USDT" | "DAI" | "crvUSD" => 1.0,
            _ => {
                let one = best_path(&edges, t, find("USDC"), 10u128.pow(decimals(t)), 1, 0.0);
                one as f64 / 1e6
            }
        };
        let units = |t: usize, dollars: f64| {
            (dollars / dollars_of(t) * 10f64.powi(decimals(t) as i32)) as u128
        };
        let amount = units(a, dollars);
        // 1 gwei.
        let gas_price = 1e-9 * eth_price / dollars_of(b) * 10f64.powi(decimals(b) as i32);
        let timed = |gas_price: f64| {
            let r = route(&edges, a, b, amount, gas_price, &start).expect("route");
            let t = Instant::now();
            for _ in 0..300 {
                black_box(route(black_box(&edges), a, b, amount, gas_price, &start));
            }
            (r, t.elapsed().as_secs_f64() * 1e6 / 300.0)
        };
        let (free, time) = timed(0.0);
        let (paid, paid_time) = timed(gas_price);
        let single = best_path(&edges, a, b, amount, 1, 0.0);
        let path = best_path(&edges, a, b, amount, 3, 0.0);
        let paid_path = best_path(&edges, a, b, amount, 3, gas_price);
        assert!(free.amount_out >= path, "{from} {to} {dollars}");
        let bps = |ours: f64, other: u128| (ours / other as f64 - 1.0) * 1e4;
        let net = paid.net(gas_price);
        assert!(
            net >= paid_path as f64 * (1.0 - 1e-9),
            "{from} {to} {dollars} after gas"
        );
        // What an exchange adds, after gas.
        let adds = others.each_ref().map(|edges| {
            let less = route(edges, a, b, amount, gas_price, &[]);
            let less = less.map_or(0.0, |r| r.net(gas_price));
            format!("{:>9.2}", (net / less - 1.0) * 1e4)
        });
        println!(
            "{:<18}{:>12.4} {:>10.2} {:>10.2} {:>5} {:>9.1}             {:>10.2} {:>5} {:>9.1} {}",
            format!("{from}->{to}"),
            amount as f64 / 10f64.powi(decimals(a) as i32),
            bps(free.amount_out as f64, single),
            bps(free.amount_out as f64, path),
            free.legs.len(),
            time,
            bps(net, paid_path),
            paid.legs.len(),
            paid_time,
            adds.join(""),
        );
        logs[0] += time.ln();
        logs[1] += paid_time.ln();
        // Nothing can beat the free route without its gas for one leg.
        lost += (free.amount_out as f64 / net - 1.0) * 1e4;
        count += 1;
        for leg in free.legs.iter().chain(&paid.legs) {
            legs.push(json!({
                "pool": listed[from_pool[leg.pool]],
                "zero_for_one": leg.zero_for_one,
                "amount_in": leg.amount_in.to_string(),
                "amount_out": leg.amount_out.to_string(),
                "borrowed": leg.borrowed,
            }));
        }
    }
    let n = f64::from(count);
    println!(
        "typical time {:.1} us, after gas {:.1} us; {:.5} bps below the route without gas",
        (logs[0] / n).exp(),
        (logs[1] / n).exp(),
        lost / n
    );
    if let Some(path) = std::env::args().nth(1) {
        // And every pool on its own, both ways, from tiny to nearly all it can take.
        for (pool, p) in pools.iter().zip(&listed) {
            for zero_for_one in [true, false] {
                let (most, any) = match pool {
                    Pool::V2(v2) if zero_for_one => (v2.reserve0, AnyPool::V2(v2)),
                    Pool::V2(v2) => (v2.reserve1, AnyPool::V2(v2)),
                    Pool::V3(v3) => (v3.max_in(zero_for_one), AnyPool::V3(v3)),
                    // `stable_replay` and the engine's live tests cover these.
                    Pool::Stable(_) | Pool::Fluid(_) => continue,
                };
                for i in 4..=12 {
                    let amount = ((most as f64).powf(f64::from(i) / 12.0) as u128).min(most);
                    if let Some(out) = any.quote(amount, zero_for_one) {
                        legs.push(json!({
                            "pool": p,
                            "zero_for_one": zero_for_one,
                            "amount_in": amount.to_string(),
                            "amount_out": out.to_string(),
                        }));
                    }
                }
            }
        }
        for leg in &mut legs {
            leg["pool"].as_object_mut().expect("pool").remove("ticks");
        }
        std::fs::write(path, json!(legs).to_string()).expect("write");
    }
}
