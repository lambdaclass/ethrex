//! RocksDB's default file system checks at start-up whether `io_uring` works by creating a
//! ring, and frees it without tearing it down, so every process that opens a RocksDB database
//! under `rocksdb-io-uring` holds one ring it never uses. This runs in a process of its own, so
//! it can see that ring appear.
#![cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
#![allow(clippy::unwrap_used)]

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
                .is_ok_and(|target| target.to_string_lossy().contains("io_uring"))
        })
        .count()
}

fn open_write_and_read(dir: &std::path::Path) {
    let backend = RocksDBBackend::open(dir, MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap();
    let mut tx = backend.begin_write().unwrap();
    for key in 0u64..64 {
        tx.put(STORAGE_FLATKEYVALUE, &key.to_be_bytes(), &[7; 64])
            .unwrap();
    }
    tx.commit().unwrap();
    backend.flush().unwrap();
    let read = backend.begin_read().unwrap();
    for key in 0u64..64 {
        assert!(
            read.get(STORAGE_FLATKEYVALUE, &key.to_be_bytes())
                .unwrap()
                .is_some()
        );
    }
}

/// Opening RocksDB databases SHALL leave exactly one `io_uring` ring open in the process,
/// however many databases are opened and on however many threads. Fails when the kernel
/// refuses `io_uring`, since then no ring appears at all.
#[test]
fn rocksdb_start_up_leaves_one_io_uring_ring_per_process() {
    let before = io_uring_rings();
    let dir = tempfile::tempdir().unwrap();
    open_write_and_read(dir.path());
    assert_eq!(
        io_uring_rings(),
        before + 1,
        "opening the first database left no start-up ring: io_uring is unavailable"
    );

    for _ in 0..16 {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| open_write_and_read(dir.path()));
        });
    }
    assert_eq!(io_uring_rings(), before + 1);
}
