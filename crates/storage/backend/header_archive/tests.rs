//! An archived history answers like the maps it was filled from, whatever happens to it later.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use ethrex_common::{Address, Bloom, H256, types::BlockHeader};
use ethrex_rlp::encode::RLPEncode;

use crate::api::tables::{BLOCK_NUMBERS, CANONICAL_BLOCK_HASHES, HEADERS};
use crate::api::{StorageBackend, StorageReadView};
use crate::backend::pure_rust_history::{
    ArchiveOptions, ArchiveStage, CHAIN_HISTORY_SUBDIR, EthrexDbChainHistory, HistorySnapshot,
    scrub_pure_rust_history,
};
use crate::backend::pure_rust_index::MAX_OPEN_ARCHIVES;
use crate::error::StoreError;
use crate::failpoint::{self, CrashPoint, Trigger};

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

/// Files of up to 200 blocks, so that most tests write several.
const OPTIONS: ArchiveOptions = ArchiveOptions {
    window: 200,
    threads: 2,
};

fn archive_result(db: &EthrexDbChainHistory, end: u64) -> Result<usize, StoreError> {
    db.archive_headers_with(end, OPTIONS, &AtomicBool::new(false))
}

fn archive(db: &EthrexDbChainHistory, end: u64) -> usize {
    archive_result(db, end).unwrap()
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

/// Reads every record of a copy, as the one of an open database is locked.
fn scrub(dir: &Path) {
    let copy = tempfile::tempdir().unwrap();
    copy_dir(dir, copy.path());
    scrub_pure_rust_history(copy.path()).unwrap().unwrap();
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
        assert_eq!(archive(&db, first), 0);
        db.flush().unwrap();
        let before = chain_history_bytes(dir.path());

        let old_view = db.begin_read().unwrap();
        assert_eq!(archive(&db, first + 900), 900);
        model.check(old_view.as_ref(), "a view from before");
        drop(old_view);
        model.check(db.begin_read().unwrap().as_ref(), "archived");
        db.flush().unwrap();
        assert_eq!(archives(dir.path()).len(), 5);
        assert!(chain_history_bytes(dir.path()) < before * 8 / 10);
        scrub(dir.path());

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
        assert_eq!(archive(&db, first + 2_550), 550);
        db.flush().unwrap();
        assert_eq!(archives(dir.path()).len(), 8);
        assert_eq!(archive(&db, first + 2_550), 0);
        model.check(db.begin_read().unwrap().as_ref(), "archives with a gap");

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
    assert_eq!(archive(&db, 500), 199);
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
    assert_eq!(archive(&db, far + 301), 0);
    assert_eq!(archive(&db, far + 300), 300);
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
    assert_eq!(archive(&db, far + 1_300), 0);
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

#[cfg(target_os = "linux")]
fn open_archives(all: &[PathBuf]) -> usize {
    let descriptors = std::fs::read_dir("/proc/self/fd").unwrap();
    descriptors
        .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
        .filter(|path| all.contains(path))
        .count()
}

/// More archives than the pool keeps open.
#[test]
fn a_scan_over_many_archives_finds_everything() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let count = MAX_OPEN_ARCHIVES as u64 + 8;
    for at in 0..count {
        // With a gap, so that they do not become one.
        fill(&db, &mut model, at * 20..at * 20 + 10);
        assert_eq!(archive(&db, at * 20 + 10), 10);
    }
    #[cfg(target_os = "linux")]
    {
        // A job does not open them all at once either.
        let path = dir.path().to_owned();
        db.on_archive(Box::new(move |stage| {
            if stage == ArchiveStage::Built {
                let open = open_archives(&archives(&path));
                assert!(open <= MAX_OPEN_ARCHIVES, "{open}");
            }
            Ok(())
        }));
        fill(&db, &mut model, count * 20..count * 20 + 10);
        assert_eq!(archive(&db, count * 20 + 10), 10);
    }
    model.check(db.begin_read().unwrap().as_ref(), "many archives");
    #[cfg(target_os = "linux")]
    {
        let view = db.begin_read().unwrap();
        let mut scan = view.prefix_iterator(HEADERS, b"").unwrap();
        assert!(scan.next().is_some());
        let all = archives(dir.path());
        assert_eq!(all.len() as u64, count + 1);
        let open = open_archives(&all);
        assert_eq!(open, MAX_OPEN_ARCHIVES);
    }
}

#[test]
fn a_damaged_archive_gives_an_error_or_the_right_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..300);
    assert_eq!(archive(&db, 300), 300);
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

