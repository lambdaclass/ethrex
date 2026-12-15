//! `harvest` against a small mock chain, then `bench --mode cold-sweep` and a variant
//! sweep over what it wrote.
//!
//! The mock enforces what a node enforces on simulations: a call that moves ether needs a
//! funded sender (otherwise the whole request fails with -38014), a token transfer needs a
//! balance in the token's balance mapping, and a wrapped-ether transfer needs a deposit
//! first.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use clap::Parser;
use ethrex_rpc_bench::bench::{self, BenchArgs};
use ethrex_rpc_bench::compare;
use ethrex_rpc_bench::harvest::{self, HarvestArgs};
use ethrex_rpc_bench::prng::fnv1a64;
use ethrex_rpc_bench::workload::{COLD_DIR, COLD_TARGETS, Workload};
use http_body_util::{BodyExt, Full};
use hyper::Response;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

const HEAD: u64 = 3000;
const TOKEN_SLOT: u64 = 2;
const HOLDER_BALANCE: u64 = 5000;
const TRANSFER: &str = "0xa9059cbb";
const DEPOSIT: &str = "0xd0e30db0";
const BALANCE_OF: &str = "0x70a08231";
const TRANSFER_TOPIC: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
const DEPOSIT_TOPIC: &str = "0xe1fffcc4923d04b559f4d29a8bfc6cda04eb5b0d3c460751c2402c5c5cc9109c";

fn token() -> String {
    format!("0x{:040x}", 0x70)
}

fn wrapped() -> String {
    format!("0x{:040x}", 0x77)
}

fn account(i: u64) -> String {
    format!("0x{:040x}", 0xe0 + i % 5)
}

fn word(address: &str) -> String {
    format!("{:0>64}", address.trim_start_matches("0x"))
}

fn block_hash(n: u64) -> String {
    format!("0x{n:064x}")
}

fn tx_hash(n: u64, index: u64) -> String {
    format!("0x{:060x}{:04x}", n, 0xf000 + index)
}

/// Block number of a block or transaction hash.
fn number_of_hash(hash: &str) -> u64 {
    let digits = hash.trim_start_matches("0x");
    if digits.ends_with("f000") || digits.ends_with("f001") {
        u64::from_str_radix(&digits[..60], 16).unwrap()
    } else {
        u64::from_str_radix(digits, 16).unwrap()
    }
}

/// The mock's keccak stand-in; consistent between `web3_sha3` and storage.
fn sha3(data: &str) -> String {
    format!("0x{:016x}{:048x}", fnv1a64(data.as_bytes()), 0)
}

fn quantity(n: u64) -> String {
    format!("0x{n:x}")
}

