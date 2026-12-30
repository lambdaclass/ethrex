//! Merkle hashes that a snapshot can leave out, because a client computes them when it checks the state. The check is
//! `ethrex_storage::state_walk`.
use anyhow::Result;
use ethrex_storage::{
    api::Placement,
    state_walk::{Pages, Parts, Roots, Stored, walk},
};
use ethrexdb::{AlignedPage, PageId, PosixFileStore};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

/// Says which hashes of a stopped database follow from its accounts and slots, so that a snapshot can
/// do without them. Leftovers of destroyed contracts have hashes that nothing follows from.
pub(crate) struct Known {
    /// How many entries of each page have hashes that are right.
    entries: Vec<AtomicU8>,
}

/// The pages of the file, while [`Known`] is found out.
struct Finding<'a> {
    file: Stored<'a>,
    known: &'a Known,
}

impl Known {
    /// Compare all hashes in the state file at `path`.
    pub(crate) fn find(path: &Path) -> Result<Self> {
        let db = crate::open(path)?;
        let file = PosixFileStore::open_read_only(path)?;
        let pages = path.metadata()?.len() / ethrexdb::PAGE_SIZE as u64;
        let known = Self {
            entries: (0..pages).map(|_| AtomicU8::new(0)).collect(),
        };
        let finding = Finding {
            file: Stored::new(&file),
            known: &known,
        };
        let roots = Roots::of(&db, &finding)?;
        let root = db.durable_head().block.state_root;
        walk(
            &finding,
            roots,
            root,
            Placement::Required,
            &AtomicBool::new(false),
        )?;
        Ok(known)
    }

    /// Whether all hashes of a page with this many entries that have some are right.
    pub(crate) fn all_of(&self, page: PageId, entries: usize) -> bool {
        let known = self.entries.get(page as usize);
        known.is_some_and(|known| usize::from(known.load(Ordering::Relaxed)) == entries)
    }
}

impl Pages for Finding<'_> {
    fn want(&self, ids: &[PageId]) {
        self.file.want(ids);
    }

    fn page(&self, id: PageId) -> Result<Arc<AlignedPage>> {
        self.file.page(id)
    }

    fn hashes(&self, page: &AlignedPage, id: PageId, entry: usize, parts: Parts) -> Result<()> {
        self.file.hashes(page, id, entry, parts)?;
        // A page has room for less than 256 anchors and accounts with a storage root.
        if let Some(entries) = self.known.entries.get(id as usize) {
            entries.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}
