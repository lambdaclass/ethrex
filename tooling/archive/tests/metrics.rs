//! The archive's Prometheus metrics: after blocks are committed into an archive, read back
//! at past blocks (flat values and proofs) and the archive sampled, the default registry,
//! the one the node's metrics endpoint serves, holds every `ethrex_archive_*` family with
//! the values the archive's activity implies.
//!
//! Its own test binary: the metrics live in the process-wide default registry.

mod common;

use bytes::Bytes;
use common::{Tracked, add_synthetic_block, load_genesis, make_canonical, snapshot};
use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{AccountInfo, AccountUpdate, BlockHeader, Code},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{ArchiveBackend, DB_COMMIT_THRESHOLD, EngineType, Store, StoreConfig};
use prometheus::proto::MetricFamily;
use std::sync::Arc;

/// The archive's block cache, a size no RocksDB default has, so the capacity gauge shows
/// it reads the cache the archive's column families share.
const ARCHIVE_CACHE: usize = 48 * 1024 * 1024;
/// Blocks past the commit threshold, so the forkchoice flush commits some into the archive.
const HEAD: u64 = DB_COMMIT_THRESHOLD as u64 + 12;

/// EOA whose balance and nonce change in every block.
const A: Address = H160([0xa1; 20]);
/// Contract created at block 1 whose slot 1 every block rewrites.
const C: Address = H160([0xc3; 20]);

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn updates_for(n: u64) -> Vec<AccountUpdate> {
    let a = AccountUpdate {
        info: Some(AccountInfo {
            code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            balance: U256::from(n * 1_000),
            nonce: n,
        }),
        ..AccountUpdate::new(A)
    };
    let mut c = AccountUpdate::new(C);
    if n == 1 {
        // PUSH1 1, PUSH1 0, SSTORE, STOP
        let code = Code::from_bytecode(
            Bytes::from(vec![0x60, 0x01, 0x60, 0x00, 0x55, 0x00]),
            &NativeCrypto,
        );
        c.info = Some(AccountInfo {
            code_hash: code.hash,
            balance: U256::zero(),
            nonce: 1,
        });
        c.code = Some(code);
    }
    c.added_storage.insert(slot(1), U256::from(n));
    vec![a, c]
}

/// The families of the default registry whose names start with `ethrex_archive_`.
fn archive_families() -> Vec<MetricFamily> {
    prometheus::gather()
        .into_iter()
        .filter(|family| family.name().starts_with("ethrex_archive_"))
        .collect()
}

fn family<'a>(families: &'a [MetricFamily], name: &str) -> &'a MetricFamily {
    families
        .iter()
        .find(|family| family.name() == name)
        .unwrap_or_else(|| panic!("{name} is not registered"))
}

/// The value of the gauge or counter `name`, the series labelled `label` when given.
fn value(families: &[MetricFamily], name: &str, label: Option<(&str, &str)>) -> f64 {
    let metric = family(families, name)
        .get_metric()
        .iter()
        .find(|metric| {
            label.is_none_or(|(key, value)| {
                metric
                    .get_label()
                    .iter()
                    .any(|pair| pair.name() == key && pair.value() == value)
            })
        })
        .unwrap_or_else(|| panic!("{name} has no series {label:?}"));
    if metric.get_gauge().is_some() {
        metric.get_gauge().value()
    } else {
        metric.get_counter().value()
    }
}

/// How many observations the histogram `name` holds, in the series labelled `label` when
/// given.
fn observations(families: &[MetricFamily], name: &str, label: Option<(&str, &str)>) -> u64 {
    family(families, name)
        .get_metric()
        .iter()
        .find(|metric| {
            label.is_none_or(|(key, value)| {
                metric
                    .get_label()
                    .iter()
                    .any(|pair| pair.name() == key && pair.value() == value)
            })
        })
        .unwrap_or_else(|| panic!("{name} has no series {label:?}"))
        .get_histogram()
        .get_sample_count()
}

