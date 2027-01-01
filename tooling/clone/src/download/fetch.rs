//! Fill the archive files with checked chunks, in parallel and across restarts.
use super::{
    arrivals::{Arrivals, is_numbered},
    bad,
    pool::Pool,
    source::{FetchError, Source},
};
use crate::{
    CHUNK,
    bundle::Sidecar,
    digest,
    packing::{DecodeError, Decoded, Packed, decode, slot_at},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::RecvTimeoutError,
    },
    time::{Duration, Instant, SystemTime},
};

const ATTEMPTS: u32 = 8;
const FIRST_DELAY: Duration = Duration::from_millis(500);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// How often written data is sent to the disk, so that little is left to do at the end.
const SYNC_EVERY: Duration = Duration::from_secs(2);
/// The files that are being written. All workers write a file through one handle, because the system
/// may report a failed write only to the handle that was used for it. The handle stays open until the
/// last chunk of the file is done and everything is synced. Chunks are handed out in order, so no
/// more than one file per worker, the next one and the one that is being synced are open.
struct OpenFiles<'a> {
    dir: &'a Path,
    files: &'a [Sidecar],
    sync: fn(&File) -> std::io::Result<()>,
    /// Handles, and how many chunks of the file are not done.
    open: Mutex<HashMap<usize, (Arc<File>, usize)>>,
}

type Handles<'a> = MutexGuard<'a, HashMap<usize, (Arc<File>, usize)>>;

impl OpenFiles<'_> {
    fn lock(&self) -> Result<Handles<'_>> {
        self.open.lock().map_err(|_| anyhow!("worker panicked"))
    }

    /// The handle for one chunk of a file. [`Self::finish`] has to follow.
    fn get(&self, index: usize) -> Result<Arc<File>> {
        let mut open_files = self.lock()?;
        if let Some((file, _)) = open_files.get(&index) {
            return Ok(file.clone());
        }
        let entry = &self.files[index];
        let file = Arc::new(open(self.dir, &entry.name)?);
        open_files.insert(index, (file.clone(), entry.chunks.len()));
        Ok(file)
    }

    /// A chunk is written, or was there already. The last one of a file completes it.
    fn finish(&self, index: usize) -> Result<()> {
        let mut open_files = self.lock()?;
        let Some((_, left)) = open_files.get_mut(&index) else {
            return Err(anyhow!("a file was closed too early"));
        };
        *left -= 1;
        if *left > 0 {
            return Ok(());
        }
        let file = open_files.remove(&index);
        drop(open_files);
        file.map_or(Ok(()), |(file, _)| self.sync_one(index, &file))
    }

    /// Sync what is written of the files that are not complete.
    fn sync(&self) -> Result<()> {
        let all: Vec<_> = self.lock()?.keys().copied().collect();
        for index in all {
            // One at a time: workers may complete these files and open others meanwhile.
            let file = self.lock()?.get(&index).map(|(file, _)| file.clone());
            if let Some(file) = file {
                self.sync_one(index, &file)?;
            }
        }
        Ok(())
    }

    fn sync_one(&self, index: usize, file: &File) -> Result<()> {
        (self.sync)(file).with_context(|| format!("write {}", self.files[index].name))
    }
}

/// Stops the others if a worker panics. What it was busy with stays undone, and they would wait for it.
struct StopOnPanic<'a>(&'a AtomicBool);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether nobody needs the result any more.
pub(super) trait Stop: Sync {
    fn is_set(&self) -> bool;
}

impl Stop for AtomicBool {
    fn is_set(&self) -> bool {
        self.load(Ordering::Relaxed)
    }
}

/// For a chunk that is fetched again: it may get its hashes meanwhile.
struct Replacement<'a> {
    stop: &'a AtomicBool,
    pool: &'a Pool,
    number: usize,
}

impl Stop for Replacement<'_> {
    fn is_set(&self) -> bool {
        self.stop.is_set() || !self.pool.is_waiting(self.number)
    }
}

