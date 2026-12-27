//! Dedicated fresh-process `io_uring` positive & ring-bound test for persistent
//! `read-ahead` (2) and `warm-rewarm` (up to 3) Rayon worker pools registered via
//! [`ethrex_storage::read_batches_on_this_thread`].
//!
//! Because Cargo compiles each integration test into its own process, `io_uring_rings()` starts
//! with at most RocksDB's single start-up probe ring (`<= 1`). Each worker issues a cold 2-key
//! `multi_get_pinned_with` (`2 == batched_reads::POINT_READ_KEYS`) backed by distinct
//! incompressible 24 KiB SST data blocks:
//! - Registered `read-ahead` and `warm-rewarm` workers take `BatchedReadRoute::Inline` and run
//!   RocksDB `batched_multi_get_cf_opt` (`MultiRead`), opening bounded per-worker `io_uring`
//!   rings (`<= 2 + 3 = 5`).
//! - Unregistered short-lived callers issuing cold 2-key reads take `BatchedReadRoute::PointReads`
//!   and open zero additional rings.
#![cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ethrex_storage::api::StorageBackend;
use ethrex_storage::api::tables::STORAGE_FLATKEYVALUE;
use ethrex_storage::backend::rocksdb::RocksDBBackend;
use ethrex_storage::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES;

