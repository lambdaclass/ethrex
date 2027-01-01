//! Chunks of the state file that wait in memory for their Merkle hashes.
//!
//! A chunk comes without the hashes that follow from accounts and slots. The check of the state root
//! computes them anyway, see [`crate::hashes`], and puts them in here. A chunk that got all of its hashes
//! goes back to the download, which compares it with the hash in the manifest and only then writes it.
//! So nothing reaches the disk that is not exactly what the publisher had.
//!
//! The memory for this is limited. Beyond it, chunks are fetched together with their hashes. That is also
//! the better choice on a fast link, where the check cannot keep up.
use super::arrivals::Arrivals;
use crate::{CHUNK, packing::Entry};
#[cfg(test)]
use anyhow::anyhow;
use anyhow::{Context, Result, ensure};
use ethrex_storage::{
    leaf_page::{raw_value, seal},
    state_walk::{Pages, Parts, WrongState, has, read_again},
};
use ethrexdb::{AlignedPage, PAGE_SIZE, PageId};
use std::{
    collections::{BTreeSet, VecDeque},
    fs::File,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

const PAGES: usize = CHUNK / PAGE_SIZE;
/// Memory that a chunk takes here. Its list of entries is far smaller than the chunk: an entry with hashes
/// has at least 32 bytes of them, and 5 bytes in the list.
const ROOM: u64 = (CHUNK + CHUNK / 4) as u64;
/// Memory for waiting chunks: a quarter of what is free, but not more than this.
const MOST: u64 = 8 << 30;
/// If the system does not say what is free.
const UNKNOWN: u64 = 1 << 30;

/// A chunk that lacks hashes.
struct Waiting {
    chunk: Vec<u8>,
    /// Sorted entries that lacked theirs, and which of them have got them.
    missing: Vec<Entry>,
    done: Vec<bool>,
    left: usize,
}

impl Waiting {
    /// Whether `whole`, the same chunk with its hashes from the publisher, has those that were computed.
    fn agrees(&self, whole: &[u8]) -> bool {
        let (own, _) = self.chunk.as_chunks::<PAGE_SIZE>();
        let (other, _) = whole.as_chunks::<PAGE_SIZE>();
        let mut entries = self
            .missing
            .iter()
            .zip(&self.done)
            .filter(|(_, done)| **done);
        entries.all(|((page, entry), _)| {
            let place = usize::from(*page);
            let (Some(own), Some(other)) = (own.get(place), other.get(place)) else {
                return false;
            };
            let value = raw_value(own, usize::from(*entry));
            value.is_some_and(|value| own[value.clone()] == other[value])
        })
    }
}

pub(super) struct Pool {
    file: File,
    bytes: u64,
    /// Number of the state file's first chunk among all.
    first: usize,
    chunks: Vec<Mutex<Option<Waiting>>>,
    /// Complete chunks that are not checked and written yet.
    ready: Mutex<VecDeque<(usize, Vec<u8>)>>,
    held: AtomicU64,
    /// The most that was ever held.
    most: AtomicU64,
    limit: u64,
    /// So many chunks at the start of the file are always fetched with their hashes. Everyone needs the root
    /// pages there first, also those who only read what is complete.
    root_chunks: usize,
    /// The check has ended, so nobody computes any more hashes.
    closed: AtomicBool,
    /// Chunks that wait, and that nobody fetches again.
    waiting: Mutex<BTreeSet<usize>>,
    arrivals: Arc<Arrivals>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Memory that this process can still use: what the system can give without swapping, or less in a container
/// or a service with a limit.
fn free_memory() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib = field(&info, "MemAvailable:")?;
    let limits = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let group = limits.lines().find_map(|line| line.strip_prefix("0::"));
    let limited = group.and_then(|group| below_limits(Path::new("/sys/fs/cgroup"), group));
    Some(limited.unwrap_or(u64::MAX).min(kib * 1024))
}

/// The number after a name at the start of a line.
fn field(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix(name))?;
    line.split_whitespace().next()?.parse().ok()
}

