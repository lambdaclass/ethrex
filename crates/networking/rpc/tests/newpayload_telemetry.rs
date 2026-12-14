//! Isolated end-to-end Auth-RPC telemetry tests for `engine_newPayload*`.
//!
//! Runs in its own integration-test binary so `ethrex_metrics::blocks::METRICS_BLOCKS` is
//! not shared with any other `ethrex-rpc` test, enabling exact (`+1` / `+0`) delta
//! assertions for every ingress, pre-enqueue, queue-wait, phase, gas-tier, and persist
//! histogram across fixed-length, chunked, follower, fresh-batch, failed-enqueue, and
//! invalid-params paths, plus controlled header-to-body pauses proving both framing paths
//! anchor ingress before body extraction.
//!
//! The telemetry-disabled path (both `metrics` feature and `perf_logs_enabled` off) is
//! exercised in `ethrex-blockchain` (`cargo test -p ethrex-blockchain --lib`) and
//! `ethrex-storage` (`persist_stats` unit tests).

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::{
    H256,
    types::{
        Block, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
        block_access_list::BlockAccessList, requests::EncodedRequests,
    },
};
use ethrex_rpc::{
    DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE, RpcApiContext,
    test_utils::{
        call_authrpc, call_authrpc_with_ingress_at, close_block_executor,
        default_context_with_gated_executor, default_context_with_storage, hold_payload_in_flight,
        jwt_auth_header_for, read_response, send_request_head,
        spawn_authrpc_server_with_ingress_notify, v5_raw_fast_path_hits,
    },
    types::payload::ExecutionPayload,
};
use ethrex_storage::{EngineType, Store};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Copy)]
struct MetricSums {
    ingress_cold_0_5m_ms: f64,
    pre_enqueue_ms: f64,
    queue_wait_ms: f64,
    persist_backlog_sum: f64,
    persist_block_ms: f64,
    persist_queue_wait_ms: f64,
}

impl MetricSums {
    fn snapshot() -> Self {
        let text = ethrex_metrics::blocks::METRICS_BLOCKS
            .gather_metrics()
            .expect("gather block metrics");
        let sum = |prefix: &str| -> f64 {
            text.lines()
                .filter(|line| line.starts_with(prefix))
                .filter_map(|line| line.split_whitespace().last()?.parse::<f64>().ok())
                .sum()
        };
        Self {
            ingress_cold_0_5m_ms: sum(
                "newpayload_ingress_to_response_ms_sum{window=\"cold_0_5m\"} ",
            ),
            pre_enqueue_ms: sum("newpayload_pre_enqueue_ms_sum "),
            queue_wait_ms: sum("newpayload_queue_wait_ms_sum "),
            persist_backlog_sum: sum("persist_backlog_at_block_start_sum{source=\"new_payload\"} "),
            persist_block_ms: sum("persist_block_ms_sum "),
            persist_queue_wait_ms: sum("persist_queue_wait_ms_sum "),
        }
    }

