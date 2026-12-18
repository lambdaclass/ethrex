//! Dedicated fresh-process `io_uring` positive control for trie-node warming.
//!
//! Because Cargo compiles each integration test into its own process, `io_uring_rings()` starts
//! with at most RocksDB's single start-up probe ring (`<= 1`) before `Store::prefetch_trie_nodes`
//! runs. Each caller probes `2` keys (`<= batched_reads::POINT_READ_KEYS`) backed by distinct,
//! incompressible 24 KiB values so each key sits in its own cold SST data block:
//! - Registered `shard-read` workers take `BatchedReadRoute::Inline` and run RocksDB
//!   `batched_multi_get_cf_opt` (`MultiRead`), opening real worker `io_uring` rings on the shared
//!   `shard-read` pool.
//! - If `shard-read` worker registration were broken (or warming regressed to point reads), 2-key
//!   batches would take `BatchedReadRoute::PointReads` instead of forwarding to the separate
//!   `rocksdb-read` pool, opening zero rings and failing the `after > before` positive control.
#![cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::time::Duration;

use ethrex_common::Address;
use ethrex_storage::api::StorageBackend;
use ethrex_storage::api::tables::ACCOUNT_TRIE_NODES;
use ethrex_storage::backend::rocksdb::RocksDBBackend;
use ethrex_storage::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES;
use ethrex_storage::{EngineType, Store, hash_address};
use ethrex_trie::Nibbles;

fn io_uring_rings() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|fd| {
            std::fs::read_link(fd.path())
                .is_ok_and(|target| target.to_string_lossy().contains("io_uring"))
        })
        .count()
}

/// Generates a deterministic incompressible payload larger than RocksDB's 16 KiB SST data block
/// size so each key occupies its own cold SST block and callers never share cached blocks.
fn incompressible_value(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa076_1d64_78bd_642f;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        let take = (len - out.len()).min(bytes.len());
        out.extend_from_slice(&bytes[..take]);
    }
    out
}

/// Cold 2-key trie-node warming across many short-lived callers SHALL open at least one worker
/// `io_uring` ring in a fresh process (proving both live RocksDB registration on `shard-read`
/// workers and batched `io_uring` execution) and SHALL NOT open more rings than the configured
/// `shard-read` worker ceiling.
#[test]
fn trie_warming_opens_bounded_worker_io_uring_rings_in_fresh_process() {
    const TRIE_CALLERS: usize = 64;
    // `2 == batched_reads::POINT_READ_KEYS`: registered `shard-read` workers run this inline via
    // batched MultiGet (`MultiRead` -> `io_uring`), whereas unregistered threads fall back to
    // point reads (never forwarding to the separate `rocksdb-read` pool).
    const TRIE_KEYS_PER_CALLER: usize = 2;
    const COLD_BLOCK_VALUE_BYTES: usize = 24 * 1024;
    const SUBMITTER_TIMEOUT: Duration = Duration::from_secs(10);

    let dir = tempfile::tempdir().unwrap();
    // Initialize store schema/CFs first, then populate distinct cold SST blocks per key.
    {
        let store = Store::new(dir.path(), EngineType::RocksDB).unwrap();
        drop(store);
    }

    let mut seen_prefixes: HashSet<Vec<u8>> = HashSet::new();
    let mut callers: Vec<Vec<Address>> = Vec::with_capacity(TRIE_CALLERS);
    let mut next_id = 1u64;
    let mut value_seed = 1u64;
    {
        let backend = RocksDBBackend::open(dir.path(), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap();
        let mut tx = backend.begin_write().unwrap();
        for _ in 0..TRIE_CALLERS {
            let mut batch = Vec::with_capacity(TRIE_KEYS_PER_CALLER);
            while batch.len() < TRIE_KEYS_PER_CALLER {
                let addr = Address::from_low_u64_be(next_id);
                next_id += 1;
                let hashed = hash_address(&addr);
                let key = Nibbles::from_bytes(&hashed).slice(0, 8).into_vec();
                if seen_prefixes.insert(key.clone()) {
                    let value = incompressible_value(value_seed, COLD_BLOCK_VALUE_BYTES);
                    value_seed += 1;
                    tx.put(ACCOUNT_TRIE_NODES, &key, &value).unwrap();
                    batch.push(addr);
                }
            }
            callers.push(batch);
        }
        tx.commit().unwrap();
        backend.flush().unwrap();
    }

    // Reopen with a cold block cache before counting baseline rings.
    let store = Store::new(dir.path(), EngineType::RocksDB).unwrap();
    let before = io_uring_rings();
    assert!(
        before <= 1,
        "expected fresh process with at most RocksDB's startup probe ring, found {before}"
    );

    for batch in callers {
        let store = store.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = store.prefetch_trie_nodes(&[], &batch, 8);
            let _ = tx.send(res);
        });
        let hits = rx
            .recv_timeout(SUBMITTER_TIMEOUT)
            .expect("trie-warming submitter hung (lost wakeup or missing shard completion)")
            .expect("prefetch_trie_nodes failed");
        assert_eq!(hits, TRIE_KEYS_PER_CALLER);
        handle.join().expect("submitter thread panicked");
    }

    let after = io_uring_rings();
    assert!(
        after > before,
        "cold 2-key trie warming opened no worker io_uring rings (before={before}, after={after}); expected registered shard-read batched MultiGet to use io_uring"
    );
    let fast_cpus = ethrex_common::utils::effective_fast_cpus();
    let max_workers = if fast_cpus <= 6 {
        fast_cpus.saturating_add(4).clamp(6, 10)
    } else {
        fast_cpus.saturating_mul(3).clamp(16, 32)
    };
    let opened = after - before;
    assert!(
        opened <= max_workers,
        "{opened} new rings opened by {TRIE_CALLERS} short-lived trie-warm submitters (limit {max_workers})"
    );
}