fn io_uring_rings() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|fd| {
            std::fs::read_link(fd.path())
                .is_ok_and(|target| target.as_os_str() == "anon_inode:[io_uring]")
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

/// Persistent `read-ahead` (2) and `warm-rewarm` (3) workers registered via
/// `read_batches_on_this_thread` SHALL open real worker `io_uring` rings on cold 2-key batched
/// reads (`after > before`), stay within `<= 5` worker rings, and unregistered short-lived
/// 2-key callers SHALL open zero additional rings.
#[test]
fn persistent_read_ahead_and_warm_rewarm_workers_open_bounded_io_uring_rings() {
    const READ_AHEAD_WORKERS: usize = 2;
    const WARM_REWARM_WORKERS: usize = 3;
    const PERSISTENT_WORKERS: usize = READ_AHEAD_WORKERS + WARM_REWARM_WORKERS;
    const UNREGISTERED_CALLERS: usize = 16;
    const KEYS_PER_WORKER: usize = 2;
    const COLD_BLOCK_VALUE_BYTES: usize = 24 * 1024;

    let total_batches = PERSISTENT_WORKERS + UNREGISTERED_CALLERS;
    let dir = tempfile::tempdir().unwrap();
    let expected: Vec<Vec<Vec<u8>>> = (0..total_batches)
        .map(|batch| {
            (0..KEYS_PER_WORKER)
                .map(|k| {
                    let seed = (batch * KEYS_PER_WORKER + k + 1) as u64;
                    incompressible_value(seed, COLD_BLOCK_VALUE_BYTES)
                })
                .collect()
        })
        .collect();

    {
        let backend = RocksDBBackend::open(dir.path(), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap();
        let mut tx = backend.begin_write().unwrap();
        for (batch, vals) in expected.iter().enumerate() {
            for (k, val) in vals.iter().enumerate() {
                let key = ((batch * KEYS_PER_WORKER + k) as u64).to_be_bytes();
                tx.put(STORAGE_FLATKEYVALUE, &key, val).unwrap();
            }
        }
        tx.commit().unwrap();
        backend.flush().unwrap();
    }

    // Reopen with a cold block cache before counting baseline rings.
    // Like `rocksdb_io_uring_start_up.rs`, this positive control requires an io_uring-capable
    // runner (`before == 1` for RocksDB's start-up probe ring); the blocked-seccomp synchronous
    // `pread` fallback is exercised separately in `backend::rocksdb::tests`.
    let backend =
        Arc::new(RocksDBBackend::open(dir.path(), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap());
    let before = io_uring_rings();
    assert_eq!(
        before, 1,
        "expected RocksDB's single start-up probe io_uring ring on an io_uring-capable runner, found {before}"
    );

    let registered_count = Arc::new(AtomicUsize::new(0));
    let reg_ra = Arc::clone(&registered_count);
    let read_ahead_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(READ_AHEAD_WORKERS)
        .thread_name(|i| format!("read-ahead-{i}"))
        .start_handler(move |_| {
            assert!(
                ethrex_storage::read_batches_on_this_thread(),
                "read-ahead worker failed to claim inline batched-read registration slot"
            );
            reg_ra.fetch_add(1, Ordering::AcqRel);
        })
        .build()
        .unwrap();

    let reg_rw = Arc::clone(&registered_count);
    let warm_rewarm_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(WARM_REWARM_WORKERS)
        .thread_name(|i| format!("warm-rewarm-{i}"))
        .start_handler(move |_| {
            assert!(
                ethrex_storage::read_batches_on_this_thread(),
                "warm-rewarm worker failed to claim inline batched-read registration slot"
            );
            reg_rw.fetch_add(1, Ordering::AcqRel);
        })
        .build()
        .unwrap();

    let verify_batch = |backend: &RocksDBBackend, batch: usize| {
        let keys: Vec<[u8; 8]> = (0..KEYS_PER_WORKER)
            .map(|k| ((batch * KEYS_PER_WORKER + k) as u64).to_be_bytes())
            .collect();
        let key_refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
        let mut seen = vec![false; KEYS_PER_WORKER];
        backend.begin_read().unwrap().multi_get_pinned_with(
            STORAGE_FLATKEYVALUE,
            &key_refs,
            &mut |idx, res| {
                assert!(!std::mem::replace(&mut seen[idx], true));
                let val = res
                    .expect("batched read failed")
                    .expect("expected key missing");
                assert_eq!(val, expected[batch][idx].as_slice());
            },
        );
        assert!(seen.into_iter().all(|s| s));
    };

    read_ahead_pool.broadcast(|ctx| {
        verify_batch(&backend, ctx.index());
    });
    let after_read_ahead = io_uring_rings();
    assert!(
        after_read_ahead > before,
        "cold 2-key batched reads on registered read-ahead workers opened no io_uring rings \
         (before={before}, after_read_ahead={after_read_ahead})"
    );
    let opened_read_ahead = after_read_ahead - before;
    assert!(
        opened_read_ahead <= READ_AHEAD_WORKERS,
        "{opened_read_ahead} rings opened for {READ_AHEAD_WORKERS} read-ahead workers"
    );

    warm_rewarm_pool.broadcast(|ctx| {
        verify_batch(&backend, READ_AHEAD_WORKERS + ctx.index());
    });
    let after_persistent = io_uring_rings();
    assert!(
        after_persistent > after_read_ahead,
        "cold 2-key batched reads on registered warm-rewarm workers opened no io_uring rings \
         (after_read_ahead={after_read_ahead}, after_persistent={after_persistent})"
    );
    let opened_warm_rewarm = after_persistent - after_read_ahead;
    assert!(
        opened_warm_rewarm <= WARM_REWARM_WORKERS,
        "{opened_warm_rewarm} rings opened for {WARM_REWARM_WORKERS} warm-rewarm workers"
    );

    assert_eq!(
        registered_count.load(Ordering::Acquire),
        PERSISTENT_WORKERS,
        "every persistent read-ahead and warm-rewarm worker must run start_handler"
    );
    let opened = after_persistent - before;
    assert!(
        opened <= PERSISTENT_WORKERS,
        "{opened} rings opened for {PERSISTENT_WORKERS} persistent workers"
    );

    // Negative control: unregistered short-lived callers issuing cold 2-key reads take
    // `PointReads` and MUST NOT open any additional io_uring rings.
    for caller in 0..UNREGISTERED_CALLERS {
        let batch = PERSISTENT_WORKERS + caller;
        std::thread::scope(|scope| {
            scope
                .spawn(|| verify_batch(&backend, batch))
                .join()
                .unwrap();
        });
    }
    assert_eq!(
        io_uring_rings(),
        after_persistent,
        "unregistered short-lived 2-key callers opened unexpected io_uring rings"
    );
}
