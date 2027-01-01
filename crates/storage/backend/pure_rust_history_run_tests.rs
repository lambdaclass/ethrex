//! Sorted runs of the history index: merges in steps, the cost of rewriting rows, manifests of
//! the previous version, and kills at any point.

#![allow(clippy::unwrap_used, clippy::as_conversions)]

use std::io::{BufRead as _, BufReader};
use std::ops::Range;
use std::process::{Command, Stdio};

use super::*;
use crate::backend::pure_rust_index::{RUN_FANOUT, SST_VERSION, WRITE_VERSION};

/// Memtable rows in these tests. One merge step reads 16 times as many.
const FLUSH_ROWS: usize = 16;
const TABLE: &str = HEADERS;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn open(dir: &Path) -> EthrexDbChainHistory {
    EthrexDbChainHistory::open_with_sst_tuning_for_test(
        dir,
        1024 * 1024,
        16 * 1024,
        FLUSH_ROWS,
        4 * 1024,
    )
    .unwrap()
}

/// xorshift, so that a failing seed can be replayed.
struct Random(u64);
impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn key(n: u64) -> Vec<u8> {
    format!("k{n:05}").into_bytes()
}

fn runs(db: &EthrexDbChainHistory) -> Vec<Arc<SstRun>> {
    db.inner.index.read().unwrap().tables[0].runs.clone()
}

fn check(view: &dyn StorageReadView, model: &Model, keys: u64, context: &str) {
    for n in 0..keys {
        let key = key(n);
        assert_eq!(
            view.get(TABLE, &key).unwrap(),
            model.get(&key).cloned(),
            "{context}, key {n}"
        );
    }
    let scan: Vec<_> = view
        .prefix_iterator(TABLE, b"k")
        .unwrap()
        .map(|row| row.map(|(k, v)| (k.to_vec(), v.to_vec())).unwrap())
        .collect();
    let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(scan, expected, "{context}");
    let middle = key(keys / 2);
    let tail = view.prefix_iterator(TABLE, &middle).unwrap().next();
    assert_eq!(
        tail.map(|row| row.unwrap().0.to_vec()),
        model.range(middle..).next().map(|(k, _)| k.clone()),
        "{context}"
    );
    assert_eq!(
        view.first_key(TABLE).unwrap(),
        model.keys().next().cloned(),
        "{context}"
    );
    assert_eq!(
        view.last_key(TABLE).unwrap(),
        model.keys().next_back().cloned(),
        "{context}"
    );
}

