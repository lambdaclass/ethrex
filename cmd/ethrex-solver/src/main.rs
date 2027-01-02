//! A solver for CoW Protocol's auctions. It takes them over HTTP as their driver sends them,
//! asks an ethrex node with the `quote` feature for routes, and answers with solutions.

mod node;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use clap::Parser;
use ethereum_types::Address;
use ethrex_solver_core::{
    Limits,
    auction::{Answer, Auction},
    solve,
};
use node::Node;
use serde_json::Value;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::time::Instant;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// An auction is about 10 MB.
const LARGEST: usize = 64 << 20;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Options {
    /// Where to listen for auctions
    #[arg(long, default_value = "127.0.0.1:8090", env = "ETHREX_SOLVER_LISTEN")]
    listen: SocketAddr,
    /// HTTP endpoint of a node that runs with --quote.any
    #[arg(
        long,
        default_value = "http://127.0.0.1:8545",
        env = "ETHREX_SOLVER_NODE"
    )]
    node: String,
    /// The contract that settles, which holds the tokens during a swap
    #[arg(long, default_value = "0x9008d19f58aabd9ed0d60971565aa8510560ab41")]
    settlement: Address,
    /// How much less than quoted a swap may bring before it reverts, in 0.01%
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(..=10_000))]
    slippage_bps: u32,
    /// Orders of an auction to look for a route for
    #[arg(long, default_value_t = 100)]
    orders: usize,
    /// Orders to work on at the same time
    #[arg(long, default_value_t = 8)]
    at_once: usize,
    /// Time to leave before the deadline, in milliseconds
    #[arg(long, default_value_t = 500)]
    spare_ms: u64,
    /// How much of the gas the owner of an order pays, in percent. The solver pays the rest
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(..=100))]
    gas_share: u32,
    /// Answer though the router is not deployed. Such solutions cannot settle: for tests only
    #[arg(long)]
    without_router: bool,
}

struct Solver {
    node: Node,
    options: Options,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let options = Options::parse();
    let node = Node::new(&options)?;
    let listener = tokio::net::TcpListener::bind(options.listen).await?;
    info!(listen = %options.listen, node = options.node, "Waiting for auctions");
    if options.without_router {
        warn!("Solutions may use a router that is not deployed, and cannot settle then");
    }
    let app = Router::new()
        .route("/solve", post(answer))
        .route("/notify", post(notified))
        .route("/healthz", get(|| async {}))
        .layer(DefaultBodyLimit::max(LARGEST))
        .with_state(Arc::new(Solver { node, options }));
    Ok(axum::serve(listener, app).await?)
}

/// The time to work until a deadline. None if it is over or cannot be read.
fn time_left(deadline: &str, now: DateTime<Utc>, spare: Duration) -> Duration {
    DateTime::parse_from_rfc3339(deadline)
        .ok()
        .and_then(|end| (end.to_utc() - now).to_std().ok())
        .map_or(Duration::ZERO, |left| left.saturating_sub(spare))
}

async fn answer(State(solver): State<Arc<Solver>>, Json(auction): Json<Auction>) -> Json<Answer> {
    let start = Instant::now();
    let options = &solver.options;
    let spare = Duration::from_millis(options.spare_ms);
    let limits = Limits {
        orders: options.orders,
        at_once: options.at_once,
        time: time_left(&auction.deadline, Utc::now(), spare),
        gas_share: options.gas_share * 100,
    };
    let solutions = solve(&auction, &solver.node, limits).await;
    info!(
        auction = auction.id.as_deref().unwrap_or("quote"),
        orders = auction.orders.len(),
        solutions = solutions.len(),
        best_score = %solutions.first().map(|s| s.score).unwrap_or_default(),
        took = ?start.elapsed(),
        "Solved"
    );
    Json(Answer { solutions })
}

/// What became of a solution. Only for the log.
async fn notified(Json(what): Json<Value>) {
    info!(%what, "Notified");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_time_to_answer() {
        let now = DateTime::parse_from_rfc3339("2026-12-26T12:00:00Z")
            .unwrap()
            .to_utc();
        let left = |deadline| time_left(deadline, now, Duration::from_millis(500));
        assert_eq!(
            left("2026-12-26T12:00:10.250Z"),
            Duration::from_millis(9_750)
        );
        assert_eq!(left("2026-12-26T12:00:00.100Z"), Duration::ZERO);
        assert_eq!(left("2026-12-26T11:00:00Z"), Duration::ZERO);
        assert_eq!(left("soon"), Duration::ZERO);
    }

    #[test]
    fn options_are_sound() {
        use clap::CommandFactory;
        Options::command().debug_assert();
    }
}
