//! End-to-end runs of the load generator against in-process mock servers.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use clap::Parser;
use ethrex_rpc_bench::bench::{self, BenchArgs, LoadConfig, Picker, run_open_loop};
use ethrex_rpc_bench::compare::{self, LatencyKind};
use ethrex_rpc_bench::schedule::Arrival;
use ethrex_rpc_bench::stats::Recorder;
use ethrex_rpc_bench::transport::{Endpoint, JsonFramer, TransportKind};
use ethrex_rpc_bench::workload::{
    Class, HeadRelativeParams, Pool, Request, Target, Workload, WorkloadMeta,
};
use ethrex_rpc_bench::ws::{self, WsArgs};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Method, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio_tungstenite::tungstenite::Message;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Answers one JSON-RPC call the way the mock node does.
async fn answer(call: &Value) -> Value {
    let id = call.get("id").cloned().unwrap_or(Value::Null);
    let method = call["method"].as_str().unwrap_or("");
    let result = match method {
        "eth_chainId" => json!("0x1"),
        "eth_syncing" => json!(false),
        "eth_blockNumber" => json!("0x10"),
        "eth_getBlockByNumber" => {
            json!({"number": "0x10", "hash": "0x01", "timestamp": format!("0x{:x}", unix_now())})
        }
        "test_fail" => {
            return json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "boom"}});
        }
        "test_null" => Value::Null,
        "test_slow" => {
            tokio::time::sleep(Duration::from_millis(20)).await;
            json!("0x1")
        }
        "test_hang" => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            json!("0x1")
        }
        // A successful answer whose result contains nested error fields.
        "test_nested" => json!([{"calls": [{"status": "0x0", "error": {"code": 3}}]}]),
        _ => json!("0x1"),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

async fn answer_body(body: &[u8]) -> Vec<u8> {
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let reply = match parsed {
        Value::Array(calls) => {
            let mut replies = Vec::new();
            for call in &calls {
                replies.push(answer(call).await);
            }
            Value::Array(replies)
        }
        call => answer(&call).await,
    };
    serde_json::to_vec(&reply).unwrap_or_default()
}

static SCRAPES: AtomicU64 = AtomicU64::new(0);

fn metrics_text() -> String {
    let n = SCRAPES.fetch_add(1, Ordering::SeqCst);
    format!(
        "rpc_request_duration_seconds_bucket{{method=\"engine_newPayloadV4\",namespace=\"engine\",le=\"0.025\"}} {n}\n\
         rpc_request_duration_seconds_bucket{{method=\"engine_newPayloadV4\",namespace=\"engine\",le=\"+Inf\"}} {n}\n\
         rpc_request_duration_seconds_sum{{method=\"engine_newPayloadV4\",namespace=\"engine\"}} {}\n\
         rpc_request_duration_seconds_count{{method=\"engine_newPayloadV4\",namespace=\"engine\"}} {n}\n\
         process_resident_memory_bytes 123456789\n\
         head_height {n}\n",
        n as f64 * 0.02
    )
}

/// Serves JSON-RPC over HTTP/1.1 or h2c, plus `GET /metrics`.
async fn http_server(http2: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let service = service_fn(
                |request: hyper::Request<hyper::body::Incoming>| async move {
                    if request.method() == Method::GET {
                        return Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(
                            metrics_text(),
                        ))));
                    }
                    let body = request
                        .into_body()
                        .collect()
                        .await
                        .map(|b| b.to_bytes())
                        .unwrap_or_default();
                    Ok(Response::new(Full::new(Bytes::from(
                        answer_body(&body).await,
                    ))))
                },
            );
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                if http2 {
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(io, service)
                        .await;
                } else {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .await;
                }
            });
        }
    });
    format!("http://{address}")
}