/// What is left below the memory limits of a control group and of all that contain it. None without a limit.
fn below_limits(root: &Path, group: &str) -> Option<u64> {
    let group = root.join(group.trim_start_matches('/'));
    let groups = group
        .ancestors()
        .take_while(|group| group.starts_with(root));
    let left = groups.filter_map(|group| {
        let read = |name: &str| std::fs::read_to_string(group.join(name)).ok();
        let number = |name: &str| read(name)?.trim().parse::<u64>().ok();
        // "max" is no number.
        let limit = match (number("memory.max"), number("memory.high")) {
            (Some(max), Some(high)) => max.min(high),
            (max, high) => max.or(high)?,
        };
        // File pages that nobody uses are given back first.
        let files = field(&read("memory.stat")?, "inactive_file ").unwrap_or_default();
        let used = number("memory.current")?.saturating_sub(files);
        Some(limit.saturating_sub(used))
    });
    left.min()
}

impl Pool {
    /// For the state file at `path`, which exists.
    pub(super) fn new(path: &Path, bytes: u64, arrivals: Arc<Arrivals>) -> Result<Self> {
        let limit = free_memory().unwrap_or(UNKNOWN) / 4;
        Self::with_limit(path, bytes, arrivals, limit.min(MOST))
    }

    pub(super) fn with_limit(
        path: &Path,
        bytes: u64,
        arrivals: Arc<Arrivals>,
        limit: u64,
    ) -> Result<Self> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let (first, count) = arrivals
            .chunks_of(&name)
            .with_context(|| format!("{name} is not downloaded"))?;
        Ok(Self {
            file: File::open(path)?,
            bytes,
            first,
            chunks: (0..count).map(|_| Mutex::new(None)).collect(),
            ready: Mutex::default(),
            held: AtomicU64::new(0),
            most: AtomicU64::new(0),
            limit,
            root_chunks: 1,
            closed: AtomicBool::new(false),
            waiting: Mutex::default(),
            arrivals,
        })
    }

    /// Take room for a chunk that may come without its hashes. The caller has to [hold](Self::hold) it or
    /// [give the room back](Self::release).
    pub(super) fn reserve(&self, number: usize) -> bool {
        let add = |held: u64| held.checked_add(ROOM).filter(|held| *held <= self.limit);
        if number < self.first + self.root_chunks || self.is_closed() {
            return false;
        }
        let held = self
            .held
            .try_update(Ordering::Relaxed, Ordering::Relaxed, add);
        if let Ok(held) = held {
            self.most.fetch_max(held + ROOM, Ordering::Relaxed);
        }
        held.is_ok()
    }

    /// [Closes](Self::close) the pool when this goes away, also in a panic.
    pub(super) fn closes(&self) -> impl Drop + '_ {
        struct Closes<'a>(&'a Pool);
        impl Drop for Closes<'_> {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        Closes(self)
    }

    /// Nobody computes hashes any more. Chunks that still wait need theirs from the publisher, at once.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.arrivals.stopped().load(Ordering::Acquire)
    }

    pub(super) fn release(&self) {
        self.held.fetch_sub(ROOM, Ordering::Relaxed);
    }

    /// Keep a chunk until it has its hashes.
    pub(super) fn hold(&self, number: usize, chunk: Vec<u8>, missing: Vec<Entry>) {
        let left = missing.len();
        let done = vec![false; left];
        *lock(&self.chunks[number - self.first]) = Some(Waiting {
            chunk,
            missing,
            done,
            left,
        });
        lock(&self.waiting).insert(number);
        self.arrivals.held(number);
    }

    /// A chunk that has all of its hashes now. The caller checks and writes it.
    pub(super) fn ready(&self) -> Option<(usize, Vec<u8>)> {
        let ready = lock(&self.ready).pop_front();
        if ready.is_some() {
            self.release();
        }
        ready
    }

    /// The last chunk that still waits, which is the one that waits longest. The caller has to
    /// [replace](Self::replace) it: nobody else gets it.
    pub(super) fn last(&self) -> Option<usize> {
        lock(&self.waiting).pop_last()
    }

    /// Bytes for chunks that are being fetched for the pool, wait in it, or are not taken out yet.
    pub(super) fn held(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }

    /// The most of [`Self::held`] so far.
    pub(super) fn most(&self) -> u64 {
        self.most.load(Ordering::Relaxed)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.held() == 0
    }

    pub(super) fn is_waiting(&self, number: usize) -> bool {
        lock(&self.chunks[number - self.first]).is_some()
    }

    /// Use a chunk that was fetched again, with its hashes, unless it has got them meanwhile. Those that were
    /// computed must be the same: nobody compares them later.
    pub(super) fn replace(&self, number: usize, chunk: Vec<u8>) -> Result<()> {
        let mut slot = lock(&self.chunks[number - self.first]);
        let Some(waiting) = slot.take() else {
            return Ok(());
        };
        ensure!(
            waiting.agrees(&chunk),
            WrongState::new("a hash that is stored next to the accounts and slots is wrong")
        );
        // The check may have read these pages before they had their hashes.
        for page in waiting.missing.chunk_by(|a, b| a.0 == b.0) {
            let pages = chunk.as_chunks::<PAGE_SIZE>().0;
            let page = pages.get(usize::from(page[0].0)).context("short chunk")?;
            read_again(&AlignedPage(*page))?;
        }
        // Whoever looks for the chunk waits until it is written.
        lock(&self.ready).push_back((number, chunk));
        Ok(())
    }

    fn read(&self, id: PageId) -> Result<Arc<AlignedPage>> {
        let end = id.saturating_add(1).saturating_mul(PAGE_SIZE as u64);
        ensure!(end <= self.bytes, "page {id} is beyond the end of the file");
        let mut page = AlignedPage([0; PAGE_SIZE]);
        self.file
            .read_exact_at(&mut page.0, end - PAGE_SIZE as u64)?;
        Ok(Arc::new(page))
    }

    fn place(&self, id: PageId) -> Result<(usize, usize)> {
        let (index, page) = (id as usize / PAGES, id as usize % PAGES);
        ensure!(
            index < self.chunks.len(),
            "page {id} is beyond the end of the file"
        );
        Ok((index, page))
    }
}