#[test]
fn small_archives_become_part_of_the_next_ones() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    let mut model = Model::default();
    let chain = fill(&db, &mut model, 0..1_000);
    let mut most = 0;
    for at in 1..=40u64 {
        assert!(archive(&db, at * 20) >= 20);
        db.flush().unwrap();
        most = most.max(archives(dir.path()).len());
    }
    // 800 blocks are four full files, and the ones on the way to the next are 20, 40 and 80 long or so.
    assert!(most <= 4 + 4, "{most}");
    model.check(db.begin_read().unwrap().as_ref(), "absorbed");
    scrub(dir.path());

    // Newer rows for archived blocks: their archives stay, as nothing else can hold those headers.
    let before = archives(dir.path());
    let side = header(799, chain[798], 1);
    let side = side.compute_block_hash(&ethrex_crypto::NativeCrypto);
    let number = 799u64.to_le_bytes().to_vec();
    model.put(
        &db,
        vec![(CANONICAL_BLOCK_HASHES, number, side.encode_to_vec())],
    );
    assert_eq!(archive(&db, 1_000), 200);
    db.flush().unwrap();
    let after = archives(dir.path());
    assert!(before.iter().all(|file| after.contains(file)));
    model.check(db.begin_read().unwrap().as_ref(), "a changed block");
    drop(db);
    db = open(dir.path());
    model.check(db.begin_read().unwrap().as_ref(), "opened again");
}

#[test]
fn blocks_go_on_while_headers_are_archived() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let chain = fill(&db, &mut model, 0..3_000);
    // The writer starts once the job has its view, and the job publishes once the writer has overtaken
    // it. A panic on one side drops the channel and ends the other.
    let (started, wait_for_start) = std::sync::mpsc::sync_channel(1);
    let (written, wait_for_rows) = std::sync::mpsc::sync_channel::<()>(1);
    let wait_for_rows = std::sync::Mutex::new(wait_for_rows);
    db.on_archive(Box::new(move |stage| {
        match stage {
            ArchiveStage::ViewTaken => started.send(()).unwrap(),
            ArchiveStage::Built => wait_for_rows.lock().unwrap().recv().unwrap(),
            _ => {}
        }
        Ok(())
    }));
    std::thread::scope(|scope| {
        let archiver = scope.spawn(|| archive(&db, 2_900));
        wait_for_start.recv().unwrap();
        // Also flushes, which would merge runs of these tables, and changes of old blocks.
        for at in (3_000..5_000).step_by(10) {
            fill(&db, &mut model, at..at + 10);
            if at % 200 == 0 {
                db.flush().unwrap();
                let old = (at % 2_800) as usize;
                model.delete(&db, HEADERS, &chain[old].encode_to_vec());
                let number = (old as u64 + 1).to_le_bytes().to_vec();
                let other = H256::repeat_byte(at as u8).encode_to_vec();
                model.put(&db, vec![(CANONICAL_BLOCK_HASHES, number, other)]);
            }
            if at == 4_000 {
                model.check(db.begin_read().unwrap().as_ref(), "before the publication");
                written.send(()).unwrap();
            }
        }
        assert_eq!(archiver.join().unwrap(), 2_900);
    });
    model.check(db.begin_read().unwrap().as_ref(), "written meanwhile");
    // The tables merge again.
    fill(&db, &mut model, 5_000..6_000);
    db.flush().unwrap();
    model.check(db.begin_read().unwrap().as_ref(), "merged");
    scrub(dir.path());
    drop(db);
    model.check(open(dir.path()).begin_read().unwrap().as_ref(), "opened");
}

type Shared = (EthrexDbChainHistory, std::sync::Mutex<Model>);

fn delete_range(
    db: &EthrexDbChainHistory,
    model: &mut Model,
    table: &'static str,
    from: &[u8],
    to: &[u8],
) {
    let mut tx = db.begin_write().unwrap();
    tx.delete_range(table, from, to).unwrap();
    tx.commit().unwrap();
    let rows = model.0.get_mut(table).unwrap();
    rows.retain(|key, _| key.as_slice() < from || key.as_slice() >= to);
}