#[tokio::test(flavor = "multi_thread")]
async fn archive_activity_shows_in_the_default_registry() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = Arc::new(
        RocksDbArchiveStore::open_with_cache(
            dir.path().join("archive"),
            ArchiveMode::Full,
            ARCHIVE_CACHE,
        )
        .expect("open archive"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
    };
    let mut store = Store::new_with_config(dir.path().join("db"), EngineType::RocksDB, config)
        .expect("open main store");
    store
        .add_initial_state(load_genesis())
        .await
        .expect("add genesis state");
    common::wait_for_flat_key_values(&store).await;

    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis stored");
    let mut headers: Vec<BlockHeader> = Vec::new();
    for n in 1..=HEAD {
        let parent = headers.last().unwrap_or(&genesis).clone();
        headers.push(add_synthetic_block(&store, &parent, &updates_for(n)));
    }
    make_canonical(&store, &headers).await;
    let edge = store
        .disk_edge_block()
        .expect("read disk edge")
        .expect("state committed");
    assert!(edge >= 2, "the flush archived blocks 1..={edge}");

    // Read every archived block below the edge back: flat values, then proofs, which walk
    // the historical tries.
    let tracked = Tracked {
        accounts: vec![A, C],
        slots: vec![(C, slot(1))],
    };
    for header in &headers[..(edge - 1) as usize] {
        let view = store
            .state_view_at(header.number, header.state_root)
            .expect("open view")
            .expect("archived block readable");
        assert!(view.is_historical(), "block {} is archived", header.number);
        let read = snapshot(&view, &tracked);
        assert_eq!(read.slots[0], Some(U256::from(header.number)));
        store
            .get_account_proof_at(header.number, header.state_root, C, &[slot(1)])
            .await
            .expect("historical proof")
            .expect("full mode proves archived blocks");
    }

    // Memtables hold the history until a flush; the size gauges read SST files.
    archive.flush_and_compact().expect("flush and compact");
    archive.record_db_metrics().expect("record archive metrics");
    let families = archive_families();

    // Coverage and mode.
    assert_eq!(
        value(&families, "ethrex_archive_info", Some(("mode", "full"))),
        1.0
    );
    assert_eq!(value(&families, "ethrex_archive_lowest_block", None), 0.0);
    assert_eq!(
        value(&families, "ethrex_archive_highest_block", None),
        edge as f64
    );
    assert_eq!(
        value(&families, "ethrex_archive_span_blocks", None),
        (edge + 1) as f64
    );

    // Size by column family and database-wide.
    for cf in [
        "account_flat_history",
        "storage_flat_history",
        "account_trie_history",
        "storage_trie_history",
        "block_reverse_index",
    ] {
        let label = Some(("cf", cf));
        assert!(
            value(&families, "ethrex_archive_cf_size_bytes", label) > 0.0,
            "{cf}"
        );
        assert!(
            value(&families, "ethrex_archive_cf_total_sst_bytes", label) > 0.0,
            "{cf}"
        );
        assert!(
            value(&families, "ethrex_archive_cf_num_keys", label) > 0.0,
            "{cf}"
        );
        assert!(
            value(&families, "ethrex_archive_cf_num_files", label) > 0.0,
            "{cf}"
        );
        // Present for every column family, whatever their values right after a compaction.
        value(&families, "ethrex_archive_cf_live_data_bytes", label);
        value(
            &families,
            "ethrex_archive_cf_pending_compaction_bytes",
            label,
        );
        value(&families, "ethrex_archive_cf_memtable_bytes", label);
    }
    assert!(value(&families, "ethrex_archive_total_live_sst_bytes", None) > 0.0);
    value(&families, "ethrex_archive_total_memtable_bytes", None);
    value(&families, "ethrex_archive_running_compactions", None);
    assert_eq!(
        value(&families, "ethrex_archive_block_cache_capacity_bytes", None),
        ARCHIVE_CACHE as f64,
        "the capacity of the cache the archive's column families share"
    );
    assert!(value(&families, "ethrex_archive_block_cache_usage_bytes", None) > 0.0);
    value(&families, "ethrex_archive_block_cache_pinned_bytes", None);

    // Writes.
    assert!(value(&families, "ethrex_archive_commits_total", None) >= 1.0);
    assert!(
        value(&families, "ethrex_archive_committed_layers_total", None) >= edge as f64,
        "every block up to the edge archived"
    );
    for cf in [
        "account_flat_history",
        "storage_flat_history",
        "account_trie_history",
        "storage_trie_history",
    ] {
        assert!(
            value(
                &families,
                "ethrex_archive_committed_entries_total",
                Some(("cf", cf))
            ) > 0.0,
            "{cf}"
        );
    }
    assert!(observations(&families, "ethrex_archive_commit_duration_seconds", None) >= 1);
    assert_eq!(
        value(&families, "ethrex_archive_reorg_truncations_total", None),
        0.0
    );

    // Historical reads, every kind.
    for kind in ["account", "storage", "account_trie", "storage_trie"] {
        let label = Some(("kind", kind));
        assert!(
            value(&families, "ethrex_archive_reads_total", label) > 0.0,
            "{kind}"
        );
        assert!(
            observations(&families, "ethrex_archive_read_duration_seconds", label) > 0,
            "{kind}"
        );
    }

    // A rollback to a database whose committed state ends one block lower (the last main
    // commit never landed) removes the edge block: one truncation, and a lower highest block
    // once sampled again.
    archive
        .reconcile_to(edge - 1, None)
        .expect("roll back the edge block");
    archive.record_db_metrics().expect("record archive metrics");
    let families = archive_families();
    assert_eq!(
        value(&families, "ethrex_archive_reorg_truncations_total", None),
        1.0
    );
    assert_eq!(
        value(&families, "ethrex_archive_highest_block", None),
        (edge - 1) as f64
    );
}
