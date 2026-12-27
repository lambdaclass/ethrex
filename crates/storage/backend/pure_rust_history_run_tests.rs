//! Sorted runs of the history index: merges in steps, the cost of rewriting rows, manifests of
//! the previous version, and kills at any point.

use std::io::{BufRead as _, BufReader};
use std::ops::Range;
use std::process::{Command, Stdio};

use super::*;

/// Memtable rows in these tests. One merge step reads 16 times as many.
const FLUSH_ROWS: usize = 16;
const TABLE: &str = HEADERS;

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

fn check(view: &dyn StorageReadView, model: &BTreeMap<Vec<u8>, Vec<u8>>, keys: u64, context: &str) {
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
        let mut old: Option<(Arc<dyn StorageReadView>, BTreeMap<Vec<u8>, Vec<u8>>)> = None;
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
                0 => db.flush().unwrap(),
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

/// The rows written per row stored follow the number of levels, and no flush writes more than a
/// bounded number of them.
#[test]
fn rows_are_rewritten_once_per_level_and_no_commit_merges_everything() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut seen = HashSet::new();
    let (mut rewritten, mut most) = (0u64, 0u64);
    let flushes = 4_096u64;
    let mut random = Random(7);
    for _ in 0..flushes {
        let mut tx = db.begin_write().unwrap();
        for _ in 0..FLUSH_ROWS {
            let key = [random.below(u64::MAX), random.below(u64::MAX)].map(u64::to_be_bytes);
            tx.put(TABLE, &key.concat(), b"value").unwrap();
        }
        tx.commit().unwrap();
        let written: u64 = runs(&db)
            .iter()
            .flat_map(|run| run.files.clone())
            .filter(|file| seen.insert(file.sst_id))
            .map(|file| file.entry_count)
            .sum();
        rewritten += written;
        most = most.max(written);
    }
    let rows = flushes * FLUSH_ROWS as u64;
    let levels = u64::from(runs(&db).last().unwrap().level) + 1;
    assert!(levels <= 7, "{levels} levels for 4^6 flushes");
    assert!(
        rewritten <= rows * levels,
        "{rewritten} rows written for {rows} rows"
    );
    // Two steps, the second one started within the budget, and the flushed rows.
    let step = (FLUSH_ROWS * MERGE_STEP_MEMTABLES) as u64;
    assert!(
        most <= 2 * step + FLUSH_ROWS as u64,
        "{most} rows written by one commit"
    );
    // Merges keep up: a level has the runs waiting for the next merge and those being merged.
    let count = runs(&db).len() as u64;
    assert!(count <= levels * 2 * 4, "{count} runs");
}

/// `index` the way version 3 wrote it: a flat list of files that each carry their extents.
fn v3_manifest(index: &IndexState, writer: &WriterState) -> Vec<u8> {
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
                out.extend_from_slice(&(run.seg_extents.len() as u32).to_le_bytes());
                for (seg_id, end) in &run.seg_extents {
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
    let written = {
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
        let index = db.inner.index.read().unwrap().clone();
        let bytes = v3_manifest(&index, &db.inner.writer.lock().unwrap());
        drop(db);
        fs::write(&manifest, bytes).unwrap();
        written
    };

    let v3 = fs::read(&manifest).unwrap();
    let decoded = decode_manifest(&v3).unwrap().0;
    let again = decode_manifest(&v3).unwrap().0;
    assert_eq!(decoded.tables, again.tables, "migration is deterministic");
    let migrated = &decoded.tables[0].runs;
    let files = |runs: &[Arc<SstRun>]| runs.iter().map(|r| r.files.clone()).collect::<Vec<_>>();
    assert_eq!(files(migrated), files(&written));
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
    for round in 0..900u64 {
        let mut tx = db.begin_write().unwrap();
        for n in 0..20 {
            tx.put(TABLE, &key(4_000 + round * 20 + n), b"new").unwrap();
            model.insert(key(4_000 + round * 20 + n), b"new".to_vec());
        }
        tx.commit().unwrap();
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
    let output = || run(1, 2, None, &[file(2, b"a", b"l")]);
    check(vec![input(), input(), output()]).unwrap();
    check(vec![
        run(0, 0, None, &[]),
        input(),
        input(),
        output(),
        run(1, 0, None, &[]),
    ])
    .unwrap();
    for broken in [
        vec![input(), output()],
        vec![input(), input()],
        vec![input(), run(0, 0, Some(b"n"), &[]), output()],
        vec![input(), run(0, 0, None, &[]), output()],
        vec![
            input(),
            run(0, 0, Some(b"m"), &[file(3, b"a", b"c")]),
            output(),
        ],
        vec![input(), input(), run(1, 2, None, &[file(2, b"a", b"m")])],
        vec![run(1, 0, None, &[]), run(0, 0, None, &[])],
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
    assert!(SstRun::decode(&mut bytes.as_slice()).is_err());
}

const KILL_DIR: &str = "ETHREX_HISTORY_RUNS_KILL_DIR";
const KILL_KEYS: u64 = 700;

/// What round `round` of the writer below does to `model`, and to `tx` if it is given.
fn kill_round(
    round: u64,
    model: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    mut tx: Option<&mut dyn StorageWriteBatch>,
) {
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
