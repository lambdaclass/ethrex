//! Compare identical ordered candidate sets. Timing includes prefix preparation,
//! scoring and freezing the winner, but excludes the verification oracle.
use ethrex_builder::{
    Checkpoint, Error,
    workload::{Workload, beneficiary},
};
use ethrex_common::U256;
use std::{
    hint::black_box,
    time::{Duration, Instant},
};

struct Winner {
    index: usize,
    score: U256,
    state: Checkpoint,
}

fn search(w: &Workload, shared: bool) -> Result<Winner, Error> {
    let start = if shared {
        w.parent.fork().run(&w.prefix)?.freeze()?
    } else {
        w.parent.clone()
    };
    let mut best = None;
    for (index, tail) in w.alternatives.iter().enumerate() {
        let mut branch = if shared {
            start.fork().run(tail)?
        } else {
            start.fork().run(w.prefix.iter().chain(tail))?
        };
        let score = branch.beneficiary_balance()?;
        if best.as_ref().is_none_or(|(_, value, _)| score > *value) {
            best = Some((index, score, branch));
        }
    }
    let (index, score, branch) = best.expect("benchmark requires at least one candidate");
    Ok(Winner {
        index,
        score,
        state: branch.freeze()?,
    })
}

fn timed(w: &Workload, shared: bool) -> Result<(Duration, Winner), Error> {
    let start = Instant::now();
    let best = black_box(search(w, shared)?);
    Ok((start.elapsed(), best))
}

fn compare(a: &Winner, b: &Winner) {
    assert_eq!((a.index, a.score), (b.index, b.score));
    assert_eq!(a.score, a.state.balance(beneficiary()));
    assert_eq!(b.score, b.state.balance(beneficiary()));
    assert_eq!(a.state.state_root(), b.state.state_root());
    assert_eq!(a.state.reports(), b.state.reports());
}

// Nearest-rank percentile.
fn percentile(samples: &mut [Duration], pct: usize) -> f64 {
    samples.sort_unstable();
    samples[(samples.len() * pct).div_ceil(100) - 1].as_secs_f64() * 1e6
}

fn benchmark(prefix: u64, count: u64, suffix: u64, rounds: usize) -> Result<(), Error> {
    let w = Workload::new(prefix, count, suffix);
    w.verify()?;
    let reference = search(&w, false)?;
    compare(&reference, &search(&w, true)?);
    let mut sequential = Vec::with_capacity(rounds);
    let mut shared = Vec::with_capacity(rounds);
    for round in 0..rounds {
        let (a, b) = if round % 2 == 0 {
            (timed(&w, false)?, timed(&w, true)?)
        } else {
            let b = timed(&w, true)?;
            (timed(&w, false)?, b)
        };
        compare(&reference, &a.1);
        compare(&reference, &b.1);
        sequential.push(a.0);
        shared.push(b.0);
    }
    let a = percentile(&mut sequential, 50);
    let b = percentile(&mut shared, 50);
    println!(
        "{prefix},{count},{suffix},{rounds},{},{},{a:.2},{b:.2},{:.2},{:.2},{:.2},{},{}",
        count * (prefix + suffix),
        prefix + count * suffix,
        percentile(&mut sequential, 95),
        percentile(&mut shared, 95),
        a / b,
        reference.index,
        reference.score
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cases = vec![
        (0, 16, 4, 40),
        (64, 1, 4, 40),
        (8, 16, 4, 40),
        (64, 16, 4, 40),
        (128, 32, 8, 40),
    ];
    if !args.is_empty() {
        let [p, n, s, r] = &args[..] else {
            return Err(
                "usage: ethrex-builder [prefix_len candidate_count suffix_len rounds]".into(),
            );
        };
        let (p, n, s, r) = (
            p.parse::<u64>()?,
            n.parse::<u64>()?,
            s.parse::<u64>()?,
            r.parse::<usize>()?,
        );
        if !(1..=256).contains(&n)
            || !(1..=1000).contains(&r)
            || s == 0
            || p.saturating_add(s) > 512
        {
            return Err("expected 1..256 candidates, 1..1000 rounds, nonempty suffix and at most 512 transactions per candidate".into());
        }
        cases = vec![(p, n, s, r)];
    }
    println!(
        "prefix,candidates,suffix,rounds,seq_txs,shared_txs,seq_p50_us,shared_p50_us,seq_p95_us,shared_p95_us,speedup,winner_index,gross_wei"
    );
    for (p, n, s, r) in cases {
        benchmark(p, n, s, r)?;
    }
    Ok(())
}
