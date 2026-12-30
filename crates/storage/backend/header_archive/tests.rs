//! An archived history answers like the maps it was filled from, whatever happens to it later.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use ethrex_common::{Address, Bloom, H256, types::BlockHeader};
use ethrex_rlp::encode::RLPEncode;

use crate::api::tables::{BLOCK_NUMBERS, CANONICAL_BLOCK_HASHES, HEADERS};
use crate::api::{StorageBackend, StorageReadView};
use crate::backend::pure_rust_history::{
    CHAIN_HISTORY_SUBDIR, EthrexDbChainHistory, HistorySnapshot, scrub_pure_rust_history,
};
use crate::backend::pure_rust_index::MAX_OPEN_ARCHIVES;

type Rows = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Default)]
struct Model(BTreeMap<&'static str, Rows>);

impl Model {
    fn put(&mut self, db: &EthrexDbChainHistory, rows: Vec<(&'static str, Vec<u8>, Vec<u8>)>) {
        let mut tx = db.begin_write().unwrap();
        for (table, key, value) in rows {
            tx.put(table, &key, &value).unwrap();
            self.0.entry(table).or_default().insert(key, value);
        }
        tx.commit().unwrap();
    }

    fn delete(&mut self, db: &EthrexDbChainHistory, table: &'static str, key: &[u8]) {
        let mut tx = db.begin_write().unwrap();
        tx.delete(table, key).unwrap();
        tx.commit().unwrap();
        assert!(self.0.get_mut(table).unwrap().remove(key).is_some());
    }

    fn check(&self, view: &dyn StorageReadView, context: &str) {
        for (table, rows) in &self.0 {
            for (key, value) in rows {
                assert_eq!(
                    view.get(table, key).unwrap().as_ref(),
                    Some(value),
                    "{context}"
                );
            }
            let mut absent = rows.keys().next().unwrap().clone();
            *absent.last_mut().unwrap() ^= 0x55;
            for key in [&absent[..], &absent[1..], b"", b"\xa0", b"\xff"] {
                assert_eq!(view.get(table, key).unwrap(), rows.get(key).cloned());
            }
            let scan = |from: &[u8]| -> Vec<(Vec<u8>, Vec<u8>)> {
                let rows = view.prefix_iterator(table, from).unwrap();
                rows.map(|row| row.map(|(k, v)| (k.to_vec(), v.to_vec())).unwrap())
                    .collect()
            };
            let all: Vec<_> = rows.clone().into_iter().collect();
            assert!(scan(b"") == all, "{context}: {table} from the start");
            let middle = &all[all.len() / 2].0;
            let first = view.prefix_iterator(table, middle).unwrap().next();
            assert_eq!(first.unwrap().unwrap().0.to_vec(), *middle, "{context}");
            assert_eq!(view.first_key(table).unwrap().as_ref(), rows.keys().next());
            assert_eq!(view.last_key(table).unwrap().as_ref(), rows.keys().last());
        }
    }
}

fn open(dir: &Path) -> EthrexDbChainHistory {
    EthrexDbChainHistory::open_with_sst_tuning_for_test(dir, 1 << 20, 64 * 1024, 64, 16 * 1024)
        .unwrap()
}

fn header(number: u64, parent_hash: H256, salt: u64) -> BlockHeader {
    let mut bloom = [0; 256];
    for at in 0..number % 7 * 40 {
        bloom[(at * 31 + number) as usize % 256] = (at + salt) as u8;
    }
    BlockHeader {
        number,
        parent_hash,
        timestamp: 1_600_000_000 + number * 12 + salt,
        coinbase: Address::from_low_u64_be(number % 5),
        extra_data: Bytes::from(vec![b'x'; number as usize % 33]),
        logs_bloom: Bloom::from(bloom),
        state_root: H256::from_low_u64_be(number + salt),
        gas_used: number * 1000,
        base_fee_per_gas: (number % 3 > 0).then_some(number),
        ..Default::default()
    }
}

fn header_rows(header: &BlockHeader) -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let hash = header
        .compute_block_hash(&ethrex_crypto::NativeCrypto)
        .encode_to_vec();
    vec![
        (HEADERS, hash.clone(), header.encode_to_vec()),
        (BLOCK_NUMBERS, hash, header.number.to_le_bytes().to_vec()),
    ]
}

/// A chain with a few side blocks. They keep the segment files alive that they are in.
fn fill(db: &EthrexDbChainHistory, model: &mut Model, numbers: std::ops::Range<u64>) -> Vec<H256> {
    let mut parent = H256::repeat_byte(9);
    let mut chain = Vec::new();
    for number in numbers {
        let block = header(number, parent, 0);
        let mut rows = header_rows(&block);
        parent = block.compute_block_hash(&ethrex_crypto::NativeCrypto);
        chain.push(parent);
        rows.push((
            CANONICAL_BLOCK_HASHES,
            number.to_le_bytes().to_vec(),
            parent.encode_to_vec(),
        ));
        if number % 1_000 < 100 && number % 50 == 0 {
            rows.extend(header_rows(&header(number, parent, 1)));
        }
        model.put(db, rows);
    }
    chain
}

fn archives(dir: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(dir.join(CHAIN_HISTORY_SUBDIR)).unwrap();
    let mut found: Vec<_> = files
        .map(|file| file.unwrap().path())
        .filter(|path| {
            let bytes = std::fs::read(path).unwrap();
            bytes.len() > 80 && bytes[bytes.len() - 80..].starts_with(b"EDBA")
        })
        .collect();
    found.sort();
    found
}

fn chain_history_bytes(dir: &Path) -> u64 {
    let files = std::fs::read_dir(dir.join(CHAIN_HISTORY_SUBDIR)).unwrap();
    files
        .map(|file| file.unwrap().metadata().unwrap().len())
        .sum()
}

#[test]
fn an_archive_answers_like_the_tables_and_newer_rows_hide_it() {
    // Numbers that cross a boundary of their two lowest bytes, too.
    for first in [0, 65_000] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        let mut model = Model::default();
        let chain = fill(&db, &mut model, first..first + 1_000);
        let number = |at: u64| (first + at).to_le_bytes();
        assert_eq!(db.archive_headers(first).unwrap(), 0);
        db.flush().unwrap();
        let before = chain_history_bytes(dir.path());

        let old_view = db.begin_read().unwrap();
        assert_eq!(db.archive_headers(first + 900).unwrap(), 900);
        model.check(old_view.as_ref(), "a view from before");
        drop(old_view);
        model.check(db.begin_read().unwrap().as_ref(), "archived");
        db.flush().unwrap();
        assert_eq!(archives(dir.path()).len(), 1);
        assert!(chain_history_bytes(dir.path()) < before * 8 / 10);
        db.scrub_history_records().unwrap();

        // A reorganisation, a rewind and a removed header, in memory, in a run and merged.
        let side = header(first + 100, chain[100], 1);
        let side = side.compute_block_hash(&ethrex_crypto::NativeCrypto);
        model.put(
            &db,
            vec![(
                CANONICAL_BLOCK_HASHES,
                number(100).to_vec(),
                side.encode_to_vec(),
            )],
        );
        model.delete(&db, CANONICAL_BLOCK_HASHES, &number(899));
        model.delete(&db, HEADERS, &chain[7].encode_to_vec());
        model.check(db.begin_read().unwrap().as_ref(), "changed");
        fill(&db, &mut model, first + 2_000..first + 2_600);
        model.check(db.begin_read().unwrap().as_ref(), "changed and merged");
        drop(db);
        db = open(dir.path());
        model.check(db.begin_read().unwrap().as_ref(), "opened again");

        // The second one starts after the gap.
        assert_eq!(db.archive_headers(first + 2_550).unwrap(), 550);
        db.flush().unwrap();
        assert_eq!(archives(dir.path()).len(), 2);
        assert_eq!(db.archive_headers(first + 2_550).unwrap(), 0);
        model.check(db.begin_read().unwrap().as_ref(), "two archives");

        let copy = tempfile::tempdir().unwrap();
        let copy = copy.path().join("copy");
        db.create_checkpoint(&copy).unwrap();
        drop(db);
        scrub_pure_rust_history(dir.path()).unwrap().unwrap();
        for dir in [dir.path(), &copy] {
            let snapshot = HistorySnapshot::open(dir).unwrap();
            model.check(snapshot.begin_read().unwrap().as_ref(), "read only");
            model.check(open(dir).begin_read().unwrap().as_ref(), "opened");
        }
    }
}