/// Run `work` until it succeeds, retrying what may pass, but never waiting beyond `until`.
pub(super) fn with_retry<T>(
    name: &str,
    stop: &dyn Stop,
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
        if !err.retry || attempt == ATTEMPTS || stop.is_set() || late {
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
        while Instant::now() < end && !stop.is_set() {
            std::thread::sleep(
                end.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
        }
        if stop.is_set() {
            return Err(FetchError {
                message: format!("{name}: {} (given up)", err.message),
                ..err
            });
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
    stop: &dyn Stop,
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
    stop: &dyn Stop,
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

pub(super) struct Chunk<'a> {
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
    /// For the chunks of the first file, the objects with hashes that the others leave out, if they do.
    pub(super) hashes: &'a [Packed],
    /// The table of common slot hashes, one after the other.
    pub(super) slots: Vec<u8>,
    /// Where chunks get their hashes from the check that runs beside the download. Without it, all
    /// hashes are fetched.
    pub(super) pool: Option<&'a Pool>,
}

/// How long the last chunks may wait for the check to compute their hashes before these are fetched.
/// Unit tests count what is fetched, also on a slow machine.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 2 });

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

pub(super) fn open(dir: &Path, name: &str) -> Result<File> {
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
    arrivals: Option<&Arrivals>,
) -> Result<()> {
    let sync = File::sync_data;
    download_with(source, dir, files, smaller, jobs, limit, sync, arrivals)
}

/// Bring every file to its exact contents. Chunks that are already right are kept. A worker fetches,
/// checks, decodes and writes one chunk at a time, so all of this overlaps. `arrivals` gives the order
/// and hears of every chunk that is there. The caller has to end it.
#[allow(clippy::too_many_arguments)]
pub(super) fn download_with(
    source: &dyn Source,
    dir: &Path,
    files: &[Sidecar],
    smaller: Option<&Smaller<'_>>,
    jobs: usize,
    limit: Option<Duration>,
    sync: fn(&File) -> std::io::Result<()>,
    arrivals: Option<&Arrivals>,
) -> Result<()> {
    for entry in files {
        let file = open(dir, &entry.name)?;
        if file.metadata()?.len() > entry.bytes {
            file.set_len(entry.bytes)?;
            sync(&file)?;
        }
    }
    let chunks = chunks(files);
    let total: u64 = files.iter().map(|entry| entry.bytes).sum();
    let stop = AtomicBool::new(false);
    let in_order;
    let arrivals = match arrivals {
        Some(arrivals) => arrivals,
        None => {
            in_order = Arrivals::new(files, "");
            &in_order
        }
    };
    ensure!(is_numbered(&chunks, arrivals), "another list of chunks");
    let (done, fetched) = (AtomicU64::new(0), AtomicU64::new(0));
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let spent = Spent::default();
    let open_files = OpenFiles {
        dir,
        files,
        sync,
        open: Mutex::default(),
    };
    let pool = smaller.and_then(|smaller| smaller.pool);
    let write = |chunk: &Chunk<'_>, data: Option<&[u8]>| -> Result<()> {
        let file = open_files.get(chunk.file)?;
        if let Some(data) = data {
            count(&spent.writing, || file.write_all_at(data, chunk.offset))
                .with_context(|| format!("write {}", files[chunk.file].name))?;
        }
        drop(file);
        open_files.finish(chunk.file)?;
        done.fetch_add(chunk.len, Ordering::Relaxed);
        Ok(())
    };
    let get = |chunk: &Chunk<'_>, complete, stop: &dyn Stop| {
        let (data, bytes) = get_chunk(source, chunk, smaller, complete, stop, &spent)?;
        fetched.fetch_add(bytes, Ordering::Relaxed);
        anyhow::Ok(data)
    };
    // Bring a chunk to the disk, or into the pool.
    let work = |number: usize| -> Result<()> {
        let chunk = &chunks[number];
        if is_present(&*open_files.get(chunk.file)?, chunk)? {
            write(chunk, None)?;
        } else {
            let pool = pool.filter(|pool| chunk.file == 0 && pool.reserve(number));
            let Decoded {
                chunk: data,
                missing,
            } = get(chunk, pool.is_none(), &stop)?;
            if let (Some(pool), false) = (pool, missing.is_empty()) {
                pool.hold(number, data, missing);
                return Ok(());
            }
            if let Some(pool) = pool {
                pool.release();
            }
            write(chunk, Some(&data))?;
        }
        arrivals.arrived(number);
        Ok(())
    };
    // Write a chunk that has got its hashes.
    let complete = |number: usize, data: Vec<u8>| -> Result<()> {
        let chunk = &chunks[number];
        if count(&spent.decoding, || digest(&data)) != chunk.id {
            // Its objects are what the manifest names, so the publisher's hashes do not fit the accounts.
            return Err(bad("the Merkle hashes of the state do not follow from it"));
        }
        write(chunk, Some(&data))?;
        arrivals.arrived(number);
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
                    let _stop = StopOnPanic(&stop);
                    let mut idle = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        let result = if let Some((number, data)) = pool.and_then(Pool::ready) {
                            complete(number, data)
                        } else if let Some(number) = arrivals.next() {
                            work(number)
                        } else if let Some(pool) = pool.filter(|pool| !pool.is_empty()) {
                            // Only the check still has something to do. It may also have ended.
                            let patient = !pool.is_closed();
                            if patient && idle.elapsed() < PATIENCE {
                                std::thread::sleep(Duration::from_millis(5));
                                continue;
                            }
                            match pool.last() {
                                Some(number) => match get(
                                    &chunks[number],
                                    true,
                                    &Replacement {
                                        stop: &stop,
                                        pool,
                                        number,
                                    },
                                ) {
                                    Ok(data) => {
                                        let result = pool.replace(number, data.chunk);
                                        result.map_err(|err| bad(format!("{err:#}")))
                                    }
                                    // It has got its hashes meanwhile, so nobody needs this any more.
                                    Err(_) if !pool.is_waiting(number) => Ok(()),
                                    Err(err) => Err(err),
                                },
                                None => {
                                    std::thread::sleep(Duration::from_millis(5));
                                    continue;
                                }
                            }
                        } else {
                            break;
                        };
                        if let Err(err) = result {
                            fail(err);
                        }
                        idle = Instant::now();
                    }
                })
            })
            .collect();
        let (finished, wake) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            // Completed files are synced by the workers. After a failure some are not complete.
            loop {
                let ended = !matches!(
                    wake.recv_timeout(SYNC_EVERY),
                    Err(RecvTimeoutError::Timeout)
                );
                if let Err(err) = sync() {
                    fail(err);
                }
                if ended {
                    break;
                }
            }
        });
        let (start, mut reported) = (Instant::now(), Instant::now());
        while !workers.iter().all(|worker| worker.is_finished()) {
            std::thread::sleep(Duration::from_millis(50));
            // Workers may still be busy with something that nobody needs any more.
            if limit.is_some_and(|limit| start.elapsed() > limit)
                && done.load(Ordering::Relaxed) < total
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
                let waiting = pool.map_or(0, Pool::held);
                eprintln!(
                    "clone: {:.1} of {:.1} GB ready, {:.1} GB wait for hashes, {:.0} MB/s",
                    done / 1e9,
                    total as f64 / 1e9,
                    waiting as f64 / 1e9,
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
    if let Some(pool) = pool {
        eprintln!(
            "clone: at most {:.1} GB waited for hashes",
            pool.most() as f64 / 1e9
        );
    }
    Ok(())
}

/// The checked contents of a chunk, and how many bytes were fetched for it. If it need not be
/// `complete`, it can lack Merkle hashes. Then it is not checked yet.
fn get_chunk(
    source: &dyn Source,
    chunk: &Chunk<'_>,
    smaller: Option<&Smaller<'_>>,
    complete: bool,
    stop: &dyn Stop,
    spent: &Spent,
) -> Result<(Decoded, u64)> {
    let get = |id: &str, bytes: u64| {
        count(&spent.fetching, || {
            get_hashed(source, id, bytes, Some(bytes), stop)
        })
    };
    let Some(smaller) = smaller else {
        let whole = Decoded {
            chunk: get(chunk.id, chunk.len)?,
            missing: Vec::new(),
        };
        return Ok((whole, chunk.len));
    };
    let Packed(id, bytes) = &smaller.objects[chunk.file][chunk.index];
    let object = get(id, *bytes)?;
    let hashes = match chunk.file {
        0 if complete => smaller.hashes.get(chunk.index),
        _ => None,
    };
    let bytes = bytes + hashes.map_or(0, |Packed(_, bytes)| *bytes);
    let hashes = match hashes {
        // Nobody needs the rest any more.
        Some(_) if stop.is_set() => return Err(anyhow!("the download was stopped")),
        Some(Packed(id, bytes)) => Some(get(id, *bytes)?),
        None => None,
    };
    let data = count(&spent.decoding, || {
        let slot = |place: usize| slot_at(&smaller.slots, place);
        let len = chunk.len as usize;
        let decoded = decode(&object, hashes.as_deref(), chunk.offset, len, &slot)?;
        let is_right = match decoded.missing.is_empty() {
            true => digest(&decoded.chunk) == chunk.id,
            false => !complete,
        };
        is_right.then_some(decoded).ok_or(DecodeError::Invalid)
    });
    match data {
        Ok(data) => Ok((data, bytes)),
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