#[test]
fn random_changes_match_a_map_while_merges_are_in_progress() {
    let mut merges_seen = 0;
    let mut deletes_in_runs_seen = 0;
    for seed in 1..=12u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        let mut model = BTreeMap::new();
        // Few keys overwrite each other all the time, many fill several levels.
        let keys = [60, 900, 6_000][seed as usize % 3];
        let mut old: Option<(Arc<dyn StorageReadView>, Model)> = None;
        for round in 0..260 {
            let mut tx = db.begin_write().unwrap();
            for _ in 0..random.below(30) {
                let n = random.below(keys);
                match random.below(20) {
                    0..=3 => {
                        tx.delete(TABLE, &key(n)).unwrap();
                        model.remove(&key(n));
                    }
                    4 => {
                        let end = n + random.below(keys / 10 + 2);
                        tx.delete_range(TABLE, &key(n), &key(end)).unwrap();
                        model.retain(|k, _| *k < key(n) || *k >= key(end));
                    }
                    size => {
                        // Some values go to segments, others stay in the index.
                        let value = vec![random.below(256) as u8; size as usize * 7];
                        tx.put(TABLE, &key(n), &value).unwrap();
                        model.insert(key(n), value);
                    }
                }
            }
            tx.commit().unwrap();
            // It keeps the directory locked, and some rounds reopen it.
            drop(tx);
            let runs = runs(&db);
            validate_runs(&runs).unwrap();
            merges_seen += usize::from(runs.iter().any(|run| run.merging > 0));
            deletes_in_runs_seen += usize::from(runs.iter().any(|r| !r.range_deletes.is_empty()));
            let context = format!("seed {seed}, round {round}");
            match random.below(12) {
                0 => {
                    db.flush().unwrap();
                    let manifest = dir.path().join(CHAIN_HISTORY_SUBDIR).join("manifest.bin");
                    let index = db.inner.index.read().unwrap();
                    assert_eq!(
                        fs::metadata(manifest).unwrap().len(),
                        MANIFEST_BASE_BYTES + index.table_manifest_bytes.iter().sum::<u64>(),
                        "{context}"
                    );
                }
                1 => {
                    if let Some((view, model)) = old.take() {
                        check(view.as_ref(), &model, keys, &format!("{context}, old view"));
                    }
                    old = Some((db.begin_snapshot_read().unwrap(), model.clone()));
                }
                2 => {
                    old = None;
                    drop(db);
                    db = open(dir.path());
                    check(db.begin_read().unwrap().as_ref(), &model, keys, &context);
                }
                3 => check(db.begin_read().unwrap().as_ref(), &model, keys, &context),
                _ => {}
            }
            let tracked = db.inner.index.read().unwrap().table_manifest_bytes[0];
            let actual = db.inner.index.read().unwrap().tables[0].recompute_manifest_bytes();
            assert_eq!(tracked, actual, "{context}");
        }
        drop(old);
        db.flush().unwrap();
        check(
            db.begin_read().unwrap().as_ref(),
            &model,
            keys,
            &format!("seed {seed}, end"),
        );
        inspect_pure_rust_history_readonly(dir.path())
            .unwrap()
            .unwrap();
        let copy = tempfile::tempdir().unwrap();
        let copy = copy.path().join("copy");
        db.create_checkpoint(&copy).unwrap();
        check(
            open(&copy).begin_read().unwrap().as_ref(),
            &model,
            keys,
            "checkpoint",
        );
    }
    assert!(
        merges_seen > 100,
        "merges in progress were seen {merges_seen} times"
    );
    assert!(
        deletes_in_runs_seen > 20,
        "seen {deletes_in_runs_seen} times"
    );
}

/// A deletion may only be forgotten once nothing older is left for it to hide.
#[test]
fn deletions_survive_until_the_oldest_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let put = |range: Range<u64>, value: &[u8]| {
        let mut tx = db.begin_write().unwrap();
        for n in range {
            tx.put(TABLE, &key(n), value).unwrap();
        }
        tx.commit().unwrap();
    };
    // One run far above the level of what follows.
    put(0..2_000, b"old");
    let oldest = runs(&db);
    assert_eq!(oldest.len(), 1);
    assert!(oldest[0].level >= 3);
    let mut tx = db.begin_write().unwrap();
    for n in 0..20 {
        tx.delete(TABLE, &key(n)).unwrap();
    }
    tx.delete_range(TABLE, &key(100), &key(200)).unwrap();
    tx.commit().unwrap();
    // Merges the run with the deletions, but not into the oldest one.
    for round in 0..12 {
        put(3_000 + round * 20..3_020 + round * 20, b"new");
        let view = db.begin_read().unwrap();
        for n in [0, 19, 100, 199] {
            assert_eq!(
                view.get(TABLE, &key(n)).unwrap(),
                None,
                "round {round}, key {n}"
            );
        }
        for n in [20, 99, 200] {
            assert_eq!(
                view.get(TABLE, &key(n)).unwrap().as_deref(),
                Some(b"old".as_slice())
            );
        }
    }
    let now = runs(&db);
    assert!(
        now.iter()
            .any(|run| run.level > 0 && run.files.iter().any(|f| f.has_tombstones))
    );
    assert!(
        now.iter()
            .any(|run| run.level > 0 && !run.range_deletes.is_empty())
    );

    // Enough rows to merge the oldest run too, which ends the deletions.
    for round in 0..600 {
        put(4_000 + round * 20..4_020 + round * 20, b"new");
    }
    let last = runs(&db);
    let last = last.last().unwrap();
    assert!(last.level > oldest[0].level);
    assert!(last.range_deletes.is_empty());
    assert!(last.merging > 0 || !last.files.iter().any(|f| f.has_tombstones));
    assert_eq!(
        db.begin_read().unwrap().get(TABLE, &key(150)).unwrap(),
        None
    );
}

