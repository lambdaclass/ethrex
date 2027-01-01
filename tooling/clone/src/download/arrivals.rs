//! Which chunks of a download are on disk, so that checks can begin before the last one is.
//!
//! A chunk arrives once its hash was right and it is written. Whoever needs one that has not arrived
//! waits for it, and the download fetches those first. Since the whole file is needed in the end,
//! that costs nothing.
//!
//! The check of the state asks for chunks all the time. So some workers are [reserved](Arrivals::reserving) for
//! the bytecode and the history, whose checks can only begin once their files are complete.
use super::{fetch::Chunk, pool::Pool};
use ethrex_storage::{ETHREXDB_CODE_FILENAME, state_walk::Pages};
use ethrexdb::{IoError, IoStatsSnapshot, PageId, PageStore, PosixFileStore, ReadBatch, WritePage};
use std::{
    collections::{HashMap, VecDeque},
    io,
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

/// What becomes complete as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Code,
    /// All files but the bytecode and the state.
    History,
    State,
}

pub(super) struct Arrivals {
    /// Number of the first chunk of a file, and how many it has, by file name.
    files: HashMap<String, (usize, usize)>,
    /// What each chunk belongs to.
    parts: Vec<Part>,
    /// So many workers fetch what is not the state, as long as any of that is missing.
    reserved: usize,
    started: Instant,
    state: Mutex<State>,
    changed: Condvar,
    /// Everything is there.
    complete: AtomicBool,
    /// Whoever checks has to give up.
    stopped: Arc<AtomicBool>,
}

struct State {
    /// What the reserved workers fetch, and how many of these chunks are on their way.
    early: VecDeque<usize>,
    busy: usize,
    wanted: VecDeque<usize>,
    /// For when nobody waits for one, and nothing early is left.
    late: VecDeque<usize>,
    taken: Vec<bool>,
    present: Vec<bool>,
    /// Present, or waiting in the [pool](super::pool).
    readable: Vec<bool>,
    missing: usize,
    /// The same for each [`Part`].
    left: [usize; 3],
    /// No more will arrive.
    ended: bool,
}

impl Arrivals {
    /// `last` is the file that is fetched after all others.
    pub(super) fn new(files: &[super::Sidecar], last: &str) -> Self {
        Self::reserving(files, last, 0)
    }