fn clear(db: &EthrexDbChainHistory, model: &mut Model, table: &'static str) {
    db.clear_table(table).unwrap();
    model.0.remove(table);
}

/// Whatever happens to the tables between the view and the publication holds after it, also after a
/// restart and after the next job.
#[test]
fn a_change_at_any_point_of_a_job_stays() {
    type Change = fn(&EthrexDbChainHistory, &mut Model, &Path, &[H256]);
    // Whether the job still publishes.
    let changes: [(&str, bool, Change); 6] = [
        ("rows", true, |db, model, _, chain| {
            fill(db, model, 1_000..1_100);
            model.delete(db, HEADERS, &chain[40].encode_to_vec());
            model.delete(db, BLOCK_NUMBERS, &chain[41].encode_to_vec());
            db.flush().unwrap();
            model.delete(db, CANONICAL_BLOCK_HASHES, &42u64.to_le_bytes());
        }),
        ("a deleted range", true, |db, model, _, chain| {
            let from = chain[300].min(chain[301]).encode_to_vec();
            let to = chain[300].max(chain[301]).encode_to_vec();
            delete_range(db, model, HEADERS, &from, &to);
            db.flush().unwrap();
        }),
        ("one table cleared", false, |db, model, _, _| {
            clear(db, model, BLOCK_NUMBERS);
        }),
        ("all tables cleared", false, |db, model, _, _| {
            for table in [HEADERS, BLOCK_NUMBERS, CANONICAL_BLOCK_HASHES] {
                clear(db, model, table);
            }
            fill(db, model, 0..100);
        }),
        ("a checkpoint", true, |db, model, dir, _| {
            let copy = dir.join("copy");
            db.create_checkpoint(&copy).unwrap();
            model.check(open(&copy).begin_read().unwrap().as_ref(), "checkpoint");
            std::fs::remove_dir_all(copy).unwrap();
        }),
        // The second one would find the merges going on if the first one had ended the pause.
        ("other jobs", true, |db, _, _, _| {
            assert_eq!((archive(db, 900), archive(db, 900)), (0, 0));
        }),
    ];
    for (name, publishes, change) in changes {
        for at in [ArchiveStage::ViewTaken, ArchiveStage::Built] {
            let context = format!("{name}, {at:?}");
            let dir = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let db = open(dir.path());
            let mut model = Model::default();
            let chain = fill(&db, &mut model, 0..1_000);
            assert_eq!(archive(&db, 150), 150);
            let shared: std::sync::Arc<Shared> = std::sync::Arc::new((db, model.into()));
            let weak = std::sync::Arc::downgrade(&shared);
            let path = elsewhere.path().to_owned();
            let done = AtomicBool::new(false);
            shared.0.on_archive(Box::new(move |stage| {
                if stage == at && !done.swap(true, Ordering::AcqRel) {
                    let shared = weak.upgrade().unwrap();
                    change(&shared.0, &mut shared.1.lock().unwrap(), &path, &chain);
                }
                Ok(())
            }));
            let (db, model) = &*shared;
            assert_eq!(archive(db, 900) > 0, publishes, "{context}");
            let mut model = model.lock().unwrap();
            model.check(db.begin_read().unwrap().as_ref(), &context);
            db.flush().unwrap();
            fill(db, &mut model, 2_000..2_400);
            archive(db, 2_300);
            db.flush().unwrap();
            model.check(db.begin_read().unwrap().as_ref(), &context);
            scrub(dir.path());
            let copy = tempfile::tempdir().unwrap();
            copy_dir(dir.path(), copy.path());
            model.check(open(copy.path()).begin_read().unwrap().as_ref(), &context);
        }
    }
}

