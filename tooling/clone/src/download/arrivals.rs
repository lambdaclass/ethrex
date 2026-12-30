//! Which chunks of a download are on disk, so that checks can begin before the last one is.
//!
//! A chunk arrives once its hash was right and it is written. Whoever needs one that has not arrived
//! waits for it, and the download fetches those first. Since the whole file is needed in the end,
//! that costs nothing.
use super::{fetch::Chunk, pool::Pool};
use crate::hashes::Pages;
use ethrexdb::{
    AlignedPage, IoError, IoStatsSnapshot, PAGE_SIZE, PageId, PageStore, PosixFileStore, ReadBatch,
    WritePage,
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::CHUNK;

pub(super) struct Arrivals {
    /// Number of the first chunk of a file, and how many it has, by file name.
    files: HashMap<String, (usize, usize)>,
    state: Mutex<State>,
    changed: Condvar,
    /// Everything is there.
    complete: AtomicBool,
    /// Whoever checks has to give up.
    stopped: Arc<AtomicBool>,
}

struct State {
    /// In the order in which nobody waits for one.
    order: VecDeque<usize>,
    wanted: VecDeque<usize>,
    taken: Vec<bool>,
    present: Vec<bool>,
    /// Present, or waiting in the [pool](super::pool).
    readable: Vec<bool>,
    missing: usize,
    /// No more will arrive.
    ended: bool,
}

impl Arrivals {
    /// `last` is the file that is fetched after all others.
    pub(super) fn new(files: &[super::Sidecar], last: &str) -> Self {
        let mut ranges = HashMap::new();
        let (mut first, mut late) = (VecDeque::new(), VecDeque::new());
        let mut count = 0;
        for file in files {
            let chunks = count..count + file.chunks.len();
            ranges.insert(file.name.clone(), (count, file.chunks.len()));
            count = chunks.end;
            if file.name == last {
                late.extend(chunks);
            } else {
                first.extend(chunks);
            }
        }
        first.append(&mut late);
        Self {
            files: ranges,
            state: Mutex::new(State {
                order: first,
                wanted: VecDeque::new(),
                taken: vec![false; count],
                present: vec![false; count],
                readable: vec![false; count],
                missing: count,
                ended: false,
            }),
            changed: Condvar::new(),
            complete: AtomicBool::new(count == 0),
            stopped: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// The next chunk to fetch.
    pub(super) fn next(&self) -> Option<usize> {
        let mut state = self.lock();
        loop {
            let chunk = match state.wanted.pop_front() {
                Some(chunk) => chunk,
                None => state.order.pop_front()?,
            };
            if !std::mem::replace(&mut state.taken[chunk], true) {
                return Some(chunk);
            }
        }
    }

    pub(super) fn arrived(&self, chunk: usize) {
        let mut state = self.lock();
        if !std::mem::replace(&mut state.present[chunk], true) {
            state.missing -= 1;
        }
        state.readable[chunk] = true;
        if state.missing == 0 {
            self.complete.store(true, Ordering::Release);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// A chunk that is not complete yet can be read from the [pool](super::pool).
    pub(super) fn held(&self, chunk: usize) {
        self.lock().readable[chunk] = true;
        self.changed.notify_all();
    }

    /// Number of the first chunk of a file, and how many it has.
    pub(super) fn chunks_of(&self, name: &str) -> Option<(usize, usize)> {
        self.files.get(name).copied()
    }

    /// Have these fetched next.
    pub(super) fn want(&self, chunks: &[usize]) {
        if self.complete.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.lock();
        for &chunk in chunks {
            if !state.taken[chunk] {
                state.wanted.push_back(chunk);
            }
        }
    }

    /// Wait until a chunk is on disk or in the pool, and have it fetched next.
    pub(super) fn wait_readable(&self, chunk: usize) -> io::Result<()> {
        self.wait_for(&[chunk], true, |state, chunk| state.readable[chunk])
    }

    /// Wait until a chunk is on disk.
    pub(super) fn wait_present(&self, chunk: usize) -> io::Result<()> {
        self.wait_with(&[chunk], true)
    }

    /// Let every check that is still reading fail soon.
    pub(super) fn stop(&self) {
        let _state = self.lock();
        self.stopped.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    pub(super) fn stopped(&self) -> &Arc<AtomicBool> {
        &self.stopped
    }

    /// Everything has arrived, or the download has failed.
    pub(super) fn end(&self) {
        self.lock().ended = true;
        self.changed.notify_all();
    }

    /// Ends everything that waits here if this goes away in a panic.
    pub(super) fn guard(&self) -> Guard<'_> {
        Guard(self)
    }

    /// Wait for these, and have them fetched next.
    fn wait(&self, chunks: &[usize]) -> io::Result<()> {
        self.wait_with(chunks, true)
    }

    fn wait_with(&self, chunks: &[usize], next: bool) -> io::Result<()> {
        self.wait_for(chunks, next, |state, chunk| state.present[chunk])
    }

    fn wait_for(
        &self,
        chunks: &[usize],
        next: bool,
        is_there: impl Fn(&State, usize) -> bool,
    ) -> io::Result<()> {
        let stopped = || io::Error::other("the check was stopped");
        if self.stopped.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if self.complete.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut state = self.lock();
        for &chunk in chunks {
            if next && !is_there(&state, chunk) && !state.taken[chunk] {
                state.wanted.push_back(chunk);
            }
        }
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(stopped());
            }
            if chunks.iter().all(|&chunk| is_there(&state, chunk)) {
                return Ok(());
            }
            if state.ended {
                return Err(io::Error::other("the download has ended without this part"));
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|err| err.into_inner());
        }
    }

    /// Wait for all files but this one.
    pub(super) fn wait_for_others(&self, name: &str) -> io::Result<()> {
        let others = self.files.iter().filter(|(file, _)| *file != name);
        let chunks: Vec<usize> = others
            .flat_map(|(_, (first, count))| *first..first + count)
            .collect();
        // They are first in line anyway. Whoever needs one chunk goes before them.
        self.wait_with(&chunks, false)
    }
}

pub(super) struct Guard<'a>(&'a Arrivals);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.end();
        if std::thread::panicking() {
            self.0.stop();
        }
    }
}