#[test]
fn blocks_without_all_their_rows_stay_where_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let chain = fill(&db, &mut model, 0..600);
    model.delete(&db, HEADERS, &chain[200].encode_to_vec());
    model.delete(&db, BLOCK_NUMBERS, &chain[300].encode_to_vec());
    assert_eq!(db.archive_headers(500).unwrap(), 199);
    model.check(db.begin_read().unwrap().as_ref(), "after the gaps");

    // Long headers stay in the table, and a chain from a high block takes no more memory.
    let far = 1 << 40;
    fill(&db, &mut model, far..far + 300);
    let long = BlockHeader {
        extra_data: Bytes::from(vec![7; 5_000]),
        ..header(far + 300, H256::zero(), 0)
    };
    let hash = long.compute_block_hash(&ethrex_crypto::NativeCrypto);
    let mut rows = header_rows(&long);
    let number = long.number.to_le_bytes().to_vec();
    rows.push((CANONICAL_BLOCK_HASHES, number, hash.encode_to_vec()));
    model.put(&db, rows);
    assert_eq!(db.archive_headers(far + 301).unwrap(), 0);
    assert_eq!(db.archive_headers(far + 300).unwrap(), 300);
    model.check(db.begin_read().unwrap().as_ref(), "far up");

    // Deleted ranges stay deleted. Nothing more is archived then, which is not an error.
    fill(&db, &mut model, far + 1_000..far + 1_300);
    let from = 210u64.to_le_bytes();
    let to = 215u64.to_le_bytes();
    let mut tx = db.begin_write().unwrap();
    tx.delete_range(CANONICAL_BLOCK_HASHES, &from, &to).unwrap();
    tx.commit().unwrap();
    let hashes = model.0.get_mut(CANONICAL_BLOCK_HASHES).unwrap();
    hashes.retain(|key, _| *key < from.to_vec() || *key >= to.to_vec());
    assert_eq!(db.archive_headers(far + 1_300).unwrap(), 0);
    model.check(db.begin_read().unwrap().as_ref(), "a deleted range");
    db.clear_table(HEADERS).unwrap();
    model.0.remove(HEADERS);
    assert_eq!(db.begin_read().unwrap().first_key(HEADERS).unwrap(), None);
    model.check(db.begin_read().unwrap().as_ref(), "one table cleared");
}

