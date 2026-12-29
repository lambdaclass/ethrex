//! Fill the archive files with checked chunks, in parallel and across restarts.
use super::{
    bad,
    source::{FetchError, Source},
};
use crate::{
    CHUNK,
    bundle::Sidecar,
    digest,
    packing::{Packed, SlotHash, decode},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::RecvTimeoutError,
    },
    time::{Duration, Instant, SystemTime},
};

const ATTEMPTS: u32 = 8;
const FIRST_DELAY: Duration = Duration::from_millis(500);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// How often written data is sent to the disk, so that little is left to do at the end.
const SYNC_EVERY: Duration = Duration::from_secs(2);
/// Files that may be open at a time only because their data is not synced yet.
const MAX_UNSYNCED: usize = 64;

/// Files with data that may not be on the disk yet. The system reports a failed write to handles that
/// were open at the time, so each file keeps the handle it was written with until it is synced.
#[derive(Default)]
struct Unsynced(Mutex<HashMap<usize, File>>);

impl Unsynced {
    /// Take over a file after a write to it.
    fn add(&self, index: usize, file: File) -> Result<()> {
        let mut files = self.0.lock().map_err(|_| anyhow!("worker panicked"))?;
        // An older handle also sees everything that happens to the file from then on.
        if !files.contains_key(&index) && files.len() >= MAX_UNSYNCED {
            drop(files);
            return Ok(file.sync_data()?);
        }
        files.entry(index).or_insert(file);
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        let files = self.0.lock().map_err(|_| anyhow!("worker panicked"))?;
        let files = std::mem::take(&mut *{ files });
        files
            .into_values()
            .try_for_each(|file| Ok(file.sync_data()?))
    }
}

/// Run `work` until it succeeds, retrying what may pass.
pub(super) fn with_retry<T>(
    name: &str,
    stop: &AtomicBool,
    work: impl Fn() -> Result<T, FetchError>,
) -> Result<T, FetchError> {
    let mut delay = FIRST_DELAY;
    for attempt in 1.. {
        let err = match work() {
            Ok(result) => return Ok(result),
            Err(err) => err,
        };
        if !err.retry || attempt == ATTEMPTS || stop.load(Ordering::Relaxed) {
            return Err(FetchError {
                message: format!("{name}: {} (attempt {attempt})", err.message),
                ..err
            });
        }
        // Spread workers out so that they do not return together.
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |now| now.subsec_nanos());
        let wait = delay.mul_f64(0.5 + f64::from(nanos % 1_000) / 2_000.0);
        std::thread::sleep(err.after.unwrap_or(wait));
        delay = (delay * 2).min(MAX_DELAY);
    }
    unreachable!("the loop returns")
}

/// Fetch one object. `check` sees the bytes before they are accepted.
pub(super) fn get_with_retry(
    source: &dyn Source,
    name: &str,
    limit: u64,
    stop: &AtomicBool,
    check: impl Fn(&[u8]) -> Result<(), FetchError>,
) -> Result<Vec<u8>, FetchError> {
    with_retry(name, stop, || {
        let data = source.get(name, limit)?;
        check(&data).map(|()| data)
    })
}

/// Fetch an object whose name is the hash of its contents.
pub(super) fn get_hashed(
    source: &dyn Source,
    id: &str,
    limit: u64,
    exact: Option<u64>,
    stop: &AtomicBool,
) -> Result<Vec<u8>, FetchError> {
    get_with_retry(source, id, limit, stop, |data| {
        if exact.is_some_and(|len| data.len() as u64 != len) {
            Err(FetchError::retry(format!("{} bytes received", data.len())))
        } else if digest(data) != id {
            Err(FetchError::retry("corrupt data received"))
        } else {
            Ok(())
        }
    })
}

struct Chunk<'a> {
    file: usize,
    /// Number of the chunk in its file.
    index: usize,
    offset: u64,
    len: u64,
    id: &'a str,
}