    fn delta(self, before: Self) -> Self {
        Self {
            ingress_cold_0_5m_ms: self.ingress_cold_0_5m_ms - before.ingress_cold_0_5m_ms,
            pre_enqueue_ms: self.pre_enqueue_ms - before.pre_enqueue_ms,
            queue_wait_ms: self.queue_wait_ms - before.queue_wait_ms,
            persist_backlog_sum: self.persist_backlog_sum - before.persist_backlog_sum,
            persist_block_ms: self.persist_block_ms - before.persist_block_ms,
            persist_queue_wait_ms: self.persist_queue_wait_ms - before.persist_queue_wait_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MetricCounts {
    ingress_cold_0_5m: u64,
    ingress_warming_5_15m: u64,
    ingress_warm_15m_plus: u64,
    pre_enqueue: u64,
    queue_wait: u64,
    phase_setup: u64,
    phase_validate: u64,
    phase_exec: u64,
    phase_merkle_drain: u64,
    phase_store: u64,
    phase_total: u64,
    gas_tier_lt_15m: u64,
    persist_backlog: u64,
    persist_block: u64,
    persist_queue_wait: u64,
}

impl MetricCounts {
    fn snapshot() -> Self {
        let text = ethrex_metrics::blocks::METRICS_BLOCKS
            .gather_metrics()
            .expect("gather block metrics");
        let count = |prefix: &str| -> u64 {
            text.lines()
                .filter(|line| line.starts_with(prefix))
                .filter_map(|line| line.split_whitespace().last()?.parse::<u64>().ok())
                .sum()
        };
        Self {
            ingress_cold_0_5m: count(
                "newpayload_ingress_to_response_ms_count{window=\"cold_0_5m\"} ",
            ),
            ingress_warming_5_15m: count(
                "newpayload_ingress_to_response_ms_count{window=\"warming_5_15m\"} ",
            ),
            ingress_warm_15m_plus: count(
                "newpayload_ingress_to_response_ms_count{window=\"warm_15m_plus\"} ",
            ),
            pre_enqueue: count("newpayload_pre_enqueue_ms_count "),
            queue_wait: count("newpayload_queue_wait_ms_count "),
            phase_setup: count("block_phase_ms_count{phase=\"setup\",source=\"new_payload\"} "),
            phase_validate: count(
                "block_phase_ms_count{phase=\"validate\",source=\"new_payload\"} ",
            ),
            phase_exec: count("block_phase_ms_count{phase=\"exec\",source=\"new_payload\"} "),
            phase_merkle_drain: count(
                "block_phase_ms_count{phase=\"merkle_drain\",source=\"new_payload\"} ",
            ),
            phase_store: count("block_phase_ms_count{phase=\"store\",source=\"new_payload\"} "),
            phase_total: count("block_phase_ms_count{phase=\"total\",source=\"new_payload\"} "),
            gas_tier_lt_15m: count(
                "block_total_by_gas_tier_ms_count{gas_tier=\"lt_15m\",source=\"new_payload\"} ",
            ),
            persist_backlog: count("persist_backlog_at_block_start_count{source=\"new_payload\"} "),
            persist_block: count("persist_block_ms_count "),
            persist_queue_wait: count("persist_queue_wait_ms_count "),
        }
    }

    fn delta(self, before: Self) -> Self {
        Self {
            ingress_cold_0_5m: self.ingress_cold_0_5m - before.ingress_cold_0_5m,
            ingress_warming_5_15m: self.ingress_warming_5_15m - before.ingress_warming_5_15m,
            ingress_warm_15m_plus: self.ingress_warm_15m_plus - before.ingress_warm_15m_plus,
            pre_enqueue: self.pre_enqueue - before.pre_enqueue,
            queue_wait: self.queue_wait - before.queue_wait,
            phase_setup: self.phase_setup - before.phase_setup,
            phase_validate: self.phase_validate - before.phase_validate,
            phase_exec: self.phase_exec - before.phase_exec,
            phase_merkle_drain: self.phase_merkle_drain - before.phase_merkle_drain,
            phase_store: self.phase_store - before.phase_store,
            phase_total: self.phase_total - before.phase_total,
            gas_tier_lt_15m: self.gas_tier_lt_15m - before.gas_tier_lt_15m,
            persist_backlog: self.persist_backlog - before.persist_backlog,
            persist_block: self.persist_block - before.persist_block,
            persist_queue_wait: self.persist_queue_wait - before.persist_queue_wait,
        }
    }
}

type PersistHoldChannels = (
    std::sync::mpsc::SyncSender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[derive(Debug)]
struct HeldWriteBackend {
    inner: ethrex_storage::backend::in_memory::InMemoryBackend,
    hold: Arc<Mutex<Option<PersistHoldChannels>>>,
}

struct HeldWriteBatch {
    inner: Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>,
    hold: Arc<Mutex<Option<PersistHoldChannels>>>,
}

impl ethrex_storage::api::StorageWriteBatch for HeldWriteBatch {
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), ethrex_storage::error::StoreError> {
        if table == ethrex_storage::api::tables::HEADERS && !batch.is_empty() {
            let pending = self.hold.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((entered, release)) = pending {
                let _ = entered.send(());
                let _ = release.recv();
            }
        }
        self.inner.put_batch(table, batch)
    }

    fn delete(
        &mut self,
        table: &'static str,
        key: &[u8],
    ) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.delete(table, key)
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.delete_range(table, start, end)
    }

    fn merge(
        &mut self,
        table: &'static str,
        key: &[u8],
        operand: &[u8],
    ) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.merge(table, key, operand)
    }

    fn commit(&mut self) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.commit()
    }
}