fn put_random_rows(
    db: &EthrexDbChainHistory,
    random: &mut Random,
    tables: &[&'static str],
    rows: u64,
) {
    let mut tx = db.begin_write().unwrap();
    for table in tables {
        for _ in 0..rows {
            let key = [random.below(u64::MAX), random.below(u64::MAX)].map(u64::to_be_bytes);
            tx.put(table, &key.concat(), b"value").unwrap();
        }
    }
    tx.commit().unwrap();
}

/// Rows written to index files so far, including files that were merged right away.
fn rows_written(db: &EthrexDbChainHistory) -> u64 {
    db.inner.index_rows_written.load(Ordering::Relaxed)
}

/// Checks that no level of any table has more runs than one merge takes and may wait.
fn check_run_count(db: &EthrexDbChainHistory, context: &str) {
    for table in &db.inner.index.read().unwrap().tables {
        for level in 0..=table.runs.last().map_or(0, |run| run.level) {
            let runs = table.runs.iter().filter(|run| run.level == level).count();
            // The output of an unfinished merge may be one more.
            let most = RUN_FANOUT + MAX_WAITING_RUNS + 1;
            assert!(runs <= most, "{context}: {runs} runs of level {level}");
        }
    }
}

/// The rows written per row stored follow the number of levels, and no flush writes more than a
/// share of the table that does not grow with it.
#[test]
fn rows_are_rewritten_once_per_level_and_no_commit_merges_everything() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let flushes = 4_096u64;
    let mut random = Random(7);
    let mut most = 0;
    for flush in 0..flushes {
        let before = rows_written(&db);
        put_random_rows(&db, &mut random, &[TABLE], FLUSH_ROWS as u64);
        most = most.max(rows_written(&db) - before);
        check_run_count(&db, &format!("flush {flush}"));
    }
    let rows = flushes * FLUSH_ROWS as u64;
    let levels = u64::from(runs(&db).last().unwrap().level) + 1;
    assert!(levels <= 7, "{levels} levels for 4^6 flushes");
    let written = rows_written(&db);
    assert!(
        written <= rows * levels,
        "{written} rows written for {rows} rows"
    );
    // Steps start while less than one step was merged, and the flushed rows come on top.
    let step = (FLUSH_ROWS * MERGE_STEP_MEMTABLES) as u64;
    assert!(
        most <= 2 * step + FLUSH_ROWS as u64,
        "{most} rows written by one commit"
    );
}

/// Small flushes after large ones do not pile up behind the merge of the large ones.
#[test]
fn runs_stay_few_when_flush_sizes_change() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut random = Random(11);
    let large = 4_000u64;
    for (flush, rows) in [16, large, large, 16]
        .into_iter()
        .chain([16; 60])
        .enumerate()
    {
        let before = rows_written(&db);
        put_random_rows(&db, &mut random, &[TABLE], rows);
        check_run_count(&db, &format!("flush {flush}"));
        let written = rows_written(&db) - before;
        // The merge of the two large runs is spread over the flushes that follow it.
        assert!(
            rows == large || written <= large,
            "flush {flush} of {rows} rows wrote {written}"
        );
    }

    let mut total = 0;
    for flush in 0..600 {
        let rows = [1, 5, 16, 17, 60, 300, 2_500][random.below(7) as usize];
        let tables = [
            &[TABLE] as &[_],
            &[TABLE, BODIES, RECEIPTS_V2],
            &[RECEIPTS_V2],
        ][random.below(3) as usize];
        put_random_rows(&db, &mut random, tables, rows);
        total += rows * tables.len() as u64;
        check_run_count(&db, &format!("mixed flush {flush}"));
        if random.below(9) == 0 {
            db.flush().unwrap();
        }
    }
    assert!(
        rows_written(&db) < total * 10,
        "{} for {total}",
        rows_written(&db)
    );
}

