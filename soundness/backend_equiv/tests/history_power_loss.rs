//! Deterministic lost-write images. A process kill alone leaves the page cache intact.
//! Keep the acknowledged prefix, then lose arbitrary tails of the next atomic WAL batch.
#![cfg(unix)]
use ethrex_storage::{
    api::{
        StorageBackend,
        tables::{BODIES, MISC_VALUES},
    },
    backend::pure_rust_history::EthrexDbChainHistory,
};
use std::{fs, path::Path};

fn commit(db: &EthrexDbChainHistory, n: u8) {
    let mut batch = db.begin_write().expect("start batch");
    batch.put(BODIES, b"body", &[n; 4096]).expect("write body");
    batch.put(MISC_VALUES, b"tip", &[n]).expect("write tip");
    if n == 1 {
        batch
            .put(MISC_VALUES, b"old", b"keep")
            .expect("seed old value")
    } else {
        batch.delete(MISC_VALUES, b"old").expect("delete old value")
    }
    batch.commit().expect("commit history batch");
}

fn verify(dir: &Path, n: u8) {
    let db = EthrexDbChainHistory::open(dir, 1 << 20).expect("reopen recovered history");
    let view = db.begin_read().expect("read recovered history");
    assert_eq!(
        view.get(BODIES, b"body").expect("read recovered body"),
        Some(vec![n; 4096])
    );
    assert_eq!(
        view.get(MISC_VALUES, b"tip").expect("read recovered tip"),
        Some(vec![n])
    );
    assert_eq!(
        view.get(MISC_VALUES, b"old").expect("read old value"),
        (n == 1).then(|| b"keep".to_vec())
    );
    db.sync_wal().expect("sync recovered WAL");
}

fn cycles(count: usize) {
    let source = tempfile::tempdir().expect("create source");
    let db = EthrexDbChainHistory::open(source.path(), 1 << 20).expect("open source");
    let history = source.path().join("chain_history");
    let wal = history.join("wal-000000.log");
    commit(&db, 1);
    db.sync_wal().expect("sync acknowledged prefix");
    let prefix = fs::metadata(&wal).expect("measure prefix").len();
    commit(&db, 2);
    let frame = fs::metadata(&wal).expect("measure second frame").len() - prefix;
    assert!(frame > 0);
    for i in 0..count {
        let image = tempfile::tempdir().expect("create recovery image");
        let dst = image.path().join("chain_history");
        fs::create_dir(&dst).expect("create image directory");
        for entry in fs::read_dir(&history).expect("enumerate source") {
            let entry = entry.expect("read directory entry");
            fs::copy(entry.path(), dst.join(entry.file_name())).expect("copy history file");
        }
        let retained = match i {
            0 => 0,
            1 => frame,
            2 => frame - 1,
            _ => (i as u64 * 7919) % (frame + 1),
        };
        fs::OpenOptions::new()
            .write(true)
            .open(dst.join("wal-000000.log"))
            .expect("open copied WAL")
            .set_len(prefix + retained)
            .expect("truncate copied WAL");
        let expected = if retained == frame { 2 } else { 1 };
        verify(image.path(), expected);
        verify(image.path(), expected);
        let recovered =
            EthrexDbChainHistory::open(image.path(), 1 << 20).expect("reopen for follow-up write");
        commit(&recovered, 3);
        recovered.sync_wal().expect("sync follow-up write");
        drop(recovered);
        verify(image.path(), 3);
    }
}
#[test]
fn torn_batch_recovery() {
    cycles(16)
}
#[test]
#[ignore = "extended power-loss matrix"]
fn thousand_power_loss_cycles() {
    cycles(1000)
}

#[test]
#[ignore = "subprocess dispatcher"]
fn history_writer() {
    use std::io::Write;
    let Some(path) = std::env::var_os("ETHREX_TEST_HISTORY_CHILD") else {
        return;
    };
    let db = EthrexDbChainHistory::open(Path::new(&path), 1 << 20).expect("open child history");
    commit(&db, 1);
    db.sync_wal().expect("sync child prefix");
    println!("durable");
    std::io::stdout().flush().expect("announce durable commit");
    commit(&db, 2);
    loop {
        std::thread::park();
    }
}

#[test]
#[ignore = "extended process crash matrix"]
fn thousand_sigkill_cycles() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::process::ExitStatusExt,
        process::{Command, Stdio},
    };
    for cycle in 0..1000 {
        let dir = tempfile::tempdir().expect("create crash directory");
        let mut child = Command::new(std::env::current_exe().expect("locate test executable"))
            .args(["--exact", "history_writer", "--ignored", "--nocapture"])
            .env("ETHREX_TEST_HISTORY_CHILD", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn writer");
        let ready = BufReader::new(child.stdout.take().expect("capture writer output"))
            .lines()
            .any(|line| line.expect("read writer output").contains("durable"));
        if cycle % 2 == 1 {
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        child.kill().expect("kill writer");
        let status = child.wait().expect("reap writer");
        assert!(
            ready && status.signal() == Some(9),
            "cycle {cycle}: {status}"
        );
        let db = EthrexDbChainHistory::open(dir.path(), 1 << 20).expect("recover after SIGKILL");
        let tip = db
            .begin_read()
            .expect("read recovered snapshot")
            .get(MISC_VALUES, b"tip")
            .expect("read tip")
            .expect("durable tip missing");
        assert!(tip == [1] || tip == [2]);
        drop(db);
        verify(dir.path(), tip[0]);
        verify(dir.path(), tip[0]);
    }
}