/// Reads the pages of a file that is still being downloaded. A page is only read once its chunk has
/// arrived.
pub(super) struct ArrivingPages {
    file: PosixFileStore,
    bytes: u64,
    first: usize,
    arrivals: Arc<Arrivals>,
    /// Has the chunks that are not on disk because they lack hashes. The engine needs none of these to open a
    /// database, but the roots of the trees can be in such a chunk.
    pool: Option<Arc<Pool>>,
}

impl ArrivingPages {
    /// Waits for the beginning of the file.
    pub(super) fn open(
        path: &Path,
        bytes: u64,
        arrivals: Arc<Arrivals>,
        pool: Option<Arc<Pool>>,
    ) -> anyhow::Result<Self> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(&(first, count)) = arrivals.files.get(name.as_ref()) else {
            anyhow::bail!("{name} is not downloaded");
        };
        anyhow::ensure!(count > 0, "{name} is empty");
        arrivals.wait(&[first])?;
        Ok(Self {
            file: PosixFileStore::open_read_only_shared_lock(path)?,
            bytes,
            first,
            arrivals,
            pool,
        })
    }

    fn wait(&self, pages: &[PageId]) -> Result<(), IoError> {
        let mut chunks: Vec<usize> = Vec::new();
        for &page in pages {
            // Pages beyond the end fail when they are read.
            let end = page.saturating_add(1).saturating_mul(PAGE_SIZE as u64);
            if end <= self.bytes {
                let chunk = self.first + (page as usize * PAGE_SIZE) / CHUNK;
                if chunks.last() != Some(&chunk) {
                    chunks.push(chunk);
                }
            }
        }
        self.arrivals.wait(&chunks).map_err(IoError::Os)
    }
}

impl PageStore for ArrivingPages {
    fn uses_direct_io(&self) -> bool {
        self.file.uses_direct_io()
    }

    fn buffered_point_reads(&self) -> Option<(u64, u64)> {
        self.file.buffered_point_reads()
    }

    fn read_pages(&self, ids: &[PageId]) -> Result<ReadBatch, IoError> {
        if let Some(pool) = &self.pool {
            let page = |id: &PageId| {
                let page = pool.page(*id);
                page.map_err(|err| IoError::Os(io::Error::other(format!("{err:#}"))))
            };
            return Ok(ReadBatch {
                outcomes: ids.iter().map(page).collect(),
            });
        }
        self.wait(ids)?;
        self.file.read_pages(ids)
    }

    fn read_page_into(&self, id: PageId, dst: &mut AlignedPage) -> Result<(), IoError> {
        if self.pool.is_some() {
            for page in self.read_pages(&[id])?.outcomes {
                dst.0 = page?.0;
            }
            return Ok(());
        }
        self.wait(&[id])?;
        self.file.read_page_into(id, dst)
    }