/// Where to get chunks that are not stored as they are.
pub(super) struct Smaller {
    /// Objects for the chunks of each file.
    pub(super) objects: Vec<Vec<Packed>>,
    /// The table of common slot hashes.
    pub(super) slots: Vec<SlotHash>,
}

/// Time that all workers together spent on each step, in nanoseconds.
#[derive(Default)]
struct Spent {
    fetching: AtomicU64,
    decoding: AtomicU64,
    writing: AtomicU64,
}

fn count<T>(total: &AtomicU64, work: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = work();
    total.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    result
}

fn chunks(files: &[Sidecar]) -> Vec<Chunk<'_>> {
    let mut all = Vec::new();
    for (file, entry) in files.iter().enumerate() {
        for (index, id) in entry.chunks.iter().enumerate() {
            let offset = index as u64 * CHUNK as u64;
            all.push(Chunk {
                file,
                index,
                offset,
                len: (entry.bytes - offset).min(CHUNK as u64),
                id,
            });
        }
    }
    all
}

fn is_present(file: &File, chunk: &Chunk<'_>) -> Result<bool> {
    if file.metadata()?.len() < chunk.offset + chunk.len {
        return Ok(false);
    }
    let mut data = vec![0; chunk.len as usize];
    file.read_exact_at(&mut data, chunk.offset)?;
    Ok(digest(&data) == chunk.id)
}

fn open(dir: &Path, name: &str) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(dir.join(name))
        .with_context(|| format!("open {name}"))
}

/// Bytes of `files` that `dir` does not hold yet, by size alone.
pub(super) fn missing_bytes(dir: &Path, files: &[Sidecar]) -> u64 {
    use std::os::unix::fs::MetadataExt;
    files
        .iter()
        .map(|entry| {
            let present = fs::symlink_metadata(dir.join(&entry.name))
                .map_or(0, |meta| meta.blocks().saturating_mul(512));
            entry.bytes.saturating_sub(present)
        })
        .sum()
}

/// Bring every file to its exact contents. Chunks that are already right are kept. A worker fetches,
/// checks, decodes and writes one chunk at a time, so all of this overlaps.
pub(super) fn download(
    source: &dyn Source,
    dir: &Path,
    files: &[Sidecar],
    smaller: Option<&Smaller>,
    jobs: usize,
) -> Result<()> {
    for entry in files {
        let file = open(dir, &entry.name)?;
        if file.metadata()?.len() > entry.bytes {
            file.set_len(entry.bytes)?;
        }
    }
    let chunks = chunks(files);
    let total: u64 = files.iter().map(|entry| entry.bytes).sum();
    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let (done, fetched) = (AtomicU64::new(0), AtomicU64::new(0));
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let spent = Spent::default();
    let unsynced = Unsynced::default();
    let work = |chunk: &Chunk<'_>| -> Result<()> {
        let file = open(dir, &files[chunk.file].name)?;
        if !is_present(&file, chunk)? {
            let (data, bytes) = get_chunk(source, chunk, smaller, &stop, &spent)?;
            count(&spent.writing, || file.write_all_at(&data, chunk.offset))
                .with_context(|| format!("write {}", files[chunk.file].name))?;
            unsynced
                .add(chunk.file, file)
                .with_context(|| format!("sync {}", files[chunk.file].name))?;
            fetched.fetch_add(bytes, Ordering::Relaxed);
        }
        done.fetch_add(chunk.len, Ordering::Relaxed);
        Ok(())
    };
    let fail = |err| {
        stop.store(true, Ordering::Relaxed);
        if let Ok(mut slot) = failure.lock() {
            slot.get_or_insert(err);
        }
    };
    let sync = || unsynced.sync().context("write the downloaded files");
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs.min(chunks.len()))
            .map(|_| {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let Some(chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        if let Err(err) = work(chunk) {
                            fail(err);
                        }
                    }
                })
            })
            .collect();
        let (finished, wake) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            // A failed write shows up only here, and only once.
            while let Err(RecvTimeoutError::Timeout) = wake.recv_timeout(SYNC_EVERY) {
                if let Err(err) = sync() {
                    fail(err);
                }
            }
            if let Err(err) = sync() {
                fail(err);
            }
        });
        let (start, mut reported) = (Instant::now(), Instant::now());
        while !workers.iter().all(|worker| worker.is_finished()) {
            std::thread::sleep(Duration::from_millis(50));
            if reported.elapsed() >= Duration::from_secs(10) {
                reported = Instant::now();
                let (done, fetched) = (
                    done.load(Ordering::Relaxed) as f64,
                    fetched.load(Ordering::Relaxed) as f64,
                );
                eprintln!(
                    "clone: {:.1} of {:.1} GB ready, {:.0} MB/s",
                    done / 1e9,
                    total as f64 / 1e9,
                    fetched / 1e6 / start.elapsed().as_secs_f64()
                );
            }
        }
        drop(finished);
    });
    if let Some(err) = failure
        .into_inner()
        .map_err(|_| anyhow!("worker panicked"))?
    {
        return Err(err);
    }
    ensure!(
        done.load(Ordering::Relaxed) == total,
        "download ended early"
    );
    if total == 0 {
        return Ok(());
    }
    eprintln!(
        "clone: {} bytes fetched for {total} bytes of files, less what was already present",
        fetched.load(Ordering::Relaxed)
    );
    let seconds = |nanos: &AtomicU64| nanos.load(Ordering::Relaxed) as f64 / 1e9;
    eprintln!(
        "clone: {jobs} workers together spent {:.1}s fetching, {:.1}s decoding and {:.1}s writing",
        seconds(&spent.fetching),
        seconds(&spent.decoding),
        seconds(&spent.writing)
    );
    Ok(())
}

