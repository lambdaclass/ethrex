//! Fill the archive files with checked chunks, in parallel and across restarts.
use super::{
    bad,
    source::{FetchError, Source},
};
use crate::{
    CHUNK,
    bundle::Sidecar,
    digest,
    packing::{DecodeError, Packed, decode, slot_at},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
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
/// Files that may be open before the idle ones are synced and closed.
const MAX_OPEN: usize = 64;

/// A file that all workers write through one handle. The system may report a failed write only to
/// the handle that was used for it, so the same one is also synced before it is closed.
struct Shared {
    file: File,
    unsynced: AtomicBool,
}

/// The files that are being written.
struct OpenFiles<'a> {
    dir: &'a Path,
    files: &'a [Sidecar],
    sync: fn(&File) -> std::io::Result<()>,
    open: Mutex<HashMap<usize, Arc<Shared>>>,
}

type Handles<'a> = MutexGuard<'a, HashMap<usize, Arc<Shared>>>;

impl OpenFiles<'_> {
    fn lock(&self) -> Result<Handles<'_>> {
        self.open.lock().map_err(|_| anyhow!("worker panicked"))
    }

    fn get(&self, index: usize) -> Result<Arc<Shared>> {
        if self.lock()?.len() >= MAX_OPEN {
            self.sync()?;
        }
        let mut open_files = self.lock()?;
        if let Some(file) = open_files.get(&index) {
            return Ok(file.clone());
        }
        let file = Arc::new(Shared {
            file: open(self.dir, &self.files[index].name)?,
            unsynced: AtomicBool::new(false),
        });
        open_files.insert(index, file.clone());
        Ok(file)
    }

    /// Sync everything written so far, and close files that nobody uses any more.
    fn sync(&self) -> Result<()> {
        let all: Vec<_> = {
            let open_files = self.lock()?;
            let files = open_files.iter();
            files.map(|(index, file)| (*index, file.clone())).collect()
        };
        for (index, file) in all {
            if file.unsynced.swap(false, Ordering::AcqRel) {
                (self.sync)(&file.file)
                    .with_context(|| format!("write {}", self.files[index].name))?;
            }
        }
        // Workers mark a file before they let go of it.
        self.lock()?
            .retain(|_, file| Arc::strong_count(file) > 1 || file.unsynced.load(Ordering::Acquire));
        Ok(())
    }
}

/// Run `work` until it succeeds, retrying what may pass, but never waiting beyond `until`.
pub(super) fn with_retry<T>(
    name: &str,
    stop: &AtomicBool,
    until: Option<Instant>,
    work: impl Fn() -> Result<T, FetchError>,
) -> Result<T, FetchError> {
    let mut delay = FIRST_DELAY;
    for attempt in 1.. {
        let err = match work() {
            Ok(result) => return Ok(result),
            Err(err) => err,
        };
        // Spread workers out so that they do not return together.
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |now| now.subsec_nanos());
        let wait = delay.mul_f64(0.5 + f64::from(nanos % 1_000) / 2_000.0);
        let end = Instant::now() + err.after.unwrap_or(wait);
        let late = until.is_some_and(|until| end >= until);
        if !err.retry || attempt == ATTEMPTS || stop.load(Ordering::Relaxed) || late {
            let late = if err.retry && late {
                ", out of time"
            } else {
                ""
            };
            return Err(FetchError {
                message: format!("{name}: {} (attempt {attempt}{late})", err.message),
                ..err
            });
        }
        // Workers whose download was given up must not hold it.
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(
                end.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
        }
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
    with_retry(name, stop, source.deadline(), || {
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
pub(super) struct Smaller<'a> {
    /// Objects for the chunks of each file.
    pub(super) objects: &'a [Vec<Packed>],
    /// The table of common slot hashes, one after the other.
    pub(super) slots: Vec<u8>,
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

pub(super) fn download(
    source: &dyn Source,
    dir: &Path,
    files: &[Sidecar],
    smaller: Option<&Smaller<'_>>,
    jobs: usize,
    limit: Option<Duration>,
) -> Result<()> {
    download_with(source, dir, files, smaller, jobs, limit, File::sync_data)
}

/// Bring every file to its exact contents. Chunks that are already right are kept. A worker fetches,
/// checks, decodes and writes one chunk at a time, so all of this overlaps.
pub(super) fn download_with(
    source: &dyn Source,
    dir: &Path,
    files: &[Sidecar],
    smaller: Option<&Smaller<'_>>,
    jobs: usize,
    limit: Option<Duration>,
    sync: fn(&File) -> std::io::Result<()>,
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
    let open_files = OpenFiles {
        dir,
        files,
        sync,
        open: Mutex::default(),
    };
    let work = |chunk: &Chunk<'_>| -> Result<()> {
        let shared = open_files.get(chunk.file)?;
        let file = &shared.file;
        if !is_present(file, chunk)? {
            let (data, bytes) = get_chunk(source, chunk, smaller, &stop, &spent)?;
            count(&spent.writing, || file.write_all_at(&data, chunk.offset))
                .with_context(|| format!("write {}", files[chunk.file].name))?;
            shared.unsynced.store(true, Ordering::Release);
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
    let sync = || open_files.sync();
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
            if limit.is_some_and(|limit| start.elapsed() > limit)
                && !stop.swap(true, Ordering::Relaxed)
                && let Ok(mut slot) = failure.lock()
            {
                slot.get_or_insert(anyhow!("the download takes too long"));
            }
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
    smaller: Option<&Smaller<'_>>,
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
        let slot = |place: usize| slot_at(&smaller.slots, place);
        decode(&object, chunk.offset, chunk.len as usize, &slot)
    });
    match data {
        Ok(data) if digest(&data) == chunk.id => Ok((data, *bytes)),
        // Not the snapshot's fault. Another version of this program can go on with it.
        Err(err @ DecodeError::UnknownCoding(_)) => Err(anyhow!("object {id}: {err}")),
        // The object is what the manifest names, so fetching it again would not help.
        _ => Err(bad(format!("object {id} does not hold its chunk"))),
    }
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