/// As on a node that follows the chain: at every moment somebody reads.
#[test]
fn replaced_files_go_although_there_is_always_a_reader() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    // Views read these, and never the log, which every flush replaces.
    let files = |dir: &Path| -> Vec<PathBuf> {
        let mut files = files(dir);
        files.retain(|f| !f.file_name().unwrap().to_str().unwrap().starts_with("wal"));
        files
    };
    fill(&db, &mut model, 0..1_000);
    db.flush().unwrap();
    let before = files(dir.path());
    let first = db.begin_snapshot_read().unwrap();
    assert_eq!(archive(&db, 900), 900);
    let replaced = |after: Vec<PathBuf>| before.iter().filter(|f| !after.contains(f)).count();
    let kept = files(dir.path());
    assert_eq!(replaced(kept.clone()), 0, "the first reader needs them all");

    let second = db.begin_locked(HEADERS).unwrap();
    assert!(db.remove_replaced_files().unwrap());
    assert_eq!(files(dir.path()), kept);
    model.check(first.as_ref(), "from before");
    drop(first);
    // The second one began after the switch.
    assert!(!db.remove_replaced_files().unwrap());
    assert!(replaced(files(dir.path())) > 0);
    model.check(db.begin_read().unwrap().as_ref(), "after");
    drop(second);

    // Once more, so that both groups of readers have had their turn.
    let third = db.begin_snapshot_read().unwrap();
    fill(&db, &mut model, 2_000..3_000);
    assert!(archive(&db, 2_900) > 0);
    let fourth = db.begin_snapshot_read().unwrap();
    let kept = files(dir.path());
    assert!(db.remove_replaced_files().unwrap());
    assert_eq!(files(dir.path()), kept);
    // Files that were replaced while others waited for the third one wait for the fourth one too.
    drop(third);
    db.remove_replaced_files().unwrap();
    model.check(fourth.as_ref(), "the fourth one");
    let fifth = db.begin_snapshot_read().unwrap();
    drop(fourth);
    assert!(!db.remove_replaced_files().unwrap());
    assert!(files(dir.path()).len() < kept.len());
    model.check(fifth.as_ref(), "the last one");
    scrub(dir.path());
}

/// Readers come and go on several threads while files are replaced all the time.
#[test]
fn readers_never_miss_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let chain = fill(&db, &mut model, 0..300);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for thread in 0..6 {
            let (db, chain, done) = (&db, &chain, &done);
            scope.spawn(move || {
                let mut at = thread * 37;
                while !done.load(Ordering::Acquire) {
                    let view = db.begin_snapshot_read().unwrap();
                    for _ in 0..20 {
                        at = (at + 101) % chain.len();
                        let key = chain[at].encode_to_vec();
                        assert!(view.get(HEADERS, &key).unwrap().is_some());
                    }
                }
            });
        }
        for round in 0..40 {
            let from = 1_000 + round * 50;
            fill(&db, &mut model, from..from + 50);
            if round % 4 == 0 {
                archive(&db, from);
            }
            db.flush().unwrap();
            db.remove_replaced_files().unwrap();
        }
        done.store(true, Ordering::Release);
    });
    assert!(!db.remove_replaced_files().unwrap());
    model.check(db.begin_read().unwrap().as_ref(), "after");
    scrub(dir.path());
}

/// A file that cannot be removed holds up its own batch and no other.
#[cfg(unix)]
#[test]
fn an_error_while_files_go_loses_none() {
    use rustix::fs::{FlockOperation, flock};
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..1_000);
    db.flush().unwrap();
    let before = files(dir.path());
    let locked = before
        .iter()
        .find(|file| file.extension().is_some_and(|kind| kind == "sst"));
    let locked = std::fs::File::open(locked.unwrap()).unwrap();
    flock(&locked, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(
        archive_result(&db, 900).is_err(),
        "the headers moved, but one file has to stay"
    );
    // More files are dead now, while the first ones still are.
    fill(&db, &mut model, 1_000..2_000);
    let _ = archive_result(&db, 1_900);
    assert!(db.remove_replaced_files().is_err());
    model.check(db.begin_read().unwrap().as_ref(), "meanwhile");
    drop(locked);
    assert!(!db.remove_replaced_files().unwrap());
    let named = db.sst_files_in_use();
    let there = files(dir.path());
    let there = there
        .iter()
        .filter(|file| file.extension().is_some_and(|kind| kind == "sst"));
    assert_eq!(there.count(), named, "nothing is left over");
    model.check(db.begin_read().unwrap().as_ref(), "after");
    scrub(dir.path());
}