/// Files with a valid checksum everywhere, but with buckets that no writer makes.
#[test]
fn oversized_buckets_are_refused() {
    let footer = super::Footer {
        id: 1,
        first: 0,
        count: 3_000,
        tables_at: super::chunks_at(3_000),
        tables_len: 0,
    };
    let chunks = 3_000usize.div_ceil(super::CHUNK);
    for (ends, valid) in [
        ([1_000, 3_000], true),
        ([100, 3_000], false),
        ([3_000, 3_000], false),
    ] {
        let tables = super::Tables {
            bucket_bits: 1,
            buckets: ends.map(|end| (end, 0)).to_vec(),
            hashes: vec![0; chunks],
            chunks: vec![footer.tables_at; chunks],
            ..Default::default()
        };
        let bytes = tables.encode().unwrap();
        assert_eq!(
            super::Tables::decode(&bytes, &footer).is_some(),
            valid,
            "{ends:?}"
        );
    }
}

/// The same check guards the writer, lookups, scans and scrubs.
#[test]
fn buckets_with_too_many_hashes_that_look_the_same_are_refused() {
    let file = tempfile::tempfile().unwrap();
    for (same, valid) in [(16, true), (17, false)] {
        assert_eq!(
            super::is_searchable((0..40).map(|at| at / same)),
            valid,
            "{same}"
        );
        // As many zeros in front are 24 bits in one bucket.
        let hashes: Vec<H256> = (0..same)
            .map(|at| H256::from_low_u64_be(at.into()))
            .collect();
        let written = super::write(file.try_clone().unwrap(), 1, 0, &hashes, |_| {
            Err(crate::error::StoreError::Custom("no header".into()))
        });
        // With a valid bucket it goes on to the headers.
        let error = written.unwrap_err().to_string();
        assert_eq!(error.contains("no header"), valid, "{error}");
    }
    assert!(!super::is_searchable([2, 1].into_iter()));
}

/// More archives than the pool keeps open.
#[test]
fn a_scan_over_many_archives_finds_everything() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let count = MAX_OPEN_ARCHIVES as u64 + 8;
    for at in 0..count {
        fill(&db, &mut model, at * 10..at * 10 + 10);
        assert_eq!(db.archive_headers(at * 10 + 10).unwrap(), 10);
    }
    model.check(db.begin_read().unwrap().as_ref(), "many archives");
    #[cfg(target_os = "linux")]
    {
        let view = db.begin_read().unwrap();
        let mut scan = view.prefix_iterator(HEADERS, b"").unwrap();
        assert!(scan.next().is_some());
        let all = archives(dir.path());
        assert_eq!(all.len() as u64, count);
        let descriptors = std::fs::read_dir("/proc/self/fd").unwrap();
        let open = descriptors
            .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
            .filter(|path| all.contains(path))
            .count();
        assert_eq!(open, MAX_OPEN_ARCHIVES);
    }
}

#[test]
fn a_damaged_archive_gives_an_error_or_the_right_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..300);
    assert_eq!(db.archive_headers(300).unwrap(), 300);
    drop(db);
    let file = &archives(dir.path())[0];
    let good = std::fs::read(file).unwrap();
    let tail = good.len() - 1_000..good.len();
    let (mut errors, mut missed) = (0, 0);
    for at in (0..tail.start).step_by(211).chain(tail.step_by(7)) {
        let mut bad = good.clone();
        bad[at] ^= 1 << (at % 8);
        std::fs::write(file, &bad).unwrap();
        // Some bits mean nothing, as the flag of a field that the header does not have.
        missed += usize::from(scrub_pure_rust_history(dir.path()).is_ok());
        let Ok(snapshot) = HistorySnapshot::open(dir.path()) else {
            continue;
        };
        let view = snapshot.begin_read().unwrap();
        for (table, rows) in &model.0 {
            for (key, value) in rows {
                match view.get(table, key) {
                    Ok(found) => assert_eq!(found.as_ref(), Some(value), "byte {at}"),
                    Err(_) => errors += 1,
                }
            }
        }
    }
    assert!(errors > 0 && missed < 10, "{errors} {missed}");
    for len in [0, 79, 80, good.len() / 2, good.len() - 1] {
        std::fs::write(file, &good[..len]).unwrap();
        assert!(HistorySnapshot::open(dir.path()).is_err());
    }
    std::fs::write(file, &good).unwrap();
    model.check(
        HistorySnapshot::open(dir.path())
            .unwrap()
            .begin_read()
            .unwrap()
            .as_ref(),
        "good",
    );
}