/// A merge reads files its own commit has just created. If that commit cannot publish them, the
/// next one must not find them in a cache under the ids of its own files.
#[test]
fn a_failed_compaction_does_not_leak_into_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut model = BTreeMap::new();
    let mut write = |keys: Range<u64>, value: &[u8]| {
        let mut tx = db.begin_write().unwrap();
        for n in keys {
            tx.put(TABLE, &key(n), value).unwrap();
            model.insert(key(n), value.to_vec());
        }
        tx.commit().unwrap();
        model.clone()
    };
    for round in 0..3 {
        write(round * 100..round * 100 + 20, b"first");
    }
    assert_eq!(runs(&db).len(), 3);
    // The manifest cannot be written while its temporary file exists.
    let obstacle = dir
        .path()
        .join(CHAIN_HISTORY_SUBDIR)
        .join("manifest.bin.tmp");
    fs::write(&obstacle, b"").unwrap();
    write(300..320, b"lost?");
    assert_eq!(runs(&db).len(), 3, "the compaction did not fail");
    fs::remove_file(&obstacle).unwrap();
    // The same number of files, with other rows in them.
    write(300..310, b"second");
    let model = write(330..340, b"second");
    assert!(
        runs(&db).iter().all(|run| run.level == 1),
        "{:?}",
        runs(&db)
    );
    check(
        db.begin_read().unwrap().as_ref(),
        &model,
        400,
        "after the retry",
    );
    drop(db);
    check(
        open(dir.path()).begin_read().unwrap().as_ref(),
        &model,
        400,
        "reopened",
    );
}

/// `index` the way version 3 wrote it: a flat list of files that each carry their extents.
fn v3_manifest(db: &EthrexDbChainHistory) -> Vec<u8> {
    let index = db.inner.index.read().unwrap().clone();
    let writer = db.inner.writer.lock().unwrap();
    let mut out = Vec::new();
    out.extend_from_slice(&MANIFEST_MAGIC);
    out.extend_from_slice(&MANIFEST_VERSION_V3.to_le_bytes());
    out.extend_from_slice(&writer.active_wal_id.to_le_bytes());
    out.extend_from_slice(&writer.next_seq.to_le_bytes());
    out.extend_from_slice(&writer.active_seg_id.to_le_bytes());
    out.extend_from_slice(&(NUM_STORED_TABLES as u32).to_le_bytes());
    out.extend_from_slice(&writer.next_sst_id.to_le_bytes());
    for table in &index.tables {
        assert!(table.mem.is_empty() && table.range_deletes.is_empty());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(table.ssts().count() as u32).to_le_bytes());
        for run in &table.runs {
            assert!(run.merging == 0 && run.range_deletes.is_empty());
            for file in &run.files {
                file.encode(|bytes| {
                    out.extend_from_slice(bytes);
                    Ok(())
                })
                .unwrap();
                let mut extents: BTreeMap<u32, u64> = BTreeMap::new();
                let mut rows = db.inner.ssts.iter_all(file).unwrap();
                while let Some((_, entry)) = rows.next_entry().unwrap() {
                    if let SstEntry::Segment(loc) = entry {
                        let end = extents.entry(loc.seg_id).or_default();
                        *end = loc.record_end().unwrap().max(*end);
                    }
                }
                out.extend_from_slice(&(extents.len() as u32).to_le_bytes());
                for (seg_id, end) in &extents {
                    out.extend_from_slice(&seg_id.to_le_bytes());
                    out.extend_from_slice(&end.to_le_bytes());
                }
            }
        }
    }
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