/// The checked contents of a chunk, and how many bytes were fetched for it.
fn get_chunk(
    source: &dyn Source,
    chunk: &Chunk<'_>,
    smaller: Option<&Smaller>,
    stop: &AtomicBool,
    spent: &Spent,
) -> Result<(Vec<u8>, u64)> {
    let Some(smaller) = smaller else {
        let get = || get_hashed(source, chunk.id, chunk.len, Some(chunk.len), stop);
        return Ok((count(&spent.fetching, get)?, chunk.len));
    };
    let Packed(id, bytes) = &smaller.objects[chunk.file][chunk.index];
    let object = count(&spent.fetching, || {
        get_hashed(source, id, *bytes, Some(*bytes), stop)
    })?;
    let data = count(&spent.decoding, || {
        let slot = |place: usize| smaller.slots.get(place).copied();
        decode(&object, chunk.offset, chunk.len as usize, &slot)
            .filter(|data| digest(data) == chunk.id)
    });
    // The object is what the manifest names, so fetching it again would not help.
    let data = data.ok_or_else(|| bad(format!("object {id} does not hold its chunk")))?;
    Ok((data, *bytes))
}

/// Read a small file that [`download`] completed, and check it again: what it is used for could not
/// tell a damaged disk from a bad snapshot.
pub(super) fn read_back(dir: &Path, file: &Sidecar) -> Result<Vec<u8>> {
    let data = fs::read(dir.join(&file.name))?;
    let ids = data.chunks(CHUNK).map(digest);
    ensure!(
        data.len() as u64 == file.bytes && ids.eq(file.chunks.iter().cloned()),
        "{} changed on disk",
        file.name
    );
    Ok(data)
}

/// Whether the archive still holds exactly what the manifest says.
pub(super) fn is_intact(dir: &Path, files: &[Sidecar]) -> Result<bool> {
    let mut last: Option<(usize, File)> = None;
    for chunk in chunks(files) {
        if last.as_ref().is_none_or(|(index, _)| *index != chunk.file) {
            last = Some((chunk.file, open(dir, &files[chunk.file].name)?));
        }
        if let Some((_, file)) = &last
            && !is_present(file, &chunk)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
