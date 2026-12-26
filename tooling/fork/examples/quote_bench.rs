//! In-process DEX quote latency on forked Mainnet state, with and without a pending swap.
//!
//! `cargo run --release -p ethrex-fork --example quote_bench -- <RPC_URL>`
//! State is fetched once over RPC and warmed; timed runs read only cached state.

use ethrex_common::{
    Address, U256,
    types::{GenericTransaction, TxKind},
};
use ethrex_fork::{ForkConfig, ForkEngine};
use std::{str::FromStr, time::Instant};

const WETH: &str = "c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const USDC: &str = "a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const V2_ROUTER: &str = "7a250d5630b4cf539739df2c5dacb4c659f2488d";
const V3_QUOTER: &str = "61ffe014ba17989e743c5f6cb21bf9697530b21e";
const CURVE_3POOL: &str = "bebc44782c7db0a1a60cb6fe97d0b483032ff1c7";

fn word(v: u128) -> String {
    format!("{v:064x}")
}
fn addr(a: &str) -> String {
    format!("{a:0>64}")
}
fn tx(from: Address, to: &str, data: &str, value: U256) -> GenericTransaction {
    GenericTransaction {
        from,
        to: TxKind::Call(Address::from_str(to).expect("address")),
        value,
        input: hex::decode(data).expect("calldata").into(),
        ..Default::default()
    }
}
fn report(name: &str, mut us: Vec<f64>) {
    us.sort_by(f64::total_cmp);
    println!(
        "{name:<34} p50 {:>8.1} us   p99 {:>8.1} us",
        us[us.len() / 2],
        us[us.len() * 99 / 100]
    );
}

fn main() {
    let url = std::env::args()
        .nth(1)
        .expect("usage: quote_bench <RPC_URL>");
    let engine = ForkEngine::new(ForkConfig {
        fork_url: Some(url),
        verify_rpc: false,
        cache_dir: None,
        silent: true,
        ..Default::default()
    })
    .expect("fork");
    println!("block {}", engine.block_number());
    let user = engine.dev_accounts[0].address;
    let eth = 10u128.pow(18);

    let v2 = format!(
        "d06ca61f{}{}{}{}{}",
        word(eth),
        word(64),
        word(2),
        addr(WETH),
        addr(USDC)
    );
    let v3 = |amount: u128| {
        format!(
            "c6a5026a{}{}{}{}{}",
            addr(WETH),
            addr(USDC),
            word(amount),
            word(500),
            word(0)
        )
    };
    let curve = format!("5e0d443f{}{}{}", word(0), word(1), word(1000 * eth));
    let cases = [
        ("Uniswap V2 getAmountsOut 1 ETH", V2_ROUTER, v2.clone()),
        ("Uniswap V3 QuoterV2 1 ETH", V3_QUOTER, v3(eth)),
        ("Uniswap V3 QuoterV2 100 ETH", V3_QUOTER, v3(100 * eth)),
        ("Curve 3pool get_dy", CURVE_3POOL, curve),
    ];

    // `quote_bench <RPC_URL> profile`: loop one warm V3 quote for a sampling profiler.
    if std::env::args().nth(2).as_deref() == Some("profile") {
        let empty = tx(
            user,
            "00000000000000000000000000000000000abcde",
            "",
            U256::zero(),
        );
        let call = tx(user, V3_QUOTER, &v3(eth), U256::zero());
        for (name, c) in [("empty call", &empty), ("Uniswap V3 QuoterV2 1 ETH", &call)] {
            engine.eth_call(c.clone(), None, None).expect(name);
            let times = (0..20_000)
                .map(|_| {
                    let c = c.clone();
                    let t = Instant::now();
                    std::hint::black_box(engine.eth_call(c, None, None).expect(name));
                    t.elapsed().as_secs_f64() * 1e6
                })
                .collect();
            report(name, times);
        }
        println!("PROFILE");
        let t = Instant::now();
        while t.elapsed().as_secs() < 8 {
            std::hint::black_box(engine.eth_call(call.clone(), None, None).expect("v3"));
        }
        return;
    }

    println!("\n-- quote on head state, 1 thread, 5000 runs");
    for (name, to, data) in &cases {
        let call = tx(user, to, data, U256::zero());
        // First call fetches missing state over RPC, one slot at a time.
        let t = Instant::now();
        engine.eth_call(call.clone(), None, None).expect(name);
        println!(
            "{name:<34} first call over RPC {:.1} s",
            t.elapsed().as_secs_f64()
        );
        for _ in 0..200 {
            engine.eth_call(call.clone(), None, None).expect(name);
        }
        let times = (0..5000)
            .map(|_| {
                let c = call.clone();
                let t = Instant::now();
                std::hint::black_box(engine.eth_call(c, None, None).expect(name));
                t.elapsed().as_secs_f64() * 1e6
            })
            .collect();
        report(name, times);
    }

    // swapExactETHForTokens(0, [WETH, USDC], user, max): 100 ETH through the V2 pair.
    let swap = tx(
        user,
        V2_ROUTER,
        &format!(
            "7ff36ab5{}{}{}{}{}{}{}",
            word(0),
            word(128),
            format!("{user:x}")
                .chars()
                .rev()
                .chain("0".repeat(24).chars())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>(),
            word(u64::MAX as u128),
            word(2),
            addr(WETH),
            addr(USDC)
        ),
        U256::from(100u64) * U256::exp10(18),
    );
    let quote = tx(user, V2_ROUTER, &v2, U256::zero());
    let run = |txs: Vec<GenericTransaction>| {
        let t = Instant::now();
        let r = engine
            .simulate_branches_parallel(vec![("b".into(), txs)], None)
            .expect("simulate");
        (t.elapsed().as_secs_f64() * 1e6, r)
    };
    for _ in 0..200 {
        run(vec![swap.clone(), quote.clone()]);
    }
    println!("\n-- pending 100 ETH swap on Uniswap V2, then quote, 2000 runs");
    let (_, before) = run(vec![quote.clone()]);
    let (_, after) = run(vec![swap.clone(), quote.clone()]);
    println!("quote alone:      {}", before[0].tx_results[0]);
    println!("pending swap:     {}", after[0].tx_results[0]);
    println!("quote after swap: {}", after[0].tx_results[1]);
    report(
        "swap",
        (0..2000).map(|_| run(vec![swap.clone()]).0).collect(),
    );
    report(
        "swap + quote",
        (0..2000)
            .map(|_| run(vec![swap.clone(), quote.clone()]).0)
            .collect(),
    );

    println!("\n-- parallel V3 1 ETH quotes");
    for threads in [1usize, 4, 8, 16] {
        let per = 5000;
        let t = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let call = tx(user, V3_QUOTER, &v3(eth), U256::zero());
                    for _ in 0..per {
                        std::hint::black_box(
                            engine.eth_call(call.clone(), None, None).expect("v3"),
                        );
                    }
                });
            }
        });
        println!(
            "{threads:>2} threads: {:>9.0} quotes/s",
            (threads * per) as f64 / t.elapsed().as_secs_f64()
        );
    }
}