impl Pages for Pool {
    fn want(&self, ids: &[PageId]) {
        let mut chunks: Vec<_> = ids
            .iter()
            .filter_map(|id| Some(self.first + self.place(*id).ok()?.0))
            .collect();
        chunks.dedup();
        self.arrivals.want(&chunks);
    }

    fn page(&self, id: PageId) -> Result<Arc<AlignedPage>> {
        let (index, place) = self.place(id)?;
        self.arrivals.wait_readable(self.first + index)?;
        if let Some(waiting) = lock(&self.chunks[index]).as_ref() {
            let page = waiting.chunk.as_chunks::<PAGE_SIZE>().0.get(place);
            let mut page = AlignedPage(*page.context("short chunk")?);
            let first = waiting
                .missing
                .partition_point(|(page, _)| usize::from(*page) < place);
            let missing = waiting.missing.get(first);
            if missing.is_some_and(|(page, _)| usize::from(*page) == place) {
                // Some of its hashes may be there already. The checksum is made right when all are, and
                // the hash of the chunk covers everything.
                seal(&mut page.0);
            }
            return Ok(Arc::new(page));
        }
        // It left the pool, and is written soon.
        self.arrivals.wait_present(self.first + index)?;
        self.read(id)
    }

    fn hashes(&self, page: &AlignedPage, id: PageId, entry: usize, parts: Parts) -> Result<()> {
        let (index, place) = self.place(id)?;
        let mut slot = lock(&self.chunks[index]);
        if let Some(waiting) = slot.as_mut()
            && let Ok(found) = waiting.missing.binary_search(&(place as u16, entry as u16))
        {
            ensure!(
                !std::mem::replace(&mut waiting.done[found], true),
                "an entry of the state was read twice"
            );
            let pages = waiting.chunk.as_chunks_mut::<PAGE_SIZE>().0;
            let page = pages.get_mut(place).context("short chunk")?;
            for (at, bytes) in &parts {
                let target = page.get_mut(*at..at + bytes.len());
                target.context("damaged page")?.copy_from_slice(bytes);
            }
            waiting.left -= 1;
            if waiting.left > 0 {
                return Ok(());
            }
            // If this fails, the chunk stays. The workers fetch it again and find the same, or another one.
            for entries in waiting.missing.chunk_by(|a, b| a.0 == b.0) {
                let pages = waiting.chunk.as_chunks_mut::<PAGE_SIZE>().0;
                let page = &mut pages[usize::from(entries[0].0)];
                seal(page);
                read_again(&AlignedPage(*page))?;
            }
            if let Some(done) = slot.take() {
                lock(&self.waiting).remove(&(self.first + index));
                lock(&self.ready).push_back((self.first + index, done.chunk));
            }
            return Ok(());
        }
        drop(slot);
        if has(page, &parts) {
            return Ok(());
        }
        // The page may have been read before its chunk was fetched again, with the hashes.
        self.arrivals.wait_present(self.first + index)?;
        ensure!(
            has(self.read(id)?.as_ref(), &parts),
            WrongState::new("a hash that is stored next to the accounts and slots is wrong")
        );
        Ok(())
    }
}