/// A publication whose clean-up fails, while files from before wait: removing these does not make up for
/// the search that did not happen.
#[cfg(unix)]
#[test]
fn a_failed_search_for_dead_files_is_made_up_for() {
    use rustix::fs::{FlockOperation, flock};
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..1_000);
    db.flush().unwrap();
    let reader = db.begin_snapshot_read().unwrap();
    assert_eq!(archive(&db, 900), 900);
    assert!(
        db.remove_replaced_files().unwrap(),
        "the first files wait for the reader"
    );

    fill(&db, &mut model, 1_000..2_000);
    let wal = || {
        let mut wals = files(dir.path());
        wals.retain(|file| file.extension().is_some_and(|kind| kind == "log"));
        wals
    };
    let old = wal().pop().unwrap();
    let locked = std::fs::File::open(&old).unwrap();
    flock(&locked, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(archive_result(&db, 1_900).is_err());
    drop(reader);
    // The first files can go now. The old log cannot.
    assert!(db.remove_replaced_files().is_err());
    assert!(old.exists());
    drop(locked);
    assert!(!db.remove_replaced_files().unwrap());
    assert!(!old.exists());
    assert_eq!(wal().len(), 1);
    let there = files(dir.path());
    let there = there
        .iter()
        .filter(|file| file.extension().is_some_and(|kind| kind == "sst"));
    assert_eq!(there.count(), db.sst_files_in_use(), "nothing is left over");
    model.check(db.begin_read().unwrap().as_ref(), "after");
}

/// Blocks wait for whoever holds the writer lock, so a flush leaves much work to the node's own task.
#[test]
fn a_flush_leaves_large_files_to_others() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..1_000);
    assert!(!db.remove_replaced_files().unwrap());
    let reader = db.begin_snapshot_read().unwrap();
    assert_eq!(archive(&db, 900), 900);
    let kept = files(dir.path()).len();
    drop(reader);
    fill(&db, &mut model, 2_000..2_010);
    db.flush().unwrap();
    assert!(files(dir.path()).len() >= kept);
    let wal =
        |dir: &Path| std::fs::read(dir.join(CHAIN_HISTORY_SUBDIR).join("manifest.bin")).unwrap();
    fill(&db, &mut model, 2_010..2_020);
    let manifest = wal(dir.path());
    assert!(!db.remove_replaced_files().unwrap());
    assert!(files(dir.path()).len() < kept);
    assert_eq!(
        wal(dir.path()),
        manifest,
        "it does no other work under the lock"
    );
    model.check(db.begin_read().unwrap().as_ref(), "after");
}

/// The files go through open directories, so the version has to follow them.
#[cfg(unix)]
#[test]
fn a_renamed_datadir_is_marked_where_it_is() {
    use crate::store::read_store_schema_version;
    use crate::{ETHREXDB_FIRST_SCHEMA_VERSION as OLD, ETHREXDB_STORE_SCHEMA_VERSION as NEW};
    let base = tempfile::tempdir().unwrap();
    let (dir, renamed) = (base.path().join("before"), base.path().join("after"));
    std::fs::create_dir(&dir).unwrap();
    let metadata = format!("{{\"schema_version\":{OLD}}}");
    std::fs::write(dir.join(crate::STORE_METADATA_FILENAME), metadata).unwrap();
    let db = open(&dir);
    fill(&db, &mut Model::default(), 0..1_000);
    let (from, to) = (dir.clone(), renamed.clone());
    db.on_archive(Box::new(move |stage| {
        if stage == ArchiveStage::Built {
            std::fs::rename(&from, &to).unwrap();
        }
        Ok(())
    }));
    let moved = archive_result(&db, 900);
    drop(db);
    let manifest = std::fs::read(renamed.join(CHAIN_HISTORY_SUBDIR).join("manifest.bin")).unwrap();
    let version = read_store_schema_version(&renamed).unwrap();
    assert!(
        manifest[4] == 4 || version == Some(NEW),
        "{moved:?}: {version:?}"
    );
    assert!(!dir.exists());
}

