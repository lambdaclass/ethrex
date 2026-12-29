//! Fill the archive files with checked chunks, in parallel and across restarts.
use super::source::{FetchError, Source};
use crate::{CHUNK, bundle::Sidecar, digest};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

const ATTEMPTS: u32 = 8;
const FIRST_DELAY: Duration = Duration::from_millis(500);
const MAX_DELAY: Duration = Duration::from_secs(30);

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
    offset: u64,
    len: u64,
    id: &'a str,
}

fn chunks(files: &[Sidecar]) -> Vec<Chunk<'_>> {
    let mut all = Vec::new();
    for (file, entry) in files.iter().enumerate() {
        for (index, id) in entry.chunks.iter().enumerate() {
            let offset = index as u64 * CHUNK as u64;
            all.push(Chunk {
                file,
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

/// Bring every file to its exact contents. Chunks that are already right are kept.
pub(super) fn download(
    source: &dyn Source,
    dir: &Path,
    files: &[Sidecar],
    jobs: usize,
    limit: Option<Duration>,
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
    let work = |chunk: &Chunk<'_>| -> Result<()> {
        let file = open(dir, &files[chunk.file].name)?;
        if !is_present(&file, chunk)? {
            let data = get_hashed(source, chunk.id, chunk.len, Some(chunk.len), &stop)?;
            file.write_all_at(&data, chunk.offset)
                .with_context(|| format!("write {}", files[chunk.file].name))?;
            fetched.fetch_add(chunk.len, Ordering::Relaxed);
        }
        done.fetch_add(chunk.len, Ordering::Relaxed);
        Ok(())
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs.min(chunks.len()))
            .map(|_| {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let Some(chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        if let Err(err) = work(chunk) {
                            stop.store(true, Ordering::Relaxed);
                            if let Ok(mut slot) = failure.lock() {
                                slot.get_or_insert(err);
                            }
                        }
                    }
                })
            })
            .collect();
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
    eprintln!(
        "clone: {} of {total} bytes fetched, the rest was already present",
        fetched.load(Ordering::Relaxed)
    );
    Ok(())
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
