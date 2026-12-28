//! Slot-local public order replay. A revision identifies an individual event,
//! so a cancelled order cannot make an old candidate eligible again.
mod control;
mod packages;
#[cfg(unix)]
mod provider;
mod search;
mod shadow;
use super::{Replay, flashbots::Baseline, load, payload};
use anyhow::{Context, Result, ensure};
use ethrex_common::H256;
use ethrex_crypto::NativeCrypto;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trace {
    block: u64,
    parent: H256,
    start_ms: u64,
    events: Vec<Event>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    id: String,
    at_ms: u64,
    txs: Vec<H256>,
    #[serde(default)]
    allow_reverts: bool,
}
struct Order {
    time: u64,
    id: String,
    indices: Vec<usize>,
    allow_reverts: bool,
}
struct Tape {
    start: u64,
    orders: Vec<Order>,
}

impl Tape {
    fn parse(r: &Replay, t: Trace) -> Result<Self> {
        ensure!(
            t.block == r.block.header.number && t.parent == r.block.header.parent_hash,
            "stale trace"
        );
        ensure!(t.events.len() <= 100_000, "event limit");
        let index: HashMap<_, _> = r
            .block
            .body
            .transactions
            .iter()
            .enumerate()
            .map(|(i, tx)| (tx.hash(&NativeCrypto), i))
            .collect();
        let mut last = 0;
        let mut orders = vec![];
        for e in t.events {
            ensure!(
                !e.id.is_empty() && e.at_ms >= last,
                "invalid id or out-of-order timestamp"
            );
            last = e.at_ms;
            let mut unique = HashSet::new();
            let mut indices = vec![];
            for h in e.txs {
                ensure!(unique.insert(h), "duplicate tx in bundle");
                indices.push(
                    *index
                        .get(&h)
                        .with_context(|| format!("unknown signed transaction {h:?}"))?,
                );
            }
            orders.push(Order {
                time: e.at_ms,
                id: e.id,
                indices,
                allow_reverts: e.allow_reverts,
            });
        }
        Ok(Self {
            start: t.start_ms,
            orders,
        })
    }
    // Resolve only events visible at this cutoff. An empty revision cancels.
    fn active(&self, elapsed_us: u64) -> Vec<usize> {
        let now = self.start.saturating_add(elapsed_us / 1000);
        let end = self.orders.partition_point(|o| o.time <= now);
        let mut seen = HashSet::new();
        let mut active: Vec<_> = (0..end)
            .rev()
            .filter(|&i| {
                let o = &self.orders[i];
                seen.insert(&o.id) && !o.indices.is_empty()
            })
            .collect();
        active.reverse();
        active
    }
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mode = args.next().context(
        "orders search|parallel|early|longer|conflict|conflict-late|compare|control TRACE [OUTPUT.json|capacity]",
    )?;
    let t: Trace =
        serde_json::from_reader(std::fs::File::open(args.next().context("missing trace")?)?)?;
    let r = load(t.block, true)?;
    let tape = Tape::parse(&r, t)?;
    match mode.as_str() {
        #[cfg(unix)]
        "provide" => provider::serve(
            &r,
            &tape,
            args.next().context("missing local socket path")?,
            args.next().context("missing header directory")?,
        ),
        "score" => search::score(&r, &tape),
        "control" => control::run(
            &r,
            &tape,
            args.next().context("missing transfer capacity")?.parse()?,
        ),
        "compare" => search::compare(
            &r,
            &tape,
            args.next()
                .map(|s| s.parse())
                .transpose()?
                .unwrap_or(100_000),
        ),
        "search" | "parallel" | "early" | "longer" | "conflict" | "conflict-late" => {
            search::run(&r, &tape, args.next(), &mode)
        }
        _ => anyhow::bail!(
            "expected search, parallel, early, longer, conflict, conflict-late, compare or control"
        ),
    }
}