fn one_archive(dir: &Path, headers: &[BlockHeader]) -> super::HeaderArchive {
    let hashes: Vec<H256> = headers
        .iter()
        .map(|header| header.compute_block_hash(&ethrex_crypto::NativeCrypto))
        .collect();
    let path = dir.join("archive");
    let file = std::fs::File::create_new(&path).unwrap();
    let read = |at: usize| Ok(headers[at].encode_to_vec());
    let (metas, _) = super::write(file, 1, headers[0].number, &hashes, read).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    super::HeaderArchive::open(file, &metas[0]).unwrap()
}

/// What a stranger's file can make a reader load at once, and that no row comes twice.
#[test]
fn blocks_of_rows_are_bounded_and_ordered() {
    use std::io::{Seek, SeekFrom, Write};
    let table = |name| {
        super::Table::ALL
            .iter()
            .find(|(table, _)| *table == name)
            .unwrap()
            .1
    };
    let (by_hash, numbers) = (table(super::Table::Headers), table(super::Table::Numbers));
    let dir = tempfile::tempdir().unwrap();
    let long: Vec<BlockHeader> = (0..400)
        .map(|number| BlockHeader {
            extra_data: Bytes::from(vec![number as u8; 3_000]),
            ..header(number, H256::zero(), 0)
        })
        .collect();
    let archive = one_archive(dir.path(), &long);
    assert_eq!(archive.block(by_hash, 0, usize::MAX).unwrap().len(), 400);
    assert!(archive.block(by_hash, 0, 1 << 20).is_err());
    assert_eq!(archive.block(numbers, 0, 1 << 20).unwrap().len(), 400);

    let dir = tempfile::tempdir().unwrap();
    let headers: Vec<_> = (0..40)
        .map(|number| header(number, H256::zero(), 0))
        .collect();
    let mut archive = one_archive(dir.path(), &headers);
    let good = archive.read(0, 40 * super::HASH_ENTRY).unwrap();
    // An entry twice, and one with the start of a hash that is not the one of its block.
    let mut twice = good.clone();
    twice.copy_within(0..super::HASH_ENTRY, super::HASH_ENTRY);
    let mut wrong = good.clone();
    wrong.copy_within(3..super::HASH_ENTRY, super::HASH_ENTRY + 3);
    for (entries, valid) in [(good, true), (twice, false), (wrong, false)] {
        archive.file.seek(SeekFrom::Start(0)).unwrap();
        archive.file.write_all(&entries).unwrap();
        archive.tables.buckets[0].1 = super::crc32c(&entries);
        for table in [by_hash, numbers] {
            assert_eq!(archive.block(table, 0, usize::MAX).is_ok(), valid);
        }
    }
}

/// An error after the publication, and then changes that the index has and the manifest does not. The
/// manifest still names the new files, so they have to be there after a crash.
#[test]
fn files_that_a_manifest_names_outlive_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..1_000);
    let shared: std::sync::Arc<Shared> = std::sync::Arc::new((db, model.into()));
    let weak = std::sync::Arc::downgrade(&shared);
    shared.0.on_archive(Box::new(move |stage| {
        match stage {
            ArchiveStage::Published => return Err(StoreError::Custom("after the manifest".into())),
            ArchiveStage::Failed => {
                let shared = weak.upgrade().unwrap();
                let mut model = shared.1.lock().unwrap();
                for table in [HEADERS, BLOCK_NUMBERS, CANONICAL_BLOCK_HASHES] {
                    clear(&shared.0, &mut model, table);
                }
                fill(&shared.0, &mut model, 5_000..5_010);
            }
            _ => {}
        }
        Ok(())
    }));
    let (db, model) = &*shared;
    let error = archive_result(db, 900).unwrap_err().to_string();
    assert!(error.contains("after the manifest"), "{error}");
    let model = model.lock().unwrap();
    // As a crash leaves it, and what a crash during the recovery from it leaves.
    let image = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), image.path());
    for round in ["first", "second", "third"] {
        let context = format!("{round} start after the crash");
        let next = tempfile::tempdir().unwrap();
        let db = open(image.path());
        model.check(db.begin_read().unwrap().as_ref(), &context);
        copy_dir(image.path(), next.path());
        model.check(open(next.path()).begin_read().unwrap().as_ref(), &context);
        db.flush().unwrap();
    }
    db.flush().unwrap();
    model.check(db.begin_read().unwrap().as_ref(), "the same process");
}