    fn read_pages_streaming(
        &self,
        ids: &[PageId],
        on_page: &mut dyn FnMut(usize, Result<Arc<AlignedPage>, IoError>),
    ) -> Result<(), IoError> {
        if self.pool.is_some() {
            let pages = self.read_pages(ids)?.outcomes.into_iter().enumerate();
            pages.for_each(|(index, page)| on_page(index, page));
            return Ok(());
        }
        self.wait(ids)?;
        self.file.read_pages_streaming(ids, on_page)
    }

    fn write_pages(&self, _: &[WritePage<'_>]) -> Result<(), IoError> {
        Err(IoError::Os(io::Error::other("a download is read-only")))
    }

    fn sync_data(&self) -> Result<(), IoError> {
        Ok(())
    }

    fn ensure_len(&self, _: u64) -> Result<(), IoError> {
        Err(IoError::Os(io::Error::other("a download is read-only")))
    }

    fn len_bytes(&self) -> Result<u64, IoError> {
        Ok(self.bytes)
    }

    fn instance_id(&self) -> u64 {
        self.file.instance_id()
    }

    fn stats(&self) -> IoStatsSnapshot {
        self.file.stats()
    }

    fn reset_stats(&self) {
        self.file.reset_stats()
    }

    fn advise_dontneed(&self) -> Result<(), IoError> {
        Ok(())
    }
}

/// The chunks of `files`, numbered as [`Arrivals`] does.
pub(super) fn is_numbered(chunks: &[Chunk<'_>], arrivals: &Arrivals) -> bool {
    arrivals.lock().present.len() == chunks.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::Sidecar;
    use std::time::Duration;

    fn files() -> Vec<Sidecar> {
        [("state", 4), ("history", 2), ("code", 1)]
            .map(|(name, chunks)| Sidecar {
                name: name.into(),
                bytes: (chunks * CHUNK) as u64,
                chunks: vec![String::new(); chunks],
            })
            .into()
    }

    /// Until someone who waits has asked for this chunk.
    fn until_wanted(arrivals: &Arrivals, chunk: usize) {
        let started = std::time::Instant::now();
        while !arrivals.lock().wanted.contains(&chunk) {
            let waited = started.elapsed();
            assert!(waited.as_secs() < 60, "nobody asks for chunk {chunk}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn what_someone_waits_for_comes_first() {
        let arrivals = Arc::new(Arrivals::new(&files(), "state"));
        assert_eq!(arrivals.next(), Some(4));
        let waiting = |chunks: Vec<usize>| {
            let arrivals = arrivals.clone();
            std::thread::spawn(move || arrivals.wait(&chunks))
        };
        let first = waiting(vec![3, 4]);
        until_wanted(&arrivals, 3);
        // The other one is being fetched already.
        assert_eq!(arrivals.next(), Some(3));
        assert_eq!(arrivals.next(), Some(5));
        arrivals.arrived(3);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!first.is_finished());
        arrivals.arrived(4);
        first.join().unwrap().unwrap();
        // Each is handed out once.
        assert_eq!(
            [(); 5].map(|()| arrivals.next()),
            [6, 0, 1, 2, 9].map(|n| (n < 9).then_some(n))
        );

        let (history, state) = (arrivals.clone(), waiting(vec![0]));
        let history = std::thread::spawn(move || history.wait_for_others("state"));
        arrivals.arrived(5);
        arrivals.arrived(6);
        history.join().unwrap().unwrap();
        // A download that ends early leaves nobody waiting.
        arrivals.end();
        assert!(state.join().unwrap().is_err());
        assert!(arrivals.wait(&[3]).is_ok() && arrivals.wait(&[0]).is_err());

        // Waiting for whole files does not hold up someone who waits for one chunk.
        let busy = Arc::new(Arrivals::new(&files(), "state"));
        let whole = {
            let busy = busy.clone();
            std::thread::spawn(move || busy.wait_for_others("state"))
        };
        let one = {
            let busy = busy.clone();
            std::thread::spawn(move || {
                // So that the other one waits first. If it does not, the result is the same.
                std::thread::sleep(Duration::from_millis(100));
                busy.wait(&[2])
            })
        };
        until_wanted(&busy, 2);
        assert_eq!(busy.next(), Some(2));
        busy.stop();
        assert!(whole.join().unwrap().is_err() && one.join().unwrap().is_err());

        // Nor does one that nobody wants to wait for any more.
        let all = Arc::new(Arrivals::new(&files(), "state"));
        let waiting = {
            let all = all.clone();
            std::thread::spawn(move || all.wait(&[0]))
        };
        std::thread::sleep(Duration::from_millis(50));
        all.stop();
        assert!(waiting.join().unwrap().is_err());
        (0..7).for_each(|chunk| all.arrived(chunk));
        assert!(all.wait(&[0]).is_err());
    }
}