/// Serves JSON-RPC over a Unix socket, writing each reply in two pieces to exercise
/// response framing.
async fn ipc_server(path: &Path) {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                loop {
                    let mut framer = JsonFramer::default();
                    let end = loop {
                        if let Ok(Some(end)) = framer.scan(&buffer) {
                            break end;
                        }
                        let mut chunk = [0u8; 4096];
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let request: Vec<u8> = buffer.drain(..end).collect();
                    let reply = answer_body(&request).await;
                    let (a, b) = reply.split_at(reply.len() / 2);
                    if stream.write_all(a).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    if stream.write_all(b).await.is_err() || stream.write_all(b"\n").await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
}

fn call(method: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": []})
}

fn target(name: &str, variants: &[(&str, Value)]) -> Target {
    Target {
        name: name.to_string(),
        class: Class::Medium,
        requests: variants
            .iter()
            .map(|(variant, body)| Request::new(variant, body.clone()))
            .collect(),
        rejected: 0,
    }
}

fn config(endpoint: Endpoint, connections: usize, timeout: Duration) -> LoadConfig {
    LoadConfig {
        endpoint: Arc::new(endpoint),
        connections,
        h2_streams: 4,
        timeout,
        drain_timeout: Duration::from_secs(3),
        arrival: Arrival::Constant,
        verify_parity: false,
    }
}

fn merged(outcome: &bench::RunOutcome) -> Recorder {
    let mut total = Recorder::default();
    for recorder in outcome.recorders.iter().flatten().flatten() {
        total.merge(recorder);
    }
    total
}

/// One run at 300 requests/s over ok, error, null and nested-error variants.
async fn verdicts_over(config: LoadConfig) {
    let pool = Pool::from_target(&target(
        "eth_call",
        &[
            ("ok", call("eth_chainId")),
            ("err", call("test_fail")),
            ("null", call("test_null")),
            ("nested", call("test_nested")),
            ("batch", json!([call("eth_chainId"), call("eth_chainId")])),
        ],
    ))
    .unwrap();
    let pools = Arc::new(vec![pool]);
    let outcome = run_open_loop(
        &config,
        pools.clone(),
        &Picker::Single(0),
        300.0,
        Duration::from_secs(1),
        7,
    )
    .await
    .unwrap();
    let total = merged(&outcome).report("x", outcome.elapsed_s);
    let c = total.counters;
    assert_eq!(c.scheduled, 300);
    assert_eq!(c.sent, 300, "{c:?}");
    assert_eq!(c.http_ok, 300);
    assert_eq!(
        c.transport_err + c.timeout_err + c.unfinished + c.malformed,
        0,
        "{c:?}"
    );
    assert_eq!(c.jsonrpc_ok + c.jsonrpc_err + c.jsonrpc_null, 300);
    let per_variant = |name: &str| {
        let index = pools[0].variants.iter().position(|v| v == name).unwrap();
        outcome.recorders[0].as_ref().unwrap()[index].counters
    };
    assert_eq!(per_variant("err").jsonrpc_err, per_variant("err").scheduled);
    assert_eq!(
        per_variant("null").jsonrpc_null,
        per_variant("null").scheduled
    );
    assert_eq!(
        per_variant("nested").jsonrpc_ok,
        per_variant("nested").scheduled
    );
    assert_eq!(
        per_variant("batch").jsonrpc_ok,
        per_variant("batch").scheduled
    );
    assert!(per_variant("ok").scheduled > 30);
    // Only usable results are timed.
    assert_eq!(total.service_us.count, c.jsonrpc_ok);
    assert!(
        total.achieved_rps > 200.0,
        "achieved {}",
        total.achieved_rps
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http1_open_loop_classifies_every_response() {
    let url = http_server(false).await;
    verdicts_over(config(
        Endpoint::new(TransportKind::Http1, &url, None).unwrap(),
        8,
        Duration::from_secs(5),
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_open_loop_classifies_every_response() {
    let url = http_server(true).await;
    verdicts_over(config(
        Endpoint::new(TransportKind::Http2, &url, None).unwrap(),
        2,
        Duration::from_secs(5),
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ipc_open_loop_frames_split_responses() {
    let path = std::env::temp_dir().join(format!("rpc-bench-{}.ipc", std::process::id()));
    ipc_server(&path).await;
    verdicts_over(config(
        Endpoint::new(TransportKind::Ipc, "http://unused:0", Some(path.clone())).unwrap(),
        4,
        Duration::from_secs(5),
    ))
    .await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saturated_server_shows_in_corrected_latency() {
    // One connection, 20 ms per call: capacity is 50 calls/s, the schedule asks for
    // 100/s. A closed-loop client would report ~20 ms; the open-loop schedule records
    // the backlog building up behind the single connection.
    let url = http_server(false).await;
    let config = config(
        Endpoint::new(TransportKind::Http1, &url, None).unwrap(),
        1,
        Duration::from_secs(5),
    );
    let pools = Arc::new(vec![
        Pool::from_target(&target("eth_call", &[("slow", call("test_slow"))])).unwrap(),
    ]);
    let outcome = run_open_loop(
        &config,
        pools,
        &Picker::Single(0),
        100.0,
        Duration::from_secs(1),
        1,
    )
    .await
    .unwrap();
    let report = merged(&outcome).report("slow", outcome.elapsed_s);
    assert_eq!(report.counters.jsonrpc_ok, 100, "{:?}", report.counters);
    assert!(
        report.service_us.p99 < 100_000,
        "service p99 {}",
        report.service_us.p99
    );
    assert!(
        report.corrected_us.p99 > 600_000,
        "corrected p99 {}",
        report.corrected_us.p99
    );
    assert!(report.corrected_us.p99 > 10 * report.service_us.p99);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn timeouts_are_counted_and_the_connection_recovers() {
    let url = http_server(false).await;
    let config = config(
        Endpoint::new(TransportKind::Http1, &url, None).unwrap(),
        2,
        Duration::from_millis(200),
    );
    let pools = Arc::new(vec![
        Pool::from_target(&target(
            "eth_call",
            &[("hang", call("test_hang")), ("ok", call("eth_chainId"))],
        ))
        .unwrap(),
    ]);
    let outcome = run_open_loop(
        &config,
        pools,
        &Picker::Single(0),
        20.0,
        Duration::from_secs(1),
        3,
    )
    .await
    .unwrap();
    let report = merged(&outcome).report("x", outcome.elapsed_s);
    let c = report.counters;
    assert!(c.timeout_err > 0, "{c:?}");
    assert!(c.jsonrpc_ok > 0, "{c:?}");
    assert_eq!(
        c.timeout_err + c.jsonrpc_ok + c.unfinished,
        c.scheduled,
        "{c:?}"
    );
    assert!(report.corrected_is_lower_bound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_servers_fail_fast() {
    // Nothing listens on port 9 of localhost.
    let config = config(
        Endpoint::new(TransportKind::Http1, "http://127.0.0.1:9", None).unwrap(),
        1,
        Duration::from_secs(1),
    );
    let pools = Arc::new(vec![
        Pool::from_target(&target("eth_call", &[("ok", call("eth_chainId"))])).unwrap(),
    ]);
    assert!(
        run_open_loop(
            &config,
            pools,
            &Picker::Single(0),
            10.0,
            Duration::from_millis(100),
            1
        )
        .await
        .is_err()
    );
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rpc-bench-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn small_workload(dir: &Path) {
    let mut fingerprinted = Request::new("default", call("eth_blockNumber"));
    // The mock answers "0x10"; this fingerprint was taken from that answer.
    fingerprinted.fingerprint =
        ethrex_rpc_bench::jsonrpc::fingerprint(br#"{"result":"0x10"}"#, None);
    let mut wrong = Request::new("stale", call("eth_chainId"));
    wrong.fingerprint = Some("0000000000000000".to_string());
    Workload {
        meta: WorkloadMeta {
            tool_version: "test".to_string(),
            url: "mock".to_string(),
            chain_id: 1,
            created_at_unix: 0,
            seed: 1,
            head: 16,
            body_floor: 1,
            sample_from: 1,
            harvest_blocks: 1,
            head_relative: HeadRelativeParams {
                seed: 1,
                blocks: 1,
                depth_min: 1,
                depth_max: 2,
            },
            targets: Vec::new(),
        },
        targets: vec![
            Target {
                name: "eth_chainId".to_string(),
                class: Class::Cheap,
                requests: vec![Request::new("default", call("eth_chainId"))],
                rejected: 0,
            },
            Target {
                name: "eth_getBlockReceipts".to_string(),
                class: Class::Medium,
                requests: vec![fingerprinted, wrong],
                rejected: 0,
            },
            Target {
                name: "eth_call".to_string(),
                class: Class::Medium,
                requests: vec![Request::new("default", call("test_slow"))],
                rejected: 0,
            },
        ],
    }
    .save(dir)
    .unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sweep_and_mix_write_reports_that_compare() {
    let url = http_server(false).await;
    let dir = temp_dir("cli");
    let workload = dir.join("workload");
    small_workload(&workload);
    let metrics = format!("{url}/metrics");
    let sweep = dir.join("sweep.json");
    let common = [
        "--workload",
        workload.to_str().unwrap(),
        "--url",
        url.as_str(),
        "--connections",
        "4",
        "--duration",
        "500ms",
        "--cooldown",
        "0s",
        "--rates-cheap",
        "50,100",
        "--rates-medium",
        "40",
        "--metrics-url",
        metrics.as_str(),
        "--verify-parity",
    ];
    let mut argv: Vec<&str> = common.to_vec();
    argv.extend([
        "--targets",
        "eth_chainId,eth_getBlockReceipts",
        "--report",
        sweep.to_str().unwrap(),
    ]);
    bench::run(bench_args(&argv)).await.unwrap();
    let report: bench::BenchReport =
        serde_json::from_slice(&std::fs::read(&sweep).unwrap()).unwrap();
    assert_eq!(report.steps.len(), 3);
    assert_eq!(report.steps[0].target, "eth_chainId");
    assert_eq!(report.steps[2].target, "eth_getBlockReceipts");
    let receipts = report.steps[2].total.as_ref().unwrap();
    // The stale fingerprint mismatches; the right one matches.
    assert!(receipts.counters.parity_mismatch > 0);
    assert!(receipts.counters.parity_mismatch < receipts.counters.jsonrpc_ok);
    let stale = report.steps[2]
        .variants
        .iter()
        .find(|v| v.name.ends_with(":stale"))
        .unwrap();
    assert_eq!(stale.counters.parity_mismatch, stale.counters.jsonrpc_ok);
    let engine = report.engine_total.as_ref().unwrap();
    assert!(engine.new_payload.count > 0);
    assert!(engine.new_payload.avg_ms.is_some());
    assert!(report.steps.iter().all(|s| s.engine.is_some()));

    let weights = dir.join("weights.json");
    std::fs::write(&weights, r#"{"eth_chainId": 3, "eth_call": 1}"#).unwrap();
    let mix = dir.join("mix.json");
    let mut argv: Vec<&str> = common.to_vec();
    argv.extend([
        "--mode",
        "mix",
        "--rate",
        "200",
        "--weights",
        weights.to_str().unwrap(),
        "--report",
        mix.to_str().unwrap(),
    ]);
    bench::run(bench_args(&argv)).await.unwrap();
    let report: bench::BenchReport = serde_json::from_slice(&std::fs::read(&mix).unwrap()).unwrap();
    let step = &report.steps[0];
    assert_eq!(step.target, "mix");
    assert_eq!(step.targets.len(), 2);
    let share = |name: &str| {
        let t = step.targets.iter().find(|t| t.name == name).unwrap();
        t.counters.scheduled as f64 / step.total.as_ref().unwrap().counters.scheduled as f64
    };
    assert!(
        (share("eth_chainId") - 0.75).abs() < 0.1,
        "share {}",
        share("eth_chainId")
    );

    // Comparing a report with itself shows no change.
    let base: bench::BenchReport = serde_json::from_slice(&std::fs::read(&sweep).unwrap()).unwrap();
    let comparison = compare::compare_bench(&base, &base, LatencyKind::Corrected, false);
    assert_eq!(comparison.rows.len(), 3);
    assert!(
        comparison
            .rows
            .iter()
            .all(|r| r.p50_delta_pct.unwrap_or(0.0) == 0.0)
    );
    assert!(compare::markdown(&comparison).contains("eth_getBlockReceipts"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_chain_is_refused() {
    let url = http_server(false).await;
    let dir = temp_dir("chain");
    let workload = dir.join("workload");
    small_workload(&workload);
    let mut meta: Value =
        serde_json::from_slice(&std::fs::read(workload.join("workload.json")).unwrap()).unwrap();
    meta["chain_id"] = json!(5);
    std::fs::write(workload.join("workload.json"), meta.to_string()).unwrap();
    let report = dir.join("r.json");
    let result = bench::run(bench_args(&[
        "--workload",
        workload.to_str().unwrap(),
        "--url",
        url.as_str(),
        "--report",
        report.to_str().unwrap(),
    ]))
    .await;
    assert!(result.unwrap_err().to_string().contains("chain"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A WebSocket node whose connection loop handles calls and notifications in turn, so a
/// slow call holds back the notifications queued behind it.
async fn ws_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (heads, _) = tokio::sync::broadcast::channel::<(u64, String)>(1024);
    let feed = heads.clone();
    tokio::spawn(async move {
        let mut number = 0u64;
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            number += 1;
            let head = json!({"number": format!("0x{number:x}"), "timestamp": format!("0x{:x}", unix_now()), "hash": "0x01"});
            let _ = feed.send((number, head.to_string()));
        }
    });
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut heads = heads.subscribe();
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut subscribed = Vec::new();
                loop {
                    tokio::select! {
                        message = socket.next() => {
                            let Some(Ok(Message::Text(text))) = message else { return };
                            let request: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                            let id = request["id"].clone();
                            let reply = if request["method"] == "eth_subscribe" {
                                let sub = format!("0x{}", subscribed.len() + 1);
                                subscribed.push((sub.clone(), request["params"].clone()));
                                json!({"jsonrpc": "2.0", "id": id, "result": sub})
                            } else {
                                // Handled inline: notifications wait.
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                json!({"jsonrpc": "2.0", "id": id, "result": "0x1"})
                            };
                            if socket.send(Message::text(reply.to_string())).await.is_err() { return }
                        }
                        head = heads.recv() => {
                            // One pending transaction per block, the same on every connection.
                            let Ok((tx, head)) = head else { continue };
                            for (sub, params) in &subscribed {
                                let result = match params[0].as_str() {
                                    Some("newHeads") => serde_json::from_str(&head).unwrap_or(Value::Null),
                                    _ if params[1] == json!(true) => json!({"hash": format!("0x{tx:064x}")}),
                                    _ => json!(format!("0x{tx:064x}")),
                                };
                                let note = json!({"jsonrpc": "2.0", "method": "eth_subscription", "params": {"subscription": sub, "result": result}});
                                if socket.send(Message::text(note.to_string())).await.is_err() { return }
                            }
                        }
                    }
                }
            });
        }
    });
    format!("ws://{address}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ws_bench_measures_fan_out_and_head_of_line_stalls() {
    let url = ws_server().await;
    let dir = temp_dir("ws");
    let workload = dir.join("workload");
    small_workload(&workload);
    let report_path = dir.join("ws.json");
    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: WsArgs,
    }
    let args = Wrapper::parse_from([
        "ws-bench",
        "--url",
        url.as_str(),
        "--subscribers",
        "4",
        "--duration",
        "3s",
        "--warmup",
        "200ms",
        "--tail",
        "300ms",
        "--hol-connections",
        "1",
        "--hol-rate",
        "5",
        "--hol-workload",
        workload.to_str().unwrap(),
        "--hol-targets",
        "eth_chainId",
        "--report",
        report_path.to_str().unwrap(),
    ])
    .args;
    ws::run(args).await.unwrap();
    let report: ws::WsReport =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    let run = &report.runs[0];
    assert_eq!(run.connected, 4);
    assert!(run.heads.blocks >= 20, "blocks {}", run.heads.blocks);
    assert_eq!(run.heads.missing_clean, 0);
    // Clean subscribers get each block within a few milliseconds of each other.
    assert!(
        run.heads.spread_us.p50 < 20_000,
        "spread {:?}",
        run.heads.spread_us
    );
    let hol = run.hol.as_ref().unwrap();
    assert!(hol.calls_sent >= 10, "{hol:?}");
    assert!(hol.calls_ok >= 10, "{hol:?}");
    assert!(hol.call_latency_us.p50 >= 140_000, "{hol:?}");
    // The slow calls hold the slow-call connection's notifications back.
    assert!(hol.head_stall_us.max >= 50_000, "{hol:?}");
    let hashes = run.pending_hashes.as_ref().unwrap();
    assert!(hashes.unique >= 20);
    assert_eq!(hashes.missing_clean, 0);
    assert!(hashes.lag_hol_us.max >= 50_000, "{hashes:?}");
    assert!(run.pending_full.as_ref().unwrap().unique >= 20);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `workload.json` exactly as earlier versions of the tool wrote it.
const LEGACY_META: &str = r#"{
  "tool_version": "0.1.0",
  "url": "http://127.0.0.1:8545",
  "chain_id": 1,
  "created_at_unix": 1764790000,
  "seed": 42,
  "head": 16,
  "body_floor": 1,
  "sample_from": 1,
  "harvest_blocks": 4,
  "head_relative": {"seed": 42, "blocks": 2, "depth_min": 1, "depth_max": 2},
  "targets": [
    {"name": "eth_chainId", "class": "cheap", "head_relative": false, "requests": 1, "variants": {"default": 1}, "rejected": 0},
    {"name": "eth_getBalance", "class": "cheap", "head_relative": false, "requests": 2, "variants": {"default": 2}, "rejected": 0},
    {"name": "eth_getBlockByNumber", "class": "medium", "head_relative": false, "requests": 5, "variants": {"full": 2, "hashes": 2, "latest": 1}, "rejected": 3},
    {"name": "eth_simulateV1", "class": "heavy", "head_relative": false, "requests": 5, "variants": {"1block": 2, "1block_overrides": 1, "3block": 1, "3block_overrides": 1}, "rejected": 40}
  ]
}"#;

/// The target files of [`LEGACY_META`], one request per line.
const LEGACY_TARGETS: &[(&str, &str)] = &[
    (
        "eth_chainId",
        r#"{"variant":"default","body":{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}}"#,
    ),
    (
        "eth_getBalance",
        r#"{"variant":"default","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00000000000000000000000000000000000000aa","latest"]}}
{"variant":"default","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00000000000000000000000000000000000000bb","latest"]}}"#,
    ),
    (
        "eth_getBlockByNumber",
        r#"{"variant":"hashes","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["0x3",false]},"fingerprint":"0011223344556677"}
{"variant":"full","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["0x3",true]},"fingerprint":"8899aabbccddeeff"}
{"variant":"hashes","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["0x5",false]},"fingerprint":"0123456789abcdef"}
{"variant":"full","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["0x5",true]},"fingerprint":"fedcba9876543210"}
{"variant":"latest","body":{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["latest",false]}}"#,
    ),
    (
        "eth_simulateV1",
        r#"{"variant":"1block","body":{"jsonrpc":"2.0","id":1,"method":"eth_simulateV1","params":[{"blockStateCalls":[{"calls":[{"from":"0x00000000000000000000000000000000000000aa","to":"0x00000000000000000000000000000000000000cc","input":"0x01","value":"0x0","gas":"0x5208"}]}]},"latest"]}}
{"variant":"1block_overrides","body":{"jsonrpc":"2.0","id":1,"method":"eth_simulateV1","params":[{"blockStateCalls":[{"calls":[{"from":"0x00000000000000000000000000000000000000aa","to":"0x00000000000000000000000000000000000000cc","input":"0x01","value":"0x1","gas":"0x5208"}],"stateOverrides":{"0x00000000000000000000000000000000000000aa":{"balance":"0x33b2e3c9fd0803ce8000000"}}}]},"latest"]}}
{"variant":"3block","body":{"jsonrpc":"2.0","id":1,"method":"eth_simulateV1","params":[{"blockStateCalls":[{"calls":[]},{"calls":[]},{"calls":[]}]},"latest"]}}
{"variant":"1block","body":{"jsonrpc":"2.0","id":1,"method":"eth_simulateV1","params":[{"blockStateCalls":[{"calls":[{"from":"0x00000000000000000000000000000000000000bb","to":"0x00000000000000000000000000000000000000cc","input":"0x02","value":"0x0","gas":"0x5208"}]}]},"latest"]}}
{"variant":"3block_overrides","body":{"jsonrpc":"2.0","id":1,"method":"eth_simulateV1","params":[{"blockStateCalls":[{"calls":[]},{"calls":[]},{"calls":[]}]},"latest"]}}"#,
    ),
];

fn legacy_workload(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("workload.json"), LEGACY_META).unwrap();
    for (name, lines) in LEGACY_TARGETS {
        std::fs::write(dir.join(format!("{name}.jsonl")), format!("{lines}\n")).unwrap();
    }
}

/// `target @ rate: variant=scheduled ...` for every step of a report.
fn scheduled_per_variant(report: &bench::BenchReport) -> Vec<String> {
    report
        .steps
        .iter()
        .map(|step| {
            let variants: Vec<String> = step
                .variants
                .iter()
                .map(|v| format!("{}={}", v.name, v.counters.scheduled))
                .collect();
            format!(
                "{} @ {}: {}",
                step.target,
                step.target_rps,
                variants.join(" ")
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_legacy_workload_replays_with_the_same_draws() {
    let url = http_server(false).await;
    let dir = temp_dir("legacy");
    let workload = dir.join("workload");
    legacy_workload(&workload);
    let common = [
        "--workload",
        workload.to_str().unwrap(),
        "--url",
        url.as_str(),
        "--connections",
        "2",
        "--duration",
        "500ms",
        "--cooldown",
        "0s",
        "--seed",
        "7",
    ];

    let sweep = dir.join("sweep.json");
    let mut argv: Vec<&str> = common.to_vec();
    argv.extend([
        "--targets",
        "eth_simulateV1,eth_chainId,eth_getBalance,eth_getBlockByNumber",
        "--rates-cheap",
        "40",
        "--rates-medium",
        "30",
        "--rates-heavy",
        "20",
        "--report",
        sweep.to_str().unwrap(),
    ]);
    bench::run(bench_args(&argv)).await.unwrap();
    let report: bench::BenchReport =
        serde_json::from_slice(&std::fs::read(&sweep).unwrap()).unwrap();
    // Recorded with the version that wrote LEGACY_META.
    assert_eq!(
        scheduled_per_variant(&report),
        [
            "eth_chainId @ 40: eth_chainId=20",
            "eth_getBalance @ 40: eth_getBalance=20",
            "eth_getBlockByNumber @ 30: eth_getBlockByNumber:hashes=3 eth_getBlockByNumber:full=6 eth_getBlockByNumber:latest=6",
            "eth_simulateV1 @ 20: eth_simulateV1:1block=1 eth_simulateV1:1block_overrides=5 eth_simulateV1:3block=4 eth_simulateV1:3block_overrides=0",
        ]
    );

    let mix = dir.join("mix.json");
    let mut argv: Vec<&str> = common.to_vec();
    argv.extend([
        "--mode",
        "mix",
        "--rate",
        "100",
        "--report",
        mix.to_str().unwrap(),
    ]);
    bench::run(bench_args(&argv)).await.unwrap();
    let report: bench::BenchReport = serde_json::from_slice(&std::fs::read(&mix).unwrap()).unwrap();
    assert_eq!(
        scheduled_per_variant(&report),
        [
            "mix @ 100: eth_chainId=10 eth_getBalance=18 eth_getBlockByNumber:hashes=0 eth_getBlockByNumber:full=2 eth_getBlockByNumber:latest=0 eth_simulateV1:1block=3 eth_simulateV1:1block_overrides=7 eth_simulateV1:3block=7 eth_simulateV1:3block_overrides=3",
        ]
    );
    assert_eq!(report.notes.len(), 10, "{:?}", report.notes);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_legacy_report_still_compares() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-sweep-report.json");
    let report: bench::BenchReport =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(report.steps.len(), 1);
    let comparison = compare::compare_bench(&report, &report, LatencyKind::Corrected, true);
    assert_eq!(comparison.rows.len(), 4);
    assert!(comparison.unmatched.is_empty());
    compare::run(compare::CompareArgs {
        base: path.clone(),
        candidate: path,
        latency: LatencyKind::Corrected,
        variants: false,
        out: None,
        json: None,
    })
    .unwrap();
}
