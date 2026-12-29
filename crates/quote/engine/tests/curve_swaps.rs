//! Quotes against swaps the Curve contracts made on mainnet state, saved with what they paid.
//! Each sequence is a swap, another the same way, and one back, so the pool a quote leaves
//! behind is checked too. Some of the pools are so uneven that their contracts always revert.
//!
//! One pool version takes in tokens sent to it for free with its next swap. The saved swaps
//! leave out the one sequence that met such a gift.

use ethrex_quote::{StablePool, stable::StableState};
use serde_json::Value;

fn number<T: std::str::FromStr>(v: &Value) -> T {
    let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    text.parse().unwrap_or_else(|_| panic!("{v}"))
}

fn list<T: std::str::FromStr>(v: &Value) -> Vec<T> {
    v.as_array().unwrap().iter().map(number).collect()
}

#[test]
fn stable_quotes_equal_mainnet_swaps() {
    let data = include_str!("../../../../tooling/fork/testdata/curve-swaps.json");
    let data: Value = serde_json::from_str(data).unwrap();
    let (mut equal, mut refused, mut pools) = (0, 0, 0);
    for p in data["pools"].as_array().unwrap() {
        let pool = StablePool::new(StableState {
            balances: list(&p["balances"]),
            rates: list(&p["rates"]),
            amp: number(&p["amp"]),
            fee: number(&p["fee"]),
            offpeg: number(&p["offpeg"]),
            admin_fee: number(&p["admin_fee"]),
            legacy: p["legacy"] == true,
        });
        pools += usize::from(pool.is_some());
        for sequence in p["swaps"].as_array().unwrap() {
            let mut now = pool.clone();
            for swap in sequence.as_array().unwrap() {
                let (from, to, amount) = (number(&swap[0]), number(&swap[1]), number(&swap[2]));
                let paid: Option<u128> = swap[3].as_str().map(|out| out.parse().unwrap());
                let quote = now.as_ref().and_then(|p| p.quote(amount, from, to));
                assert_eq!(quote, paid, "{} {swap}", p["address"]);
                if quote.is_none() {
                    refused += 1;
                    continue;
                }
                equal += 1;
                // `None` from here on if the swap leaves the pool beyond use.
                now = now.and_then(|p| Some(p.swap(amount, from, to)?.1));
            }
        }
    }
    println!("{equal} swaps equal and {refused} refused by both, in {pools} usable pools");
    assert!(equal > 1_600 && pools > 20);
}
