//! A follower mounts a signed, immutable snapshot through EthrexDB's PageStore.
//! A new process always starts from the checkpoint. Its speculative writes live
//! in an anonymous file, never in the download or a legacy state file.
use ethrexdb::{AlignedPage, IoError, IoStatsSnapshot, PAGE_SIZE, PageStore, ReadBatch, WritePage};
use std::{
    collections::HashSet,
    io,
    sync::{Arc, RwLock},
};

pub trait Snapshot: Send + Sync {
    fn overlay(&self) -> io::Result<std::fs::File>;
    fn code(&self, hash: &[u8; 32]) -> io::Result<Option<Vec<u8>>>;
    fn matches(&self, number: u64, hash: [u8; 32], root: [u8; 32]) -> bool;
    fn pages(&self) -> u64;
    fn read(&self, id: u64) -> io::Result<Arc<AlignedPage>>;
    fn status(&self) -> serde_json::Value;
}

#[derive(Clone)]
pub struct Follower(pub Arc<dyn Snapshot>);

impl std::fmt::Debug for Follower {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Instant Boot follower")
    }
}
impl PartialEq for Follower {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Follower {}

struct Overlay {
    failed: bool,
    length: u64,
    inherited: u64,
    dirty: HashSet<u64>,
    file: std::fs::File,
}

struct Pages {
    // Keeps the exclusive lock on the empty, invalid legacy placeholder.
    lock: Arc<dyn PageStore>,
    source: Follower,
    overlay: RwLock<Overlay>,
}

impl Follower {
    pub(crate) fn mount(
        &self,
        lock: Arc<dyn PageStore>,
        file: std::fs::File,
    ) -> Result<Arc<dyn PageStore>, IoError> {
        if lock.len_bytes()? != 0 {
            return Err(io::Error::other("expected empty Instant Boot placeholder").into());
        }
        let length = self.0.pages();
        ethrexdb::io::page_offset(length)?;
        Ok(Arc::new(Pages {
            lock,
            source: self.clone(),
            overlay: RwLock::new(Overlay {
                failed: false,
                length,
                inherited: length,
                dirty: HashSet::new(),
                file,
            }),
        }))
    }
}

impl Pages {
    fn read(&self, id: u64) -> Result<Arc<AlignedPage>, IoError> {
        use std::os::unix::fs::FileExt;
        let overlay = self
            .overlay
            .read()
            .map_err(|_| io::Error::other("overlay poisoned"))?;
        if overlay.failed {
            return Err(io::Error::other("overlay write failed").into());
        }
        if id >= overlay.length {
            return Err(IoError::UnexpectedEof {
                page_id: id,
                got: 0,
            });
        }
        if !overlay.dirty.contains(&id) && id < overlay.inherited {
            drop(overlay);
            let result = self.source.0.read(id);
            // Re-check after waiting. A checkpoint or truncation may have
            // retired this ID while the immutable base was in flight.
            let after = self
                .overlay
                .read()
                .map_err(|_| io::Error::other("overlay poisoned"))?;
            if !after.failed && id < after.inherited && !after.dirty.contains(&id) {
                return Ok(result?);
            }
            drop(after);
            return self.read(id);
        }
        let mut page = AlignedPage([0; PAGE_SIZE]);
        if overlay.dirty.contains(&id) {
            overlay
                .file
                .read_exact_at(&mut page.0, ethrexdb::io::page_offset(id)?)?;
        }
        Ok(Arc::new(page))
    }
}

impl PageStore for Pages {
    fn read_pages(&self, ids: &[u64]) -> Result<ReadBatch, IoError> {
        use rayon::prelude::*;
        let outcomes = if ids.len() < 8 {
            ids.iter().map(|&id| self.read(id)).collect()
        } else {
            ids.par_iter().map(|&id| self.read(id)).collect()
        };
        Ok(ReadBatch { outcomes })
    }
    fn write_pages(&self, pages: &[WritePage<'_>]) -> Result<(), IoError> {
        use std::os::unix::fs::FileExt;
        let mut overlay = self
            .overlay
            .write()
            .map_err(|_| io::Error::other("overlay poisoned"))?;
        // A short write may already have modified an older dirty page.
        // Fail the entire overlay closed, including an in-flight cold read.
        if overlay.failed {
            return Err(io::Error::other("overlay write failed").into());
        }
        overlay.failed = true;
        for page in pages {
            overlay
                .file
                .write_all_at(&page.data.0, ethrexdb::io::page_offset(page.id)?)?;
            overlay.dirty.insert(page.id);
            overlay.length = overlay.length.max(page.id + 1);
        }
        overlay.failed = false;
        Ok(())
    }
    fn ensure_len(&self, n: u64) -> Result<(), IoError> {
        ethrexdb::io::page_offset(n)?;
        let mut o = self
            .overlay
            .write()
            .map_err(|_| io::Error::other("overlay poisoned"))?;
        o.length = o.length.max(n);
        Ok(())
    }
    fn truncate_len(&self, n: u64) -> Result<(), IoError> {
        let mut o = self
            .overlay
            .write()
            .map_err(|_| io::Error::other("overlay poisoned"))?;
        o.file.set_len(ethrexdb::io::page_offset(n)?)?;
        o.length = n;
        o.inherited = o.inherited.min(n);
        o.dirty.retain(|id| *id < n);
        Ok(())
    }
    fn len_bytes(&self) -> Result<u64, IoError> {
        ethrexdb::io::page_offset(
            self.overlay
                .read()
                .map_err(|_| io::Error::other("overlay poisoned"))?
                .length,
        )
    }
    fn sync_data(&self) -> Result<(), IoError> {
        Ok(self
            .overlay
            .read()
            .map_err(|_| io::Error::other("overlay poisoned"))?
            .file
            .sync_data()?)
    }
    fn instance_id(&self) -> u64 {
        self.lock.instance_id()
    }
    fn stats(&self) -> IoStatsSnapshot {
        self.lock.stats()
    }
    fn reset_stats(&self) {
        self.lock.reset_stats()
    }
    fn backing_file_id(&self) -> Option<(u64, u64)> {
        self.lock.backing_file_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    struct Slow(Barrier, Barrier);
    impl Snapshot for Slow {
        fn overlay(&self) -> io::Result<std::fs::File> {
            tempfile::tempfile()
        }
        fn pages(&self) -> u64 {
            3
        }
        fn code(&self, _: &[u8; 32]) -> io::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn matches(&self, _: u64, _: [u8; 32], _: [u8; 32]) -> bool {
            false
        }
        fn status(&self) -> serde_json::Value {
            serde_json::Value::Null
        }
        fn read(&self, _: u64) -> io::Result<Arc<AlignedPage>> {
            self.0.wait();
            self.1.wait();
            Ok(Arc::new(AlignedPage([42; PAGE_SIZE])))
        }
    }

    #[test]
    fn late_read_cannot_resurrect_a_retired_page() -> anyhow::Result<()> {
        let placeholder = tempfile::NamedTempFile::new()?;
        let source = Arc::new(Slow(Barrier::new(2), Barrier::new(2)));
        let pages = Follower(source.clone()).mount(
            Arc::new(ethrexdb::PosixFileStore::open(placeholder.path())?),
            source.overlay()?,
        )?;
        let reader = pages.clone();
        let pending = std::thread::spawn(move || reader.read_pages(&[2]));
        source.0.wait();
        pages.write_pages(&[WritePage {
            id: 2,
            data: &AlignedPage([7; PAGE_SIZE]),
        }])?;
        source.1.wait();
        let result = pending.join().expect("reader")?;
        assert_eq!(result.outcomes[0].as_ref().expect("page").0, [7; PAGE_SIZE]);
        pages.truncate_len(2)?;
        assert!(pages.read_pages(&[2])?.outcomes[0].is_err());
        pages.ensure_len(3)?;
        assert_eq!(
            pages.read_pages(&[2])?.outcomes[0]
                .as_ref()
                .expect("new page")
                .0,
            [0; PAGE_SIZE]
        );
        assert_eq!(placeholder.as_file().metadata()?.len(), 0);
        Ok(())
    }
}