fn number_param(value: &Value) -> Option<u64> {
    match value.as_str()? {
        "latest" => Some(HEAD),
        text => u64::from_str_radix(text.trim_start_matches("0x"), 16).ok(),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn transactions(n: u64) -> Vec<Value> {
    vec![
        json!({"hash": tx_hash(n, 0), "from": account(n), "to": token(), "type": "0x2", "gas": "0x30000", "value": "0x0",
               "input": format!("{TRANSFER}{}{:064x}", word(&account(n + 1)), 7)}),
        json!({"hash": tx_hash(n, 1), "from": account(n + 1), "to": wrapped(), "type": "0x2", "gas": "0x20000", "value": "0x10", "input": DEPOSIT}),
    ]
}

fn block(n: u64, hydrated: bool) -> Value {
    if !(1..=HEAD).contains(&n) {
        return Value::Null;
    }
    let txs: Vec<Value> = transactions(n)
        .into_iter()
        .map(|tx| if hydrated { tx } else { tx["hash"].clone() })
        .collect();
    // Only the head's timestamp moves, so other blocks keep their fingerprints.
    let timestamp = if n == HEAD {
        now()
    } else {
        1_700_000_000 + n * 12
    };
    json!({"number": quantity(n), "hash": block_hash(n), "timestamp": quantity(timestamp),
           "miner": account(0), "baseFeePerGas": "0x1", "transactions": txs})
}

fn receipts(n: u64) -> Value {
    if !(1..=HEAD).contains(&n) {
        return Value::Null;
    }
    json!([
        {"transactionHash": tx_hash(n, 0), "status": "0x1", "logs": [
            {"address": token(), "topics": [TRANSFER_TOPIC, format!("0x{}", word(&account(n))), format!("0x{}", word(&account(n + 1)))]}
        ]},
        {"transactionHash": tx_hash(n, 1), "status": "0x1", "logs": [
            {"address": wrapped(), "topics": [DEPOSIT_TOPIC, format!("0x{}", word(&account(n + 1)))]}
        ]},
    ])
}

fn simulate(params: &Value) -> Result<Value, Value> {
    let blocks = params[0]["blockStateCalls"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut funded = BTreeSet::new();
    let mut token_keys = BTreeSet::new();
    let mut deposited = BTreeSet::new();
    let mut out = Vec::new();
    for (index, spec) in blocks.iter().enumerate() {
        for (address, overrides) in spec["stateOverrides"].as_object().into_iter().flatten() {
            if overrides.get("balance").is_some() {
                funded.insert(address.to_lowercase());
            }
            if *address == token() {
                token_keys.extend(
                    overrides["stateDiff"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(k, _)| k.clone()),
                );
            }
        }
        let mut calls = Vec::new();
        for call in spec["calls"].as_array().into_iter().flatten() {
            let from = call["from"].as_str().unwrap_or("").to_lowercase();
            let to = call["to"].as_str().unwrap_or("");
            let input = call["input"].as_str().unwrap_or("0x");
            let value = call["value"].as_str().unwrap_or("0x0");
            if !value
                .trim_start_matches("0x")
                .trim_start_matches('0')
                .is_empty()
                && !funded.contains(&from)
            {
                return Err(json!({"code": -38014, "message": "insufficient funds"}));
            }
            let ok_true = json!({"status": "0x1", "returnData": format!("0x{:064x}", 1)});
            let result = if to == token() && input.starts_with(TRANSFER) {
                let key = sha3(&format!("0x{}{:064x}", word(&from), TOKEN_SLOT));
                if token_keys.contains(&key) {
                    ok_true
                } else {
                    json!({"status": "0x0", "returnData": "0x"})
                }
            } else if to == wrapped() && input == DEPOSIT {
                deposited.insert(from.clone());
                json!({"status": "0x1", "returnData": "0x"})
            } else if to == wrapped() && input.starts_with(TRANSFER) {
                if deposited.contains(&from) {
                    ok_true
                } else {
                    json!({"status": "0x0", "returnData": "0x"})
                }
            } else {
                json!({"status": "0x1", "returnData": "0x"})
            };
            calls.push(result);
        }
        out.push(json!({"number": quantity(HEAD + 1 + index as u64), "calls": calls}));
    }
    Ok(Value::Array(out))
}

/// Requests the mock served, as `method params`, for the methods a cold sweep sends.
#[derive(Default)]
struct Served(Mutex<Vec<String>>);

fn answer(call: &Value, served: &Served) -> Value {
    let id = call.get("id").cloned().unwrap_or(Value::Null);
    let method = call["method"].as_str().unwrap_or("");
    let params = &call["params"];
    if COLD_TARGETS.contains(&method) && params[0] != "latest" {
        served.0.lock().unwrap().push(format!("{method} {params}"));
    }
    let result = match method {
        "eth_chainId" => json!("0x1"),
        "eth_syncing" => json!(false),
        "eth_blockNumber" => json!(quantity(HEAD)),
        "eth_getBlockByNumber" => block(number_param(&params[0]).unwrap_or(0), params[1] == true),
        "eth_getBlockByHash" => block(
            number_of_hash(params[0].as_str().unwrap_or("0x0")),
            params[1] == true,
        ),
        "eth_getBlockReceipts" => receipts(number_param(&params[0]).unwrap_or(0)),
        "eth_getTransactionReceipt" => json!({"transactionHash": params[0], "status": "0x1",
            "blockNumber": quantity(number_of_hash(params[0].as_str().unwrap_or("0x0")))}),
        "eth_getCode" => {
            let address = params[0].as_str().unwrap_or("");
            json!(if address == token() || address == wrapped() {
                "0x6080"
            } else {
                "0x"
            })
        }
        "eth_call" => {
            let data = params[0]["data"].as_str().unwrap_or("");
            if params[0]["to"] == token() && data.starts_with(BALANCE_OF) {
                json!(format!("0x{HOLDER_BALANCE:064x}"))
            } else {
                json!(format!("0x{:064x}", 1))
            }
        }
        "web3_sha3" => json!(sha3(params[0].as_str().unwrap_or(""))),
        "eth_getStorageAt" => {
            let key = params[1].as_str().unwrap_or("");
            let holds = params[0] == token()
                && (0..5)
                    .any(|i| key == sha3(&format!("0x{}{:064x}", word(&account(i)), TOKEN_SLOT)));
            json!(format!("0x{:064x}", if holds { HOLDER_BALANCE } else { 0 }))
        }
        "eth_simulateV1" => match simulate(params) {
            Ok(result) => result,
            Err(error) => return json!({"jsonrpc": "2.0", "id": id, "error": error}),
        },
        "eth_getRawTransactionByHash" => json!("0x02f8"),
        "eth_callBundle" => json!({"results": [{"gasUsed": "0x5208"}]}),
        "debug_traceBlockByNumber" | "debug_traceBlockByHash" => json!([{"txHash": "0x01"}]),
        _ => json!("0x1"),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

async fn mock_chain(served: Arc<Served>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let served = served.clone();
            let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                let served = served.clone();
                async move {
                    let body = request
                        .into_body()
                        .collect()
                        .await
                        .map(|b| b.to_bytes())
                        .unwrap_or_default();
                    let reply = match serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null)
                    {
                        Value::Array(calls) => {
                            Value::Array(calls.iter().map(|c| answer(c, &served)).collect())
                        }
                        call => answer(&call, &served),
                    };
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(reply.to_string()))))
                }
            });
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    format!("http://{address}")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rpc-bench-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn harvest_into(url: &str, out: &Path, cold_blocks: &str) -> anyhow::Result<()> {
    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: HarvestArgs,
    }
    let args = Wrapper::parse_from([
        "harvest",
        "--url",
        url,
        "--out",
        out.to_str().unwrap(),
        "--harvest-blocks",
        "8",
        "--sample",
        "16",
        "--heavy-sample",
        "4",
        "--pinned-blocks",
        "2",
        "--pin-depth-min",
        "2",
        "--pin-depth-max",
        "6",
        "--cold-blocks",
        cold_blocks,
    ])
    .args;
    harvest::run(args).await
}