impl ethrex_storage::api::StorageBackend for HeldWriteBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.clear_table(table)
    }

    fn begin_read(
        &self,
    ) -> Result<Arc<dyn ethrex_storage::api::StorageReadView>, ethrex_storage::error::StoreError>
    {
        self.inner.begin_read()
    }

    fn begin_write(
        &self,
    ) -> Result<
        Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>,
        ethrex_storage::error::StoreError,
    > {
        Ok(Box::new(HeldWriteBatch {
            inner: self.inner.begin_write()?,
            hold: Arc::clone(&self.hold),
        }))
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<
        Box<dyn ethrex_storage::api::StorageLockedView + 'static>,
        ethrex_storage::error::StoreError,
    > {
        self.inner.begin_locked(table_name)
    }

    fn create_checkpoint(
        &self,
        path: &std::path::Path,
    ) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.create_checkpoint(path)
    }

    fn flush(&self) -> Result<(), ethrex_storage::error::StoreError> {
        self.inner.flush()
    }
}

async fn prague_block_and_store() -> (Block, Store) {
    let genesis_path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/genesis/execution-api.json"
    ));
    let genesis = Genesis::try_from(genesis_path).expect("load genesis");
    let mut store = Store::new("telemetry-test", EngineType::InMemory).expect("store");
    store.add_initial_state(genesis).await.expect("genesis");
    let blockchain = Blockchain::for_test_harness(store.clone());
    let genesis_header = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis header");
    let args = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: Default::default(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &store, Bytes::new()).expect("template");
    let built = blockchain.build_payload(template).expect("build payload");
    (built.payload, store)
}

async fn amsterdam_block_and_store() -> (Block, BlockAccessList, Vec<EncodedRequests>, Store) {
    let genesis_path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/genesis/l1-bal.json"
    ));
    let genesis = Genesis::try_from(genesis_path).expect("load amsterdam genesis");
    let mut store = Store::new("telemetry-test-v5", EngineType::InMemory).expect("store");
    store.add_initial_state(genesis).await.expect("genesis");
    let blockchain = Blockchain::for_test_harness(store.clone());
    let genesis_header = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis header");
    let args = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: Default::default(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 5,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &store, Bytes::new()).expect("template");
    let built = blockchain.build_payload(template).expect("build payload");
    let requests = built
        .requests
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect();
    (
        built.payload,
        built
            .block_access_list
            .expect("amsterdam build produces BAL"),
        requests,
        store,
    )
}

fn new_payload_v5_body(
    block: &Block,
    bal: BlockAccessList,
    requests: &[EncodedRequests],
    id: u64,
) -> String {
    let payload = ExecutionPayload::from_block(block.clone(), Some(bal));
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "engine_newPayloadV5",
        "params": [
            payload,
            Vec::<H256>::new(),
            H256::zero(),
            requests,
        ],
    })
    .to_string()
}

fn new_payload_v4_body(block: &Block, id: u64) -> String {
    let payload = ExecutionPayload::from_block(block.clone(), None);
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "engine_newPayloadV4",
        "params": [
            payload,
            Vec::<H256>::new(),
            H256::zero(),
            Vec::<EncodedRequests>::new(),
        ],
    })
    .to_string()
}