#[test]
fn a_version_3_manifest_opens_as_runs_and_is_upgraded() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join(CHAIN_HISTORY_SUBDIR).join("manifest.bin");
    let mut model = BTreeMap::new();
    let sst_versions = || -> HashSet<u32> {
        fs::read_dir(dir.path().join(CHAIN_HISTORY_SUBDIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sst"))
            .map(|path| {
                let bytes = fs::read(path).unwrap();
                let footer = &bytes[bytes.len() - 80..];
                u32::from_le_bytes(footer[4..8].try_into().unwrap())
            })
            .collect()
    };
    let written = {
        WRITE_VERSION.set(1);
        let db = open(dir.path());
        // A base of several files, and newer runs over parts of it.
        for (keys, step) in [(0..3_000u64, 1), (0..3_000, 40), (7..2_000, 60)] {
            let mut tx = db.begin_write().unwrap();
            for n in keys.step_by(step) {
                let value = vec![step as u8; if n % 2 == 0 { 100 } else { 10 }];
                tx.put(TABLE, &key(n), &value).unwrap();
                model.insert(key(n), value);
            }
            if step == 60 {
                tx.delete(TABLE, &key(1)).unwrap();
                model.remove(&key(1));
            }
            tx.commit().unwrap();
        }
        db.flush().unwrap();
        let written = runs(&db);
        assert_eq!(written.len(), 3);
        assert!(written[2].files.len() > 3);
        let bytes = v3_manifest(&db);
        drop(db);
        fs::write(&manifest, bytes).unwrap();
        WRITE_VERSION.set(SST_VERSION);
        assert_eq!(sst_versions(), HashSet::from([1]));
        written
    };

    let v3 = fs::read(&manifest).unwrap();
    let decoded = decode_manifest(&v3).unwrap().0;
    let again = decode_manifest(&v3).unwrap().0;
    assert_eq!(decoded.tables, again.tables, "migration is deterministic");
    let migrated = &decoded.tables[0].runs;
    let content = |runs: &[Arc<SstRun>]| -> Vec<_> {
        runs.iter()
            .map(|r| (r.files.clone(), r.seg_extents.clone()))
            .collect()
    };
    assert_eq!(content(migrated), content(&written));
    assert!(written[2].seg_extents.len() > 1);
    assert_eq!(
        decoded.table_manifest_bytes[0],
        decoded.tables[0].recompute_manifest_bytes()
    );

    inspect_pure_rust_history_readonly(dir.path())
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read(&manifest).unwrap(),
        v3,
        "a read-only check rewrote the manifest"
    );
    let mut db = open(dir.path());
    check(
        db.begin_read().unwrap().as_ref(),
        &model,
        3_000,
        "version 3",
    );
    // Go on until the files of the old version were merged away.
    let mut mixed_rounds = 0;
    for round in 0..900u64 {
        let mut tx = db.begin_write().unwrap();
        for n in 0..20 {
            tx.put(TABLE, &key(4_000 + round * 20 + n), b"new").unwrap();
            model.insert(key(4_000 + round * 20 + n), b"new".to_vec());
        }
        if round < 40 {
            // New files over the key range of the old ones, so that a lookup asks both.
            for n in 0..20 {
                let key = key(n * 150 + round);
                tx.put(TABLE, &key, b"spread").unwrap();
                model.insert(key, b"spread".to_vec());
            }
        }
        tx.commit().unwrap();
        if round < 40 || round % 90 == 5 {
            let mixed = sst_versions().len() == 2;
            mixed_rounds += usize::from(mixed);
            let view = db.begin_read().unwrap();
            let keys: Vec<_> = (0..4_700).step_by(3).map(key).collect();
            let refs: Vec<_> = keys.iter().map(Vec::as_slice).collect();
            for (key, row) in keys.iter().zip(view.multi_get(TABLE, &refs)) {
                assert_eq!(row.unwrap(), model.get(key).cloned(), "round {round}");
                assert_eq!(view.get(TABLE, key).unwrap(), model.get(key).cloned());
            }
        }
    }
    db.flush().unwrap();
    let left: HashSet<u64> = runs(&db)
        .iter()
        .flat_map(|r| &r.files)
        .map(|f| f.sst_id)
        .collect();
    assert!(
        written
            .iter()
            .flat_map(|r| &r.files)
            .all(|f| !left.contains(&f.sst_id))
    );
    drop(db);
    assert_eq!(sst_versions(), HashSet::from([SST_VERSION]));
    assert!(
        mixed_rounds > 3,
        "{mixed_rounds} rounds with files of both versions"
    );
    assert_eq!(
        fs::read(&manifest).unwrap()[4..8],
        MANIFEST_VERSION.to_le_bytes()
    );
    db = open(dir.path());
    check(
        db.begin_read().unwrap().as_ref(),
        &model,
        22_000,
        "upgraded",
    );
}