fn bench_args(extra: &[&str]) -> BenchArgs {
    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: BenchArgs,
    }
    let mut argv = vec!["bench"];
    argv.extend_from_slice(extra);
    Wrapper::parse_from(argv).args
}

/// The block a block or receipt read touches.
fn block_read(method: &str, params: &Value) -> u64 {
    match method {
        "eth_getBlockByNumber" | "eth_getBlockReceipts" => number_param(&params[0]).unwrap(),
        _ => number_of_hash(params[0].as_str().unwrap()),
    }
}

fn reads(workload: &Workload, names: &[&str]) -> Vec<u64> {
    names
        .iter()
        .filter_map(|name| workload.target(name))
        .flat_map(|target| target.requests.iter())
        .filter(|request| request.body["params"][0] != "latest")
        .map(|request| {
            block_read(
                request.body["method"].as_str().unwrap(),
                &request.body["params"],
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harvest_builds_funded_simulations_and_a_disjoint_cold_pool_that_a_cold_sweep_never_reuses()
{
    let served = Arc::new(Served::default());
    let url = mock_chain(served.clone()).await;
    let dir = temp_dir("cold");
    let out = dir.join("workload");
    harvest_into(&url, &out, "100").await.unwrap();
    let workload = Workload::load(&out).unwrap();

    // Simulations: every variant, every sender funded, so the request with a value
    // transfer from a real sender survives the mock's funds check.
    let simulations = workload.target("eth_simulateV1").unwrap();
    let variants = simulations.info().variants;
    for variant in ["1block", "1block_overrides", "8block_mutating"] {
        assert!(
            variants.get(variant).is_some_and(|n| *n > 0),
            "{variants:?}"
        );
    }
    for request in &simulations.requests {
        let blocks = request.body["params"][0]["blockStateCalls"]
            .as_array()
            .unwrap();
        let overrides = blocks[0]["stateOverrides"].as_object().unwrap();
        for call in blocks.iter().flat_map(|b| b["calls"].as_array().unwrap()) {
            assert!(
                overrides[call["from"].as_str().unwrap()]["balance"].is_string(),
                "{call}"
            );
        }
        if request.variant == "8block_mutating" {
            assert_eq!(blocks.len(), 8);
            let calls: Vec<&Value> = blocks
                .iter()
                .flat_map(|b| b["calls"].as_array().unwrap())
                .collect();
            assert!(
                calls
                    .iter()
                    .any(|c| c["to"] == wrapped().as_str() && c["input"] == DEPOSIT)
            );
            assert!(overrides[&token()]["stateDiff"].is_object());
        }
    }

    // Cold pool: 100 requests per target, one per block, no block shared with another
    // cold request or with the warm sample, none among the newest 1024 blocks.
    let cold = Workload::load(&out.join(COLD_DIR)).unwrap();
    let cold_blocks = reads(&cold, COLD_TARGETS);
    assert_eq!(cold_blocks.len(), 400);
    assert_eq!(cold_blocks.iter().collect::<BTreeSet<_>>().len(), 400);
    for name in COLD_TARGETS {
        assert_eq!(cold.target(name).unwrap().requests.len(), 100, "{name}");
    }
    let warm: BTreeSet<u64> = reads(&workload, COLD_TARGETS).into_iter().collect();
    assert!(!warm.is_empty());
    assert!(
        cold_blocks
            .iter()
            .all(|n| !warm.contains(n) && *n <= HEAD - 1024),
        "{cold_blocks:?}"
    );
    let by_number = cold.target("eth_getBlockByNumber").unwrap().info().variants;
    assert_eq!(
        by_number,
        BTreeMap::from([("full".to_string(), 50), ("hashes".to_string(), 50)])
    );

    // A cold sweep sends each cold request at most once, in pool order, and says how much
    // of each pool it used.
    served.0.lock().unwrap().clear();
    let report_path = dir.join("cold.json");
    let common = [
        "--workload",
        out.to_str().unwrap(),
        "--url",
        url.as_str(),
        "--connections",
        "4",
        "--duration",
        "500ms",
        "--cooldown",
        "0s",
    ];
    let mut argv = common.to_vec();
    argv.extend([
        "--mode",
        "cold-sweep",
        "--rates-cold",
        "40,80",
        "--verify-parity",
        "--report",
        report_path.to_str().unwrap(),
    ]);
    bench::run(bench_args(&argv)).await.unwrap();
    let report: bench::BenchReport =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(report.steps.len(), 8);
    for step in &report.steps {
        let total = step.total.as_ref().unwrap();
        assert_eq!(
            total.counters.scheduled,
            (step.target_rps / 2.0) as u64,
            "{}",
            step.target
        );
        assert_eq!(total.counters.jsonrpc_ok, total.counters.scheduled);
        assert_eq!(total.counters.parity_mismatch, 0);
    }
    assert_eq!(report.cold_pools.len(), 4);
    assert!(
        report
            .cold_pools
            .iter()
            .all(|p| p.entries == 100 && p.used == 60)
    );
    assert!(report.notes.iter().any(|n| n.starts_with("cold sweep")));
    let sent = served.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 240);
    assert_eq!(
        sent.iter().collect::<BTreeSet<_>>().len(),
        240,
        "a cold request was sent twice"
    );
    // In pool order: the first receipts sent are the first in the pool.
    let first_receipt = &cold.target("eth_getBlockReceipts").unwrap().requests[0].body["params"];
    assert!(sent.contains(&format!("eth_getBlockReceipts {first_receipt}")));

    // A plan larger than the pool is refused before any load.
    let big_path = dir.join("big.json");
    let mut argv = common.to_vec();
    argv.extend([
        "--mode",
        "cold-sweep",
        "--rates-cold",
        "500",
        "--report",
        big_path.to_str().unwrap(),
    ]);
    let error = bench::run(bench_args(&argv)).await.unwrap_err().to_string();
    assert!(error.contains("--cold-blocks"), "{error}");

    // One variant swept on its own, and a sweep never compares with a cold sweep.
    let sweep_path = dir.join("sweep.json");
    let mut argv = common.to_vec();
    argv.extend([
        "--targets",
        "eth_simulateV1:8block_mutating,eth_getBlockReceipts",
        "--rates-heavy",
        "10",
        "--rates-medium",
        "40",
        "--report",
        sweep_path.to_str().unwrap(),
    ]);
    bench::run(bench_args(&argv)).await.unwrap();
    let sweep: bench::BenchReport =
        serde_json::from_slice(&std::fs::read(&sweep_path).unwrap()).unwrap();
    let names: Vec<&str> = sweep.steps.iter().map(|s| s.target.as_str()).collect();
    assert_eq!(
        names,
        ["eth_getBlockReceipts", "eth_simulateV1:8block_mutating"]
    );
    let mutating = &sweep.steps[1];
    assert_eq!(mutating.variants.len(), 1);
    assert_eq!(mutating.variants[0].name, "eth_simulateV1:8block_mutating");
    assert_eq!(mutating.total.as_ref().unwrap().counters.jsonrpc_ok, 5);
    let error = compare::run(compare::CompareArgs {
        base: sweep_path,
        candidate: report_path,
        latency: compare::LatencyKind::Corrected,
        variants: false,
        out: None,
        json: None,
    })
    .unwrap_err()
    .to_string();
    assert!(error.contains("different modes"), "{error}");

    // Harvesting again without a cold pool removes the old one.
    harvest_into(&url, &out, "0").await.unwrap();
    assert!(!out.join(COLD_DIR).exists());
    let none_path = dir.join("none.json");
    let mut argv = common.to_vec();
    argv.extend([
        "--mode",
        "cold-sweep",
        "--report",
        none_path.to_str().unwrap(),
    ]);
    assert!(
        bench::run(bench_args(&argv))
            .await
            .unwrap_err()
            .to_string()
            .contains("no cold pool")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cold_pool_that_does_not_fit_the_window_stops_the_harvest_early() {
    let served = Arc::new(Served::default());
    let url = mock_chain(served).await;
    let dir = temp_dir("cold-small");
    // 3000 blocks, minus the newest 1024 and a margin: far fewer than 4 x 1000.
    let error = harvest_into(&url, &dir.join("workload"), "1000")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("--cold-blocks"), "{error}");
    assert!(!dir.exists());
}