#[tokio::test]
async fn new_payload_telemetry_records_exact_deltas_across_all_http_paths() {
    const {
        assert!(
            ethrex_blockchain::BLOCK_METRICS_ENABLED,
            "ethrex-rpc dev-dependencies must enable ethrex-blockchain/metrics"
        );
    }

    let full_execution_delta = MetricCounts {
        ingress_cold_0_5m: 1,
        ingress_warming_5_15m: 0,
        ingress_warm_15m_plus: 0,
        pre_enqueue: 1,
        queue_wait: 1,
        phase_setup: 1,
        phase_validate: 1,
        phase_exec: 1,
        phase_merkle_drain: 1,
        phase_store: 1,
        phase_total: 1,
        gas_tier_lt_15m: 1,
        persist_backlog: 1,
        persist_block: 1,
        persist_queue_wait: 1,
    };
    let ingress_only_delta = MetricCounts {
        ingress_cold_0_5m: 1,
        ingress_warming_5_15m: 0,
        ingress_warm_15m_plus: 0,
        pre_enqueue: 0,
        queue_wait: 0,
        phase_setup: 0,
        phase_validate: 0,
        phase_exec: 0,
        phase_merkle_drain: 0,
        phase_store: 0,
        phase_total: 0,
        gas_tier_lt_15m: 0,
        persist_backlog: 0,
        persist_block: 0,
        persist_queue_wait: 0,
    };

    // 1. Fixed-length single `engine_newPayloadV4` HTTP request with a synchronized 40ms
    // pause after server-side ingress admission (`reserve_body_budget`) and before writing
    // the body: verifies exact counts (+1) AND that ingress timing starts before body
    // extraction (`ingress_ms >= 35` and `pre_enqueue_ms >= 35`).
    {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let auth = jwt_auth_header_for(&ctx);
        let body = new_payload_v4_body(&block, 1);
        let (server, ingress_notify) =
            spawn_authrpc_server_with_ingress_notify(&ctx, DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE)
                .await;

        let before = MetricCounts::snapshot();
        let sums_before = MetricSums::snapshot();
        let mut stream = send_request_head(server.addr, auth.as_ref(), Some(body.len())).await;
        spawned_rt::tasks::timeout(Duration::from_secs(5), ingress_notify.notified())
            .await
            .expect("fixed-length request must enter reserve_body_budget within 5s");
        spawned_rt::tasks::sleep(Duration::from_millis(40)).await;
        stream
            .write_all(body.as_bytes())
            .await
            .expect("write fixed-length body");
        let (status, text) = read_response(&mut stream).await;
        server.shutdown().await;
        assert_eq!(status, 200, "unexpected fixed-length status: {text}");
        let resp: serde_json::Value = serde_json::from_str(&text).expect("parse fixed-length JSON");
        assert_eq!(resp["result"]["status"], "VALID", "{resp}");
        ctx.storage
            .wait_for_persistence_idle()
            .await
            .expect("wait for persist worker");
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            full_execution_delta,
            "fixed-length single newPayloadV4 must increment every metric exactly once"
        );
        let sums_delta = MetricSums::snapshot().delta(sums_before);
        assert!(
            sums_delta.ingress_cold_0_5m_ms >= 35.0,
            "fixed-length ingress_to_response_ms ({:.2}ms) must include pre-body pause",
            sums_delta.ingress_cold_0_5m_ms
        );
        assert!(
            sums_delta.pre_enqueue_ms >= 35.0,
            "fixed-length pre_enqueue_ms ({:.2}ms) must include pre-body pause",
            sums_delta.pre_enqueue_ms
        );
    }

    // 2. Chunked (`Transfer-Encoding: chunked`) `engine_newPayloadV4` HTTP request with
    // the same synchronized 40ms post-ingress / pre-body pause: verifies the unified
    // `reserve_body_budget` ingress timestamp propagates through `charge_as_read` before
    // body extraction.
    {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let auth = jwt_auth_header_for(&ctx);
        let body = new_payload_v4_body(&block, 2);
        let (server, ingress_notify) =
            spawn_authrpc_server_with_ingress_notify(&ctx, DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE)
                .await;

        let before = MetricCounts::snapshot();
        let sums_before = MetricSums::snapshot();
        let mut stream = send_request_head(server.addr, auth.as_ref(), None).await;
        spawned_rt::tasks::timeout(Duration::from_secs(5), ingress_notify.notified())
            .await
            .expect("chunked request must enter reserve_body_budget within 5s");
        spawned_rt::tasks::sleep(Duration::from_millis(40)).await;
        let chunked_payload = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        stream
            .write_all(chunked_payload.as_bytes())
            .await
            .expect("write chunked body");
        let (status, text) = read_response(&mut stream).await;
        server.shutdown().await;
        assert_eq!(status, 200, "unexpected chunked status: {text}");
        let resp: serde_json::Value = serde_json::from_str(&text).expect("parse chunked JSON");
        assert_eq!(resp["result"]["status"], "VALID", "{resp}");
        ctx.storage
            .wait_for_persistence_idle()
            .await
            .expect("wait for persist worker");
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            full_execution_delta,
            "chunked single newPayloadV4 must increment every metric exactly once"
        );
        let sums_delta = MetricSums::snapshot().delta(sums_before);
        assert!(
            sums_delta.ingress_cold_0_5m_ms >= 35.0,
            "chunked ingress_to_response_ms ({:.2}ms) must include pre-body pause",
            sums_delta.ingress_cold_0_5m_ms
        );
        assert!(
            sums_delta.pre_enqueue_ms >= 35.0,
            "chunked pre_enqueue_ms ({:.2}ms) must include pre-body pause",
            sums_delta.pre_enqueue_ms
        );
    }

    // 3. Follower path: block already in-flight; bounded wait verifies the follower answers
    // `VALID` and increments only `newpayload_ingress_to_response_ms` (0 enqueue/exec/persist).
    {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let hash = block.hash();
        let hold = hold_payload_in_flight(&ctx, hash);
        let baseline_receivers = hold.receiver_count();
        let auth = jwt_auth_header_for(&ctx);
        let body = new_payload_v4_body(&block, 3);
        let follower_ctx = RpcApiContext::clone(&ctx);

        let before = MetricCounts::snapshot();
        let follower =
            spawned_rt::tasks::spawn(async move { call_authrpc(&follower_ctx, auth, body).await });
        spawned_rt::tasks::timeout(Duration::from_secs(5), async {
            while hold.receiver_count() == baseline_receivers {
                spawned_rt::tasks::yield_now().await;
            }
        })
        .await
        .expect("follower must join in-flight slot within 5s");
        hold.publish_valid(hash);
        let resp = spawned_rt::tasks::timeout(Duration::from_secs(5), follower)
            .await
            .expect("follower response within 5s")
            .expect("join follower task");
        assert_eq!(resp["result"]["status"], "VALID", "{resp}");
        assert_eq!(
            ctx.storage
                .get_block_header_by_hash(hash)
                .expect("read header"),
            None
        );
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            ingress_only_delta,
            "follower request must observe ingress_to_response (+1) and 0 enqueue/exec/persist"
        );
    }

    // 4. Fresh HTTP batch `[engine_newPayloadV4, engine_exchangeCapabilities]`:
    // uses a brand-new unimported block to prove `ingress_at` propagates through batch
    // admission into pre-enqueue, executor queue wait, phases, and persist.
    {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let auth = jwt_auth_header_for(&ctx);
        let single_body = new_payload_v4_body(&block, 4);
        let batch_body = format!(
            r#"[{single_body},{{"jsonrpc":"2.0","id":9,"method":"engine_exchangeCapabilities","params":[[]]}}]"#
        );

        let before = MetricCounts::snapshot();
        let resp = call_authrpc(&ctx, auth, batch_body).await;
        assert!(resp.is_array(), "{resp}");
        assert_eq!(resp.as_array().map(Vec::len), Some(2));
        assert_eq!(resp[0]["result"]["status"], "VALID", "{resp}");
        ctx.storage
            .wait_for_persistence_idle()
            .await
            .expect("wait for persist worker");
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            full_execution_delta,
            "fresh batch newPayloadV4 must propagate ingress_at and increment every metric once"
        );
    }

    // 5. Failed enqueue (closed block executor channel) end-to-end over HTTP:
    // returns a JSON-RPC error, records `newpayload_ingress_to_response_ms` (+1), and does
    // NOT report pre-enqueue admission, queue wait, phases, or persist (+0).
    {
        let (block, store) = prague_block_and_store().await;
        let mut ctx = default_context_with_storage(store).await;
        close_block_executor(&mut ctx);
        let auth = jwt_auth_header_for(&ctx);
        let body = new_payload_v4_body(&block, 5);

        let before = MetricCounts::snapshot();
        let resp = call_authrpc(&ctx, auth, body).await;
        assert!(
            resp["error"].is_object(),
            "closed executor must return a JSON-RPC error: {resp}"
        );
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            ingress_only_delta,
            "failed enqueue over HTTP must not record pre_enqueue, queue_wait, phases, or persist"
        );
    }

    // 6. Malformed/invalid-params `engine_newPayloadV3` request: returns JSON-RPC error
    // and records only `newpayload_ingress_to_response_ms` (+1).
    {
        let (_, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let auth = jwt_auth_header_for(&ctx);

        let before = MetricCounts::snapshot();
        let resp = call_authrpc(
            &ctx,
            auth,
            r#"{"jsonrpc":"2.0","id":6,"method":"engine_newPayloadV3","params":[]}"#.to_string(),
        )
        .await;
        assert!(
            resp["error"].is_object(),
            "invalid params must return a JSON-RPC error: {resp}"
        );
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            ingress_only_delta,
            "invalid-params newPayloadV3 must record ingress_to_response (+1) only"
        );
    }

    // 7. Amsterdam `engine_newPayloadV5` raw fast path with a synchronized 40ms
    // post-ingress / pre-body pause: verifies the separate V5 ingress propagation and
    // response observation record exact (+1) deltas and include the pre-body pause.
    {
        let (block, bal, requests, store) = amsterdam_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let auth = jwt_auth_header_for(&ctx);
        let body = new_payload_v5_body(&block, bal, &requests, 7);
        let (server, ingress_notify) =
            spawn_authrpc_server_with_ingress_notify(&ctx, DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE)
                .await;

        let before = MetricCounts::snapshot();
        let sums_before = MetricSums::snapshot();
        let v5_fast_before = v5_raw_fast_path_hits();
        let mut stream = send_request_head(server.addr, auth.as_ref(), Some(body.len())).await;
        spawned_rt::tasks::timeout(Duration::from_secs(5), ingress_notify.notified())
            .await
            .expect("v5 request must enter reserve_body_budget within 5s");
        spawned_rt::tasks::sleep(Duration::from_millis(40)).await;
        stream
            .write_all(body.as_bytes())
            .await
            .expect("write v5 body");
        let (status, text) = read_response(&mut stream).await;
        server.shutdown().await;
        assert_eq!(status, 200, "unexpected v5 status: {text}");
        let resp: serde_json::Value = serde_json::from_str(&text).expect("parse v5 JSON");
        assert_eq!(resp["result"]["status"], "VALID", "{resp}");
        assert_eq!(
            v5_raw_fast_path_hits() - v5_fast_before,
            1,
            "Amsterdam newPayloadV5 test must exercise the raw fast path, not fallback"
        );
        ctx.storage
            .wait_for_persistence_idle()
            .await
            .expect("wait for persist worker");
        assert_eq!(
            MetricCounts::snapshot().delta(before),
            full_execution_delta,
            "Amsterdam newPayloadV5 must increment every metric exactly once"
        );
        let sums_delta = MetricSums::snapshot().delta(sums_before);
        assert!(
            sums_delta.ingress_cold_0_5m_ms >= 35.0,
            "v5 ingress_to_response_ms ({:.2}ms) must include pre-body pause",
            sums_delta.ingress_cold_0_5m_ms
        );
        assert!(
            sums_delta.pre_enqueue_ms >= 35.0,
            "v5 pre_enqueue_ms ({:.2}ms) must include pre-body pause",
            sums_delta.pre_enqueue_ms
        );
    }

    // 8. Controlled non-zero executor queue wait (>= 40ms) AND controlled real persist
    // backlog (>= 1): hold block 1's real `flush_block_data` write commit in flight on the
    // persist worker while pausing `block_executor` for 40ms before block 2's dequeue
    // telemetry runs, proving both `newpayload_queue_wait_ms` and
    // `persist_backlog_at_block_start` observe real non-zero values end-to-end over HTTP.
    {
        let genesis_path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("load genesis");

        // Build two sequential Prague blocks in a scratch store so the test store starts
        // clean at genesis.
        let mut scratch_store =
            Store::new("telemetry-scratch-pair", EngineType::InMemory).expect("scratch store");
        scratch_store
            .add_initial_state(genesis.clone())
            .await
            .expect("scratch genesis");
        let scratch_bc = Blockchain::for_test_harness(scratch_store.clone());
        let genesis_header = scratch_store
            .get_block_header(0)
            .expect("read genesis")
            .expect("genesis header");
        let build_child = |parent: &ethrex_common::types::BlockHeader| {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: Default::default(),
                random: H256::zero(),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::zero()),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &scratch_store, Bytes::new()).expect("template");
            scratch_bc
                .build_payload(template)
                .expect("build payload")
                .payload
        };
        let block1 = build_child(&genesis_header);
        scratch_bc
            .add_block_pipeline(block1.clone(), None)
            .expect("import block1 in scratch");
        scratch_store
            .wait_for_persistence_idle()
            .await
            .expect("scratch persist idle");
        let block2 = build_child(&block1.header);

        let hold = Arc::new(Mutex::new(None));
        let backend = Arc::new(HeldWriteBackend {
            inner: ethrex_storage::backend::in_memory::InMemoryBackend::open()
                .expect("open in-memory backend"),
            hold: Arc::clone(&hold),
        });
        let mut store =
            Store::from_backend_for_test(backend, "telemetry-backlog-test").expect("held store");
        store.add_initial_state(genesis).await.expect("genesis");
        let (ctx, executor_gate) = default_context_with_gated_executor(store).await;
        let auth = jwt_auth_header_for(&ctx);

        // Arm both gates before block 1:
        // - `HeldWriteBatch::put_batch` holds block 1's persist write *before* applying it to
        //   the in-memory backend (leaving block 1's persist job in flight with `backlog == 1`
        //   after `apply_trie_phase1` installs block 1's state layer).
        // - `executor_gate` pauses `block_executor` *before* its next `blocking_recv()` right
        //   after block 1 finishes, so block 2 genuinely resides in `block_worker_channel` for
        //   40ms before dequeue.
        let (persist_entered_tx, persist_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (persist_release_tx, persist_release_rx) = std::sync::mpsc::sync_channel(1);
        *hold.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((persist_entered_tx, persist_release_rx));
        executor_gate.arm_pause_after_next_block();

        let resp1 = call_authrpc(&ctx, auth.clone(), new_payload_v4_body(&block1, 81)).await;
        assert_eq!(resp1["result"]["status"], "VALID", "{resp1}");
        persist_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("block1 persist job must pause before applying HEADERS write within 5s");
        executor_gate.wait_entered(Duration::from_secs(5)).await;
        assert_eq!(
            ctx.storage.persist_stats().backlog(),
            1,
            "block1 persist job must remain in flight with pending backend write"
        );

        let before = MetricCounts::snapshot();
        let sums_before = MetricSums::snapshot();

        // Send block 2 over HTTP while `block_executor` is paused *before* `blocking_recv()`.
        // Wait until `pre_enqueue` increments (+1), proving block 2 has been enqueued into
        // `block_worker_channel`, hold it in the channel for 40ms while block 1's persist
        // write is still pending, then release both.
        let ctx_b2 = RpcApiContext::clone(&ctx);
        let b2_body = new_payload_v4_body(&block2, 82);
        let b2_task =
            spawned_rt::tasks::spawn(async move { call_authrpc(&ctx_b2, auth, b2_body).await });
        spawned_rt::tasks::timeout(Duration::from_secs(5), async {
            while MetricCounts::snapshot().pre_enqueue == before.pre_enqueue {
                spawned_rt::tasks::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("block2 must be enqueued into block_worker_channel within 5s");
        spawned_rt::tasks::sleep(Duration::from_millis(40)).await;
        executor_gate.release();

        let resp2 = spawned_rt::tasks::timeout(Duration::from_secs(5), b2_task)
            .await
            .expect("block2 HTTP response within 5s")
            .expect("join block2 task");
        assert_eq!(resp2["result"]["status"], "VALID", "{resp2}");

        // Hold block 1's persist write for 40ms *after* block 2 has responded (and enqueued
        // its own persist job behind block 1) so block 2's measured `persist_queue_wait_ms`
        // has a deterministic >= 35ms lower bound, then arm a second write-gate for block 2 so
        // we can scrape block 1's completion separately from block 2's completion and verify
        // `persist_block_ms` and `persist_queue_wait_ms` are not swapped.
        assert_eq!(
            ctx.storage.persist_stats().backlog(),
            2,
            "block1 (in flight) + block2 (queued) must both be pending in persist worker"
        );
        spawned_rt::tasks::sleep(Duration::from_millis(40)).await;

        let (b2_persist_entered_tx, b2_persist_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (b2_persist_release_tx, b2_persist_release_rx) = std::sync::mpsc::sync_channel(1);
        *hold.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((b2_persist_entered_tx, b2_persist_release_rx));

        // Release block 1's held persist write and wait until block 2 reaches `put_batch`
        // (proving block 1 finished persisting while block 2 has not yet finished).
        let _ = persist_release_tx.send(());
        b2_persist_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("block2 persist job must enter HeldWriteBatch::put_batch after block1");

        let after_b1_counts = MetricCounts::snapshot();
        let after_b1_sums = MetricSums::snapshot();
        let b1_snap = ctx
            .storage
            .persist_stats()
            .try_snapshot()
            .expect("stable snapshot after block1 persist completion");
        let b1_persist_counts = after_b1_counts.delta(before);
        let b1_persist_sums = after_b1_sums.delta(sums_before);
        assert_eq!(
            b1_persist_counts, full_execution_delta,
            "after block1 finishes persisting (while block2 is gated), persist counts must be +1"
        );
        assert!(
            b1_persist_sums.persist_block_ms >= 70.0,
            "block1 persist_block_ms ({:.2}ms) must reflect its held write duration (>= 70ms)",
            b1_persist_sums.persist_block_ms
        );
        assert!(
            (b1_persist_sums.persist_block_ms - b1_snap.last_block_persist.as_secs_f64() * 1000.0)
                .abs()
                < 1.0,
            "block1 persist_block_ms ({:.2}ms) must match completed snapshot persist ({:.2}ms)",
            b1_persist_sums.persist_block_ms,
            b1_snap.last_block_persist.as_secs_f64() * 1000.0
        );
        assert!(
            (b1_persist_sums.persist_queue_wait_ms
                - b1_snap.last_block_queue_wait.as_secs_f64() * 1000.0)
                .abs()
                < 1.0,
            "block1 persist_queue_wait_ms ({:.2}ms) must match completed snapshot queue wait ({:.2}ms)",
            b1_persist_sums.persist_queue_wait_ms,
            b1_snap.last_block_queue_wait.as_secs_f64() * 1000.0
        );

        // Release block 2 immediately (near-zero service time, >= 40ms queue wait behind block 1).
        let _ = b2_persist_release_tx.send(());
        ctx.storage
            .wait_for_persistence_idle()
            .await
            .expect("wait for block1+block2 persist idle");

        let final_counts = MetricCounts::snapshot();
        let final_sums = MetricSums::snapshot();
        let b2_snap = ctx
            .storage
            .persist_stats()
            .try_snapshot()
            .expect("stable snapshot after block2 persist completion");
        let counts_delta = final_counts.delta(before);
        let expected_b2_delta = MetricCounts {
            persist_block: 2,
            persist_queue_wait: 2,
            ..full_execution_delta
        };
        assert_eq!(
            counts_delta, expected_b2_delta,
            "block2 must record exact counts (plus both block1+block2 persist completions)"
        );
        let b2_only_sums = final_sums.delta(after_b1_sums);
        assert!(
            b2_only_sums.persist_queue_wait_ms >= 35.0,
            "block2 persist_queue_wait_ms ({:.2}ms) must reflect waiting >= 40ms behind block1",
            b2_only_sums.persist_queue_wait_ms
        );
        assert!(
            (b2_only_sums.persist_queue_wait_ms
                - b2_snap.last_block_queue_wait.as_secs_f64() * 1000.0)
                .abs()
                < 1.0,
            "block2 persist_queue_wait_ms ({:.2}ms) must match completed snapshot queue wait ({:.2}ms)",
            b2_only_sums.persist_queue_wait_ms,
            b2_snap.last_block_queue_wait.as_secs_f64() * 1000.0
        );
        assert!(
            (b2_only_sums.persist_block_ms - b2_snap.last_block_persist.as_secs_f64() * 1000.0)
                .abs()
                < 1.0,
            "block2 persist_block_ms ({:.2}ms) must match completed snapshot persist ({:.2}ms)",
            b2_only_sums.persist_block_ms,
            b2_snap.last_block_persist.as_secs_f64() * 1000.0
        );
        let sums_delta = final_sums.delta(sums_before);
        assert!(
            sums_delta.queue_wait_ms >= 35.0,
            "controlled queue_wait_ms ({:.2}ms) must reflect the 40ms executor queue hold",
            sums_delta.queue_wait_ms
        );
        assert!(
            sums_delta.persist_backlog_sum >= 1.0,
            "controlled persist_backlog_at_block_start sum ({:.2}) must be >= 1 while block1 persists",
            sums_delta.persist_backlog_sum
        );
    }

    // 9. Exact restart-window label attribution through `handle_authrpc_request` at the
    // `cold_0_5m` / `warming_5_15m` / `warm_15m_plus` boundaries (`299s`, `300s`, `899s`, `900s`).
    {
        let (_, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let boot = ethrex_metrics::init_boot_instant();
        let req_body = r#"{"jsonrpc":"2.0","id":90,"method":"engine_newPayloadV3","params":[]}"#;

        let cases = [
            (
                boot + Duration::from_secs(ethrex_metrics::RESTART_WINDOW_COLD_MAX_SECS - 1),
                (1, 0, 0),
                "299s -> cold_0_5m",
            ),
            (
                boot + Duration::from_secs(ethrex_metrics::RESTART_WINDOW_COLD_MAX_SECS),
                (0, 1, 0),
                "300s -> warming_5_15m",
            ),
            (
                boot + Duration::from_secs(ethrex_metrics::RESTART_WINDOW_WARMING_MAX_SECS - 1),
                (0, 1, 0),
                "899s -> warming_5_15m",
            ),
            (
                boot + Duration::from_secs(ethrex_metrics::RESTART_WINDOW_WARMING_MAX_SECS),
                (0, 0, 1),
                "900s -> warm_15m_plus",
            ),
        ];

        for (ingress_at, (cold, warming, warm), label) in cases {
            let before = MetricCounts::snapshot();
            let resp = call_authrpc_with_ingress_at(&ctx, req_body.to_string(), ingress_at).await;
            assert!(resp["error"].is_object(), "{label}: {resp}");
            let expected = MetricCounts {
                ingress_cold_0_5m: cold,
                ingress_warming_5_15m: warming,
                ingress_warm_15m_plus: warm,
                ..ingress_only_delta
            };
            assert_eq!(
                MetricCounts::snapshot().delta(before),
                expected,
                "restart-window boundary attribution failed for {label}"
            );
        }
    }
}