#[test]
fn inconsistent_runs_are_refused() {
    let file = |id, min: &[u8], max: &[u8]| {
        Arc::new(SstMeta {
            sst_id: id,
            table_id: 0,
            file_len: 100,
            footer_crc32c: 0,
            entry_count: 1,
            has_tombstones: false,
            is_archive: false,
            min_key: min.into(),
            max_key: max.into(),
        })
    };
    let run = |level, merging, resume: Option<&[u8]>, files: &[Arc<SstMeta>]| SstRun {
        level,
        merging,
        resume_at: resume.map(Into::into),
        files: files.to_vec(),
        ..Default::default()
    };
    let check =
        |runs: Vec<SstRun>| validate_runs(&runs.into_iter().map(Arc::new).collect::<Vec<_>>());
    let input = || run(0, 0, Some(b"m"), &[file(1, b"a", b"z")]);
    let inputs = |last: SstRun| vec![input(), input(), input(), last];
    let output = |level, merging| run(level, merging, None, &[file(2, b"a", b"l")]);
    let merge = |mut inputs: Vec<SstRun>, output| {
        inputs.push(output);
        inputs
    };
    check(merge(inputs(input()), output(1, 4))).unwrap();
    let mut around = merge(inputs(input()), output(1, 4));
    around.insert(0, run(0, 0, None, &[]));
    around.push(run(1, 0, None, &[]));
    check(around).unwrap();
    for broken in [
        // Too few, too many or no inputs, or no output.
        merge(vec![input(), input()], output(1, 2)),
        merge(merge(inputs(input()), input()), output(1, 5)),
        vec![input(), output(1, 4)],
        inputs(input()),
        // Inputs that differ, or hold rows that moved to the output.
        merge(inputs(run(0, 0, Some(b"n"), &[])), output(1, 4)),
        merge(inputs(run(0, 0, None, &[])), output(1, 4)),
        merge(
            inputs(run(0, 0, Some(b"m"), &[file(3, b"a", b"c")])),
            output(1, 4),
        ),
        // An output of the wrong level, or with rows that are still in the inputs.
        merge(inputs(input()), output(0, 4)),
        merge(inputs(input()), output(2, 4)),
        merge(inputs(input()), run(1, 4, None, &[file(2, b"a", b"m")])),
        // A deletion that the output must hold for the older run, and does not.
        {
            let mut deleting = input();
            deleting.range_deletes.insert(b"b".to_vec(), b"y".to_vec());
            let mut runs = merge(inputs(deleting), output(1, 4));
            runs.push(run(1, 0, None, &[file(3, b"a", b"z")]));
            runs
        },
        // No row left to merge.
        merge(vec![run(0, 0, Some(b"m"), &[]); 4], output(1, 4)),
        vec![run(1, 0, None, &[]), run(0, 0, None, &[])],
        vec![run(41, 0, None, &[])],
    ] {
        assert!(check(broken.clone()).is_err(), "{broken:?}");
    }
    let mut bytes = Vec::new();
    run(0, 0, None, &[file(1, b"a", b"m"), file(2, b"m", b"z")])
        .encode(|chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert!(
        SstRun::decode(&mut bytes.as_slice()).is_err(),
        "overlapping files"
    );

    let extents = SstRun {
        seg_extents: BTreeMap::from([(1, 10), (2, 20)]),
        ..Default::default()
    };
    bytes.clear();
    extents
        .encode(|chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert_eq!(SstRun::decode(&mut bytes.as_slice()).unwrap(), extents);
    let second = bytes.len() - 12;
    bytes[second] = 1;
    assert!(
        SstRun::decode(&mut bytes.as_slice()).is_err(),
        "a segment listed twice"
    );
}

const KILL_DIR: &str = "ETHREX_HISTORY_RUNS_KILL_DIR";
const KILL_KEYS: u64 = 700;

/// What round `round` of the writer below does to `model`, and to `tx` if it is given.
fn kill_round(round: u64, model: &mut Model, mut tx: Option<&mut dyn StorageWriteBatch>) {
    let mut random = Random(round.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    for _ in 0..12 {
        let n = random.below(KILL_KEYS);
        match random.below(12) {
            0 => {
                if let Some(tx) = &mut tx {
                    tx.delete_range(TABLE, &key(n), &key(n + 9)).unwrap();
                }
                model.retain(|k, _| *k < key(n) || *k >= key(n + 9));
            }
            1 | 2 => {
                if let Some(tx) = &mut tx {
                    tx.delete(TABLE, &key(n)).unwrap();
                }
                model.remove(&key(n));
            }
            size => {
                let value = [round.to_be_bytes().as_slice(), &vec![1; size as usize * 9]].concat();
                if let Some(tx) = &mut tx {
                    tx.put(TABLE, &key(n), &value).unwrap();
                }
                model.insert(key(n), value);
            }
        }
    }
    if let Some(tx) = &mut tx {
        tx.put(CHAIN_DATA, b"round", &round.to_be_bytes()).unwrap();
    }
}

/// Not a test of its own: the process the test below kills.
#[test]
#[ignore = "child process of killed_writers_keep_every_acknowledged_round"]
fn kill_child() {
    let Some(dir) = std::env::var_os(KILL_DIR) else {
        return;
    };
    let db = open(Path::new(&dir));
    let last = db.begin_read().unwrap().get(CHAIN_DATA, b"round").unwrap();
    let mut round = last.map_or(0, |bytes| u64::from_be_bytes(bytes.try_into().unwrap()));
    loop {
        round += 1;
        let mut tx = db.begin_write().unwrap();
        kill_round(round, &mut BTreeMap::new(), Some(tx.as_mut()));
        tx.commit().unwrap();
        if round % 7 == 0 {
            db.sync_wal().unwrap();
        }
        println!("round {round}");
    }
}

#[test]
fn killed_writers_keep_every_acknowledged_round() {
    let dir = tempfile::tempdir().unwrap();
    let mut model = BTreeMap::new();
    let (mut applied, mut merging) = (0, 0);
    for kill in 0..40u64 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture", "--test-threads=1"])
            .arg("backend::pure_rust_history::run_tests::kill_child")
            .env(KILL_DIR, dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut acknowledged = applied;
        let mut left = 30 + kill * 17 % 90;
        while left > 0 {
            let line = lines.next().expect("the writer stopped by itself").unwrap();
            // The test harness prints the first round on the line that names the test.
            if let Some((_, round)) = line.rsplit_once("round ") {
                acknowledged = round.parse().unwrap();
                left -= 1;
            }
        }
        std::thread::sleep(std::time::Duration::from_micros(kill * 137 % 3_000));
        child.kill().unwrap();
        child.wait().unwrap();

        let db = open(dir.path());
        merging += usize::from(runs(&db).iter().any(|run| run.merging > 0));
        let view = db.begin_read().unwrap();
        let stored = view.get(CHAIN_DATA, b"round").unwrap().unwrap();
        let stored = u64::from_be_bytes(stored.try_into().unwrap());
        assert!(
            stored >= acknowledged,
            "round {acknowledged} was lost, {stored} is the last one"
        );
        for round in applied + 1..=stored {
            kill_round(round, &mut model, None);
        }
        applied = stored;
        check(
            view.as_ref(),
            &model,
            KILL_KEYS + 9,
            &format!("kill {kill}"),
        );
    }
    assert!(merging > 0, "no kill left a merge in progress");
}