    /// The same, but `reserved` workers fetch the other files even while someone waits for chunks of `last`. The
    /// bytecode comes first, as the check of the history needs it too.
    pub(super) fn reserving(files: &[super::Sidecar], last: &str, reserved: usize) -> Self {
        let mut ranges = HashMap::new();
        let (mut code, mut early, mut late) = (VecDeque::new(), VecDeque::new(), VecDeque::new());
        let (mut parts, mut left) = (Vec::new(), [0; 3]);
        let mut count = 0;
        for file in files {
            let chunks = count..count + file.chunks.len();
            ranges.insert(file.name.clone(), (count, file.chunks.len()));
            count = chunks.end;
            let (part, order) = match file.name.as_str() {
                name if name == last => (Part::State, &mut late),
                ETHREXDB_CODE_FILENAME if reserved > 0 => (Part::Code, &mut code),
                ETHREXDB_CODE_FILENAME => (Part::Code, &mut early),
                _ => (Part::History, &mut early),
            };
            left[part as usize] += chunks.len();
            parts.resize(count, part);
            order.extend(chunks);
        }
        code.append(&mut early);
        Self {
            files: ranges,
            parts,
            reserved,
            started: Instant::now(),
            state: Mutex::new(State {
                early: code,
                busy: 0,
                wanted: VecDeque::new(),
                late,
                taken: vec![false; count],
                present: vec![false; count],
                readable: vec![false; count],
                missing: count,
                left,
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
            let reserved = match state.busy < self.reserved {
                true => state.early.pop_front(),
                false => None,
            };
            let chunk = reserved
                .or_else(|| state.wanted.pop_front())
                .or_else(|| state.early.pop_front())
                .or_else(|| state.late.pop_front())?;
            if !std::mem::replace(&mut state.taken[chunk], true) {
                if self.parts[chunk] != Part::State {
                    state.busy += 1;
                }
                return Some(chunk);
            }
        }
    }

    pub(super) fn arrived(&self, chunk: usize) {
        let mut state = self.lock();
        let part = self.parts[chunk];
        let mut is_complete = false;
        if !std::mem::replace(&mut state.present[chunk], true) {
            state.missing -= 1;
            state.left[part as usize] -= 1;
            is_complete = state.left[part as usize] == 0;
            if state.taken[chunk] && part != Part::State {
                state.busy -= 1;
            }
        }
        state.readable[chunk] = true;
        if state.missing == 0 {
            self.complete.store(true, Ordering::Release);
        }
        drop(state);
        self.changed.notify_all();
        if is_complete && self.reserved > 0 {
            let name = match part {
                Part::Code => "bytecode",
                Part::History => "history",
                Part::State => "state",
            };
            eprintln!(
                "clone: all of the {name} is there after {:.1?}",
                self.started.elapsed()
            );
        }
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
        self.wait_for(&[chunk], |state, chunk| state.readable[chunk])
    }

    /// Wait until a chunk is on disk.
    pub(super) fn wait_present(&self, chunk: usize) -> io::Result<()> {
        self.wait(&[chunk])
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
        self.wait_for(chunks, |state, chunk| state.present[chunk])
    }

    fn wait_for(
        &self,
        chunks: &[usize],
        is_there: impl Fn(&State, usize) -> bool,
    ) -> io::Result<()> {
        let want = |state: &mut State| {
            for &chunk in chunks {
                if !is_there(state, chunk) && !state.taken[chunk] {
                    state.wanted.push_back(chunk);
                }
            }
        };
        self.wait_until(want, |state| {
            chunks.iter().all(|&chunk| is_there(state, chunk))
        })
    }

    fn wait_until(
        &self,
        before: impl FnOnce(&mut State),
        is_done: impl Fn(&State) -> bool,
    ) -> io::Result<()> {
        let stopped = || io::Error::other("the check was stopped");
        if self.stopped.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if self.complete.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut state = self.lock();
        before(&mut state);
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(stopped());
            }
            if is_done(&state) {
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

    /// Wait until everything of these is on disk. That does not change the order of the download.
    pub(super) fn wait_for_all(&self, parts: &[Part]) -> io::Result<()> {
        self.wait_until(
            |_| (),
            |state| parts.iter().all(|&part| state.left[part as usize] == 0),
        )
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

/// The pages of a file that is still being downloaded, for the engine to open the database. It needs the roots
/// of the trees, which can be in a chunk that lacks hashes. A page is only read once its chunk has arrived.
pub(super) struct ArrivingPages {
    /// Locks the file. Nothing is read from it here.
    file: PosixFileStore,
    bytes: u64,
    pool: Arc<Pool>,
}

impl ArrivingPages {
    /// Waits for the beginning of the file.
    pub(super) fn open(
        path: &Path,
        bytes: u64,
        arrivals: &Arrivals,
        pool: Arc<Pool>,
    ) -> anyhow::Result<Self> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some((first, count)) = arrivals.chunks_of(&name) else {
            anyhow::bail!("{name} is not downloaded");
        };
        anyhow::ensure!(count > 0, "{name} is empty");
        arrivals.wait(&[first])?;
        Ok(Self {
            file: PosixFileStore::open_read_only_shared_lock(path)?,
            bytes,
            pool,
        })
    }
}

impl PageStore for ArrivingPages {
    fn read_pages(&self, ids: &[PageId]) -> Result<ReadBatch, IoError> {
        let page = |id: &PageId| {
            let page = self.pool.page(*id);
            page.map_err(|err| IoError::Os(io::Error::other(format!("{err:#}"))))
        };
        Ok(ReadBatch {
            outcomes: ids.iter().map(page).collect(),
        })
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
    use crate::CHUNK;
    use crate::bundle::Sidecar;
    use std::time::Duration;

    fn files() -> Vec<Sidecar> {
        [("state", 4), ("history", 2), (ETHREXDB_CODE_FILENAME, 1)]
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
        let history = std::thread::spawn(move || history.wait_for_all(&[Part::History]));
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
            std::thread::spawn(move || busy.wait_for_all(&[Part::Code, Part::History]))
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

    /// Whoever waits for the state all the time does not hold up the other files, and the other way round.
    #[test]
    fn reserved_workers_fetch_the_bytecode_and_the_history() {
        let arrivals = Arc::new(Arrivals::reserving(&files(), "state", 2));
        arrivals.want(&[0, 1, 2, 3]);
        let whole = |parts: &'static [Part]| {
            let arrivals = arrivals.clone();
            std::thread::spawn(move || arrivals.wait_for_all(parts))
        };
        let (code, history) = (whole(&[Part::Code]), whole(&[Part::History]));
        // The bytecode first, then the history, and with two on their way the state.
        assert_eq!([(); 3].map(|()| arrivals.next()), [6, 4, 0].map(Some));
        arrivals.arrived(0);
        assert_eq!(arrivals.next(), Some(1));
        arrivals.arrived(6);
        code.join().unwrap().unwrap();
        assert_eq!([(); 2].map(|()| arrivals.next()), [5, 2].map(Some));
        arrivals.arrived(4);
        // Again, as in a download that goes on.
        arrivals.arrived(4);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!history.is_finished());
        assert_eq!(arrivals.next(), Some(3));
        arrivals.arrived(5);
        history.join().unwrap().unwrap();
        assert_eq!(arrivals.next(), None);
        assert_eq!(arrivals.lock().busy, 0);

        // What was asked for by chunk counts as well.
        let arrivals = Arrivals::reserving(&files(), "state", 1);
        arrivals.want(&[5]);
        let order = std::iter::from_fn(|| {
            let next = arrivals.next();
            next.inspect(|chunk| arrivals.arrived(*chunk))
        });
        assert_eq!(order.collect::<Vec<_>>(), [6, 4, 5, 0, 1, 2, 3]);
    }
}
