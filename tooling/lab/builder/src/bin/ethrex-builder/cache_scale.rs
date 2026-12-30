//! Lookup-only controls with multiple cached lengths and equal payload types.
//! The query sequence consists of the transaction hashes of a verified block.
use crate::{
    Replay,
    flashbots::{
        OrderId,
        upstream::{CachedSimulationState, SharedSimulationCache},
    },
    index::Index,
    percentile,
};
use alloy_primitives::{B256, U256};
use anyhow::{Result, ensure};
use ethrex_crypto::NativeCrypto;
use revm::database::BundleState;
use std::{hint::black_box, sync::Arc, time::Instant};

pub fn run(r: &Replay, rounds: usize) -> Result<()> {
    let ids: Vec<_> = r
        .block
        .body
        .transactions
        .iter()
        .map(|t| OrderId::Tx(B256::from(t.hash(&NativeCrypto).0)))
        .collect();
    let n = ids.len();
    ensure!(n >= 512);
    println!("block,entries,query,matched,rounds,index_ns,rb_cache_ns");
    for count in [1, 8, 64, 256] {
        let mut index = Index::new();
        let cache = SharedSimulationCache::new();
        for i in 1..=count {
            let size = i * (n / 2) / count;
            let state = CachedSimulationState {
                bundle_state: BundleState::default(),
                total_profit: U256::from(size),
                per_order_profits: vec![],
            };
            cache.store_cached_state(&ids[..size], state.clone());
            index.insert(&ids[..size], Arc::new(state));
        }
        let mut miss = ids.clone();
        miss.swap(0, 1);
        for (label, q, expected) in [
            ("full", &ids[..n / 2], n / 2),
            ("near", &ids[..n / 2 + 4], n / 2),
            ("far", &ids[..], n / 2),
            ("miss", &miss[..], 0),
        ] {
            let mut times: [Vec<u128>; 2] = std::array::from_fn(|_| Vec::with_capacity(rounds));
            for j in 0..=rounds {
                for method in [j % 2, 1 - j % 2] {
                    let now = Instant::now();
                    let (entry, k) = if method == 0 {
                        index
                            .get(black_box(q))
                            .map(|(k, v)| (Some(v), k))
                            .unwrap_or((None, 0))
                    } else {
                        cache.get_cached_state(black_box(q))
                    };
                    let elapsed = now.elapsed().as_nanos();
                    ensure!(
                        k == expected
                            && entry.map(|s| s.total_profit) == (k > 0).then(|| U256::from(k))
                    );
                    if j > 0 {
                        times[method].push(elapsed);
                    }
                }
            }
            println!(
                "{},{count},{label},{expected},{rounds},{},{}",
                r.block.header.number,
                percentile(&mut times[0], 50),
                percentile(&mut times[1], 50)
            );
        }
    }
    Ok(())
}