/// Older releases refuse a datadir by its version, so the new one is there before the first compact file
/// is, and not without need.
#[test]
fn the_datadir_is_marked_before_the_first_archive() {
    use crate::store::read_store_schema_version;
    use crate::{ETHREXDB_FIRST_SCHEMA_VERSION as OLD, ETHREXDB_STORE_SCHEMA_VERSION as NEW};
    let dir = tempfile::tempdir().unwrap();
    let metadata = format!("{{\"schema_version\":{OLD}}}");
    std::fs::write(dir.path().join(crate::STORE_METADATA_FILENAME), metadata).unwrap();
    let version = |dir: &Path| read_store_schema_version(dir).unwrap().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let path = dir.path().to_owned();
    db.on_archive(Box::new(move |stage| {
        let manifest = std::fs::read(path.join(CHAIN_HISTORY_SUBDIR).join("manifest.bin")).unwrap();
        let expected = match stage {
            ArchiveStage::ViewTaken | ArchiveStage::Built => (OLD, 4),
            ArchiveStage::Published => (NEW, 5),
            ArchiveStage::Failed => return Ok(()),
        };
        assert_eq!((version(&path), manifest[4]), expected, "{stage:?}");
        Ok(())
    }));
    assert_eq!(archive(&db, 900), 0);
    assert_eq!(version(dir.path()), OLD);
    fill(&db, &mut model, 0..1_000);
    assert_eq!(archive(&db, 900), 900);
    assert_eq!(version(dir.path()), NEW);
}

#[test]
fn tables_with_different_archives_keep_deleted_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let chain = fill(&db, &mut model, 0..100);
    assert_eq!(archive(&db, 100), 100);
    clear(&db, &mut model, CANONICAL_BLOCK_HASHES);
    let from = chain[50].encode_to_vec();
    let to = [&from[..], &[0]].concat();
    delete_range(&db, &mut model, HEADERS, &from, &to);
    fill(&db, &mut model, 100..200);
    assert_eq!(archive(&db, 200), 0);
    model.check(db.begin_read().unwrap().as_ref(), "a deleted header");
    db.flush().unwrap();
    drop(db);
    model.check(open(dir.path()).begin_read().unwrap().as_ref(), "opened");
}

/// A short value is stored in the table itself, as all rows of an archive seem to be.
#[test]
fn a_short_value_for_an_archived_header_stays() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    let chain = fill(&db, &mut model, 0..100);
    assert_eq!(archive(&db, 100), 100);
    let key = chain[50].encode_to_vec();
    model.put(&db, vec![(HEADERS, key, b"short".to_vec())]);
    fill(&db, &mut model, 100..200);
    assert_eq!(archive(&db, 200), 100);
    model.check(db.begin_read().unwrap().as_ref(), "short");
    db.flush().unwrap();
    assert_eq!(archives(dir.path()).len(), 2);
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(dir.join(CHAIN_HISTORY_SUBDIR)).unwrap();
    let mut files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
    files.sort();
    files
}

#[test]
fn a_stopped_or_failed_job_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = Model::default();
    fill(&db, &mut model, 0..1_000);
    db.flush().unwrap();
    let index_files = || -> Vec<_> {
        let files = files(dir.path()).into_iter();
        files
            .filter(|file| file.extension().is_some_and(|ext| ext == "sst"))
            .collect()
    };
    let before = index_files();
    assert!(
        db.archive_headers_with(900, OPTIONS, &AtomicBool::new(true))
            .is_err()
    );
    assert_eq!(index_files(), before);
    // The next file that a job writes is there already.
    let next = before.iter().filter_map(|file| {
        let name = file.file_stem()?.to_str()?.strip_prefix("idx-")?;
        name.parse::<u64>().ok()
    });
    let next = next.max().unwrap() + 1;
    let in_the_way: Vec<_> = (next..next + 3 * super::super::pure_rust_history::ARCHIVE_IDS)
        .step_by(super::super::pure_rust_history::ARCHIVE_IDS as usize)
        .map(|id| {
            dir.path()
                .join(CHAIN_HISTORY_SUBDIR)
                .join(format!("idx-{id:06}.sst"))
        })
        .collect();
    for file in &in_the_way {
        std::fs::write(file, b"other").unwrap();
    }
    assert!(archive_result(&db, 900).is_err());
    model.check(db.begin_read().unwrap().as_ref(), "after an error");
    for file in &in_the_way {
        let _ = std::fs::remove_file(file);
    }
    assert_eq!(archive(&db, 900), 900);
    model.check(db.begin_read().unwrap().as_ref(), "tried again");
}