/// Take all hashes out of a state file that can be taken out, and compute them again, as a download does. Fails
/// if the result is refused or differs.
#[cfg(test)]
pub(crate) fn rebuilds(state: &[u8]) -> Result<()> {
    use crate::bundle::Sidecar;
    use ethrex_storage::{
        api::Placement,
        state_walk::{Roots, walk},
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ethrexdb.dat");
    std::fs::write(&path, state)?;
    let chunks: Vec<_> = state.chunks(CHUNK).collect();
    let files = [Sidecar {
        name: "ethrexdb.dat".into(),
        bytes: state.len() as u64,
        chunks: vec![String::new(); chunks.len()],
    }];
    let arrivals = Arc::new(Arrivals::new(&files, ""));
    let pool = Pool::with_limit(&path, state.len() as u64, arrivals.clone(), u64::MAX)?;
    for (number, chunk) in chunks.iter().enumerate() {
        let (bare, missing) = crate::packing::without_hashes(chunk, (number * CHUNK) as u64)?;
        match missing.is_empty() {
            true => arrivals.arrived(number),
            false => {
                ensure!(pool.reserve(number.max(1)), "no room");
                pool.hold(number, bare, missing);
            }
        }
    }
    // The file on disk is complete, so whoever waits for a chunk that left the pool can go on.
    let db = crate::open(&path)?;
    let (roots, root) = (Roots::of(&db, &pool)?, db.durable_head().block.state_root);
    let done = AtomicU64::new(0);
    std::thread::scope(|scope| {
        let checked = scope.spawn(|| {
            let result = walk(&pool, roots, root, Placement::Required, arrivals.stopped());
            done.store(1, Ordering::Release);
            result
        });
        let mut result = Ok(());
        loop {
            // In this order: nothing gets ready after the walk.
            let ended = done.load(Ordering::Acquire) == 1;
            while let Some((number, chunk)) = pool.ready() {
                if chunk != chunks[number] {
                    result = Err(anyhow!("chunk {number} is another one"));
                }
                arrivals.arrived(number);
            }
            if ended {
                break;
            }
            std::thread::yield_now();
        }
        checked.join().map_err(|_| anyhow!("crashed"))??;
        // Leftovers of destroyed contracts.
        while let Some(number) = pool.last() {
            pool.replace(number, chunks[number].to_vec())?;
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            BadSnapshot,
            arrivals::ArrivingPages,
            fetch::{self, Smaller},
            source::{FetchError, Source},
        },
        *,
    };
    use crate::{
        bundle::Sidecar,
        hashes::Known,
        packing::{Format, Packed, PackedFile, Packer, decode},
        read_object,
    };
    use ethrex_storage::{
        api::Placement,
        leaf_page::{kind, storage_root},
        state_testing::{Damage, old_checks_accept},
        state_walk::{Roots, walk},
    };
    use ethrexdb::EMPTY_TRIE_HASH;
    use std::{fs, path::PathBuf, sync::atomic::AtomicUsize};

    struct Objects(PathBuf, AtomicUsize);

    impl Source for Objects {
        fn get(&self, name: &str, limit: u64) -> Result<Vec<u8>, FetchError> {
            self.1.fetch_add(1, Ordering::Relaxed);
            read_object(&self.0, name, limit).map_err(|err| FetchError::retry(err.to_string()))
        }
    }

    struct Snapshot {
        _dir: tempfile::TempDir,
        state: PathBuf,
        source: Objects,
        files: Vec<Sidecar>,
        packed: PackedFile,
        slots: Vec<u8>,
    }

    /// `apart` says which pages may lack their hashes.
    fn snapshot(apart: impl Fn(&Known, u64, usize) -> bool + Sync) -> Result<Snapshot> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("ethrexdb.dat");
        crate::packing::tests::database(&state)?;
        let objects = dir.path().join("objects");
        fs::create_dir(&objects)?;
        let file = File::open(&state)?;
        let packer = Packer::new(&objects, Format::Columns, &file)?;
        let known = Known::find(&state)?;
        let can_be_apart = |page: u64, entries: usize| apart(&known, page, entries);
        let mut packed = packer.file("ethrexdb.dat", &file, Some(&can_be_apart))?;
        let files = vec![Sidecar {
            name: "ethrexdb.dat".into(),
            bytes: file.metadata()?.len(),
            chunks: std::mem::take(&mut packed.chunks),
        }];
        let table = packer.finish()?;
        let mut slots = Vec::new();
        for id in &table.chunks {
            slots.extend(read_object(&objects, id, CHUNK as u64)?);
        }
        Ok(Snapshot {
            _dir: dir,
            state,
            source: Objects(objects, AtomicUsize::new(0)),
            files,
            packed,
            slots,
        })
    }

    /// Download with a check beside it. Returns how many objects were fetched.
    fn download(snapshot: &Snapshot, limit: u64, check: bool) -> Result<usize> {
        let dir = tempfile::tempdir()?;
        let arrivals = Arc::new(Arrivals::new(&snapshot.files, "ethrexdb.dat"));
        let path = dir.path().join("ethrexdb.dat");
        File::create(&path)?;
        let bytes = snapshot.files[0].bytes;
        let pool = Arc::new(Pool::with_limit(&path, bytes, arrivals.clone(), limit)?);
        let objects = [snapshot.packed.objects.clone()];
        let smaller = Smaller {
            objects: &objects,
            hashes: &snapshot.packed.hashes,
            slots: snapshot.slots.clone(),
            pool: Some(&pool),
        };
        snapshot.source.1.store(0, Ordering::Relaxed);
        std::thread::scope(|scope| {
            let _end = arrivals.guard();
            let walked = scope.spawn(|| match check {
                true => {
                    // The engine reads the roots of both trees when it opens the database. Their chunk lacks hashes.
                    let pages = ArrivingPages::open(&path, bytes, &arrivals, pool.clone())?;
                    let db = crate::open_pages(Arc::new(pages))?;
                    let root = db.durable_head().block.state_root;
                    let result = walk(
                        &*pool,
                        Roots::of(&db, &*pool)?,
                        root,
                        Placement::Required,
                        arrivals.stopped(),
                    );
                    pool.close();
                    result.map(drop)
                }
                false => {
                    arrivals.stop();
                    Ok(())
                }
            });
            let files = &snapshot.files;
            let source = &snapshot.source;
            let smaller = Some(&smaller);
            fetch::download(source, dir.path(), files, smaller, 4, None, Some(&arrivals))?;
            arrivals.end();
            walked.join().map_err(|_| anyhow!("crashed"))?
        })?;
        assert!(fs::read(&path)? == fs::read(&snapshot.state)?);
        assert!(pool.is_empty());
        Ok(snapshot.source.1.load(Ordering::Relaxed))
    }

    #[test]
    fn a_download_computes_the_hashes_that_it_did_not_fetch() -> Result<()> {
        let snapshot = snapshot(|known, page, entries| known.all_of(page, entries))?;
        let chunks = snapshot.packed.objects.len();
        let hashes: u64 = snapshot.packed.hashes.iter().map(|packed| packed.1).sum();
        assert!(hashes > 100_000, "{hashes}");
        // None of them but those of the first chunk, all without memory for waiting, and all if the check
        // gives up.
        assert_eq!(download(&snapshot, u64::MAX, true)?, chunks + 1);
        assert_eq!(download(&snapshot, 0, true)?, 2 * chunks);
        assert!(download(&snapshot, u64::MAX, false)? >= 2 * chunks);
        Ok(())
    }

    /// Nothing follows from leftovers of destroyed contracts. If a publisher leaves out their hashes too, they are
    /// fetched in the end.
    #[test]
    fn hashes_that_cannot_be_computed_are_fetched() -> Result<()> {
        let snapshot = snapshot(|_, _, _| true)?;
        assert!(download(&snapshot, u64::MAX, true)? > snapshot.packed.objects.len());
        Ok(())
    }

    #[test]
    fn the_limits_of_a_container_count() -> Result<()> {
        let root = tempfile::tempdir()?;
        let inner = root.path().join("service/inner");
        fs::create_dir_all(&inner)?;
        let left = || below_limits(root.path(), "/service/inner");
        assert_eq!(left(), None);
        let put = |group: &Path, max: &str, current: &str, files: &str| -> Result<()> {
            fs::write(group.join("memory.max"), max)?;
            fs::write(group.join("memory.high"), "max\n")?;
            fs::write(group.join("memory.current"), current)?;
            let stat = format!("anon 5\ninactive_file {files}\nactive_file 7\n");
            Ok(fs::write(group.join("memory.stat"), stat)?)
        };
        put(&inner, "max\n", "100\n", "0")?;
        assert_eq!(left(), None);
        put(&root.path().join("service"), "1000\n", "700\n", "300")?;
        assert_eq!(left(), Some(600));
        put(&inner, "500\n", "400\n", "50")?;
        assert_eq!(left(), Some(150));
        fs::write(inner.join("memory.high"), "300\n")?;
        assert_eq!(left(), Some(0));
        assert!(free_memory().is_some());
        Ok(())
    }

    /// Workers look for chunks that wait too long while others still bring some.
    #[test]
    fn late_chunks_are_found() -> Result<()> {
        let snapshot = snapshot(|known, page, entries| known.all_of(page, entries))?;
        let arrivals = Arc::new(Arrivals::new(&snapshot.files, ""));
        let bytes = snapshot.files[0].bytes;
        let pool = Pool::with_limit(&snapshot.state, bytes, arrivals, u64::MAX)?;
        let hold = |number: usize| {
            assert!(pool.reserve(number.max(1)));
            pool.hold(number, vec![0; CHUNK], vec![(0, 0)]);
        };
        hold(1);
        assert_eq!(pool.last(), Some(1));
        assert_eq!(pool.last(), None);
        hold(3);
        hold(2);
        assert_eq!([pool.last(), pool.last()], [Some(3), Some(2)]);
        assert_eq!(pool.last(), None);
        Ok(())
    }

    /// Hashes that were computed for a chunk are not lost when the rest of them is fetched.
    #[test]
    fn a_replacement_must_have_the_computed_hashes() -> Result<()> {
        let snapshot = snapshot(|known, page, entries| known.all_of(page, entries))?;
        let state = fs::read(&snapshot.state)?;
        let Packed(id, size) = &snapshot.packed.objects[0];
        let object = read_object(&snapshot.source.0, id, *size)?;
        let slot = |place: usize| crate::packing::slot_at(&snapshot.slots, place);
        let decoded = decode(&object, None, 0, CHUNK, &slot).map_err(|err| anyhow!("{err}"))?;
        let (place, entry) = decoded.missing[0];
        let whole = &state[..CHUNK];
        let at = usize::from(place) * PAGE_SIZE;
        let page: &[u8; PAGE_SIZE] = whole[at..].first_chunk().context("short")?;
        let value = raw_value(page, entry.into()).context("no value")?;
        let parts = vec![(value.start, page[value.clone()].to_vec())];

        for is_right in [true, false] {
            let arrivals = Arc::new(Arrivals::new(&snapshot.files, ""));
            let bytes = snapshot.files[0].bytes;
            let pool = Pool::with_limit(&snapshot.state, bytes, arrivals, u64::MAX)?;
            assert!(pool.reserve(1));
            pool.hold(0, decoded.chunk.clone(), decoded.missing.clone());
            let old = AlignedPage(*page);
            pool.hashes(&old, place.into(), entry.into(), parts.clone())?;
            // The same entry again is a mistake.
            assert!(
                pool.hashes(&old, place.into(), entry.into(), parts.clone())
                    .is_err()
            );
            let mut other = whole.to_vec();
            if !is_right {
                other[at + value.end - 1] ^= 1;
            }
            assert_eq!(pool.last(), Some(0));
            assert_eq!(pool.replace(0, other).is_ok(), is_right);
            assert_eq!(pool.ready().is_some(), is_right);
        }
        Ok(())
    }

    /// The engine refuses an account that has the root of an empty storage in its place.
    #[test]
    fn a_page_is_read_again_with_its_hashes() -> Result<()> {
        let snapshot = snapshot(|known, page, entries| known.all_of(page, entries))?;
        let state = fs::read(&snapshot.state)?;
        let (bare, missing) = crate::packing::without_hashes(&state[..CHUNK], 0)?;
        let mut tried = 0;
        for (place, entry) in missing {
            let at = usize::from(place) * PAGE_SIZE;
            let page: &[u8; PAGE_SIZE] = bare[at..].first_chunk().context("short")?;
            let value = raw_value(page, entry.into()).context("no value")?;
            let kind = kind(page, entry.into()).context("no entry")?;
            let root = match kind & 7 {
                1 => storage_root(&page[value.clone()], kind).context("no root")?,
                _ => continue,
            };
            let whole = state[at..][value.start + root.start..][..32].to_vec();
            for (root_hash, is_right) in [(whole, true), (EMPTY_TRIE_HASH.0.to_vec(), false)] {
                let arrivals = Arc::new(Arrivals::new(&snapshot.files, ""));
                let bytes = snapshot.files[0].bytes;
                let pool = Pool::with_limit(&snapshot.state, bytes, arrivals, u64::MAX)?;
                // Only this entry is left, all others have their hashes.
                let mut chunk = state[..CHUNK].to_vec();
                chunk[at + value.start + root.start..][..32].fill(0);
                assert!(pool.reserve(1));
                pool.hold(0, chunk.clone(), vec![(place, entry)]);
                let parts = vec![(value.start + root.start, root_hash)];
                let result = pool.hashes(&AlignedPage(*page), place.into(), entry.into(), parts);
                assert_eq!(result.is_ok(), is_right);
                assert_eq!(pool.ready().is_some(), is_right);
                // A chunk that failed is still there for the workers, and fails again.
                assert_eq!(pool.last(), (!is_right).then_some(0));
                if !is_right {
                    chunk[at + value.start + root.start..][..32]
                        .copy_from_slice(&EMPTY_TRIE_HASH.0);
                    let page = &mut chunk.as_chunks_mut::<PAGE_SIZE>().0[usize::from(place)];
                    seal(page);
                    let err = pool.replace(0, chunk).unwrap_err();
                    assert!(err.downcast_ref::<WrongState>().is_some(), "{err:#}");
                }
            }
            tried += 1;
            if tried == 5 {
                return Ok(());
            }
        }
        Err(anyhow!("only {tried} accounts with storage"))
    }

    /// The walk itself is tested in `ethrex_storage`. Here the same databases come without their hashes, as a client
    /// gets them.
    #[test]
    fn nothing_is_rebuilt_that_the_old_checks_refuse() -> Result<()> {
        let mut damage = Damage::new(23)?;
        damage.intact().try_for_each(rebuilds)?;
        rebuilds(&ethrex_storage::state_testing::many_accounts(60_000)?)?;
        let mut refused = 0;
        for round in 0..200 {
            let bytes = damage.damaged()?;
            let old = old_checks_accept(&bytes)?;
            assert!(old || rebuilds(&bytes).is_err(), "round {round}");
            refused += usize::from(!old);
        }
        assert!(refused > 50, "{refused}");
        Ok(())
    }

    /// The hashes fit the accounts, but the chunk is another one.
    #[test]
    fn a_chunk_with_other_hashes_is_refused() -> Result<()> {
        let mut snapshot = snapshot(|known, page, entries| known.all_of(page, entries))?;
        let Packed(id, _) = &snapshot.packed.objects[1];
        snapshot.files[0].chunks[1] = id.clone();
        let err = download(&snapshot, u64::MAX, true).unwrap_err();
        assert!(err.downcast_ref::<BadSnapshot>().is_some(), "{err:#}");
        Ok(())
    }
}