const CRASH_DIR: &str = "ETHREX_HEADER_ARCHIVE_CRASH_DIR";
const CRASH_AT: &str = "ETHREX_HEADER_ARCHIVE_CRASH_AT";

/// Not a test of its own: archives headers in a datadir with a crash point armed.
#[test]
#[ignore = "child process of the crash test"]
fn archive_child() {
    let (Some(dir), Ok(point)) = (std::env::var_os(CRASH_DIR), std::env::var(CRASH_AT)) else {
        return;
    };
    let db = open(Path::new(&dir));
    failpoint::arm(
        CrashPoint::from_name(&point).unwrap(),
        Trigger::Nth(1),
        None,
    );
    archive(&db, 900);
    unreachable!("the job got past {point}");
}

/// The process dies next to the publication. A power failure may also take whatever was not synced: before
/// it, that is any part of the new files, which nothing names, and after it, the removal of the old ones.
#[test]
fn a_crash_leaves_the_old_files_or_the_new_ones() {
    let source = tempfile::tempdir().unwrap();
    let mut model = Model::default();
    let db = open(source.path());
    let chain = fill(&db, &mut model, 0..1_000);
    assert_eq!(archive(&db, 150), 150);
    model.delete(&db, HEADERS, &chain[950].encode_to_vec());
    drop(db);
    for (point, published) in [
        (CrashPoint::HeaderArchiveBeforePublish, false),
        (CrashPoint::HeaderArchiveAfterPublish, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(source.path(), dir.path());
        let test = "backend::header_archive::tests::archive_child";
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", test, "--test-threads=1"])
            .env(CRASH_DIR, dir.path())
            .env(CRASH_AT, point.name())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(6), "{}: {status}", point.name());
        }
        // The files that no manifest names, by trying without each.
        let loose: Vec<_> = files(dir.path())
            .into_iter()
            .filter(|file| file.extension().is_some_and(|ext| ext == "sst"))
            .filter(|file| {
                let copy = tempfile::tempdir().unwrap();
                copy_dir(dir.path(), copy.path());
                let name = file.file_name().unwrap();
                std::fs::remove_file(copy.path().join(CHAIN_HISTORY_SUBDIR).join(name)).unwrap();
                HistorySnapshot::open(copy.path()).is_ok()
            })
            .collect();
        assert!(!loose.is_empty());
        for (round, keep) in [Some(100), Some(60), Some(5), Some(0), None]
            .into_iter()
            .enumerate()
        {
            let image = tempfile::tempdir().unwrap();
            copy_dir(dir.path(), image.path());
            for (at, file) in loose.iter().enumerate() {
                let file = image.path().join(file.strip_prefix(dir.path()).unwrap());
                match keep {
                    Some(percent) => {
                        let len = file.metadata().unwrap().len() * percent / 100;
                        let file = std::fs::OpenOptions::new().write(true).open(file).unwrap();
                        file.set_len(len).unwrap();
                    }
                    None if at % 2 == 0 => std::fs::remove_file(file).unwrap(),
                    None => {}
                }
            }
            let context = format!("{} round {round}", point.name());
            let mut db = open(image.path());
            model.check(db.begin_read().unwrap().as_ref(), &context);
            assert_eq!(
                db.headers_archived_to().unwrap(),
                if published { 900 } else { 150 }
            );
            scrub(image.path());
            // Goes on from there, and the loose files are gone.
            let more = archive(&db, 940);
            assert!(
                more >= if published { 40 } else { 790 },
                "{context}: {more}"
            );
            db.flush().unwrap();
            // The number of one that was lost may be in use again.
            let step = if keep.is_some() { 1 } else { 2 };
            for file in loose.iter().skip(step - 1).step_by(step) {
                let file = image.path().join(file.strip_prefix(dir.path()).unwrap());
                assert!(!file.exists(), "{context}: {}", file.display());
            }
            drop(db);
            db = open(image.path());
            model.check(db.begin_read().unwrap().as_ref(), &context);
        }
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}
