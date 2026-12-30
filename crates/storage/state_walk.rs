//! The check of a state file: compute every Merkle hash that it holds from its accounts and slots alone.
//!
//! EthrexDB keeps summaries of subtrees ("anchors") next to the accounts and slots, and a storage root
//! in each contract, so that a block only has to hash what it changed. Its own checks recompute the root and look
//! at the structure of the anchors, but never compare their hashes. A wrong anchor stays unnoticed until a block
//! touches its subtree. The node then computes a wrong root and refuses a valid block.
//!
//! The hashes are also a fifth of a compressed snapshot, and do not compress. A client that downloads one computes
//! all of them anyway, so it can fill in those it did not download, and compare the others.
//!
//! An anchor for a prefix `P` holds the hash of that subtree and a summary of each of its 16 children. A child with
//! many keys has an anchor of its own. By induction over the prefixes, all anchors are right if
//!
//! - the hash of each anchor follows from its 16 children,
//! - a child without an anchor of its own is what its accounts or slots give,
//! - a child with an anchor of its own has the hash of that anchor, which exists,
//! - no anchor is there without such a parent, except the topmost ones, and
//! - the topmost ones give the storage root in the account, and the state root in the header.
//!
//! Keys are stored in order, an anchor directly before everything below it. One pass over the keys is
//! enough, with one path of anchors in memory. Nothing that is stored is used to compute a hash, only
//! accounts and slots, so a result is right whatever the file said. Which of the two trees an entry belongs to
//! is a rule of the engine, which looks for it only there.
//!
//! The same pass comes to every page of the trees. So it also finds out whether each page of the file is
//! used once or free, like `Database::audit_allocator`, which reads all of them again.
use crate::{
    api::Placement,
    leaf_page::{kind, raw_value, storage_root},
};
use anyhow::{Context, Result, anyhow, ensure};
use ethrexdb::{
    AccountHash, AccountState, AlignedPage, At, CompactAnchorPrefix, Database, DbKey,
    EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, H256, PageId, PageRef, PageStore, ReadSnapshot, SlotHash,
    StorageAnchorLoc, U256,
    codec::{FlatAccountRow, FlatStorageRow},
    key::{KeyTag, NibblePath},
    merkle_v2::{
        MptChildRef, SubtreeSummary, bucket_index_from_path, combine_bucket_summaries_to_root,
        combine_children, compute_summary_from_sorted_accounts, compute_summary_from_sorted_slots,
        prefix_from_bucket_index,
    },
    page::{FanOutPageView, FreeListPage, KvPageView, PageKind, RootPage, page_kind_fast},
};
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

/// Depth of the topmost anchors in the account trie. Subtrees at this depth do not depend on each other.
const STATE_DEPTH: usize = 3;
/// More keys than this below one child without an anchor of its own are not normal: EthrexDB gives a
/// child an anchor from 20 or 80 keys on. Whole tries without anchors can be larger.
const MAX_KEYS: usize = 1 << 16;
/// A tree of pages is never this high.
const MAX_LEVEL: u8 = 16;
/// The engine cannot change the subtree of an anchor with children this far down, and makes none.
const TOO_DEEP: usize = CompactAnchorPrefix::MAX_LEN;

/// The state does not have the hashes that it should have. Any other failure can have local causes.
#[derive(Debug)]
pub struct WrongState(String);

impl std::fmt::Display for WrongState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WrongState {}

impl WrongState {
    pub fn new(what: &str) -> Self {
        Self(what.into())
    }
}

fn wrong(what: impl std::fmt::Display) -> anyhow::Error {
    WrongState(what.to_string()).into()
}

/// The engine looks for an entry only in one of its two trees, for an anchor only as far down as it makes them,
/// and for a contract's topmost anchor where the account says. If such a rule is broken for an anchor, all accounts
/// and slots are still right. The engine only finds no hashes there, and could refuse a block for that. An
/// account or slot that the engine does not find is as good as lost, so that is never only counted.
struct Places {
    /// How many were wrong, if that is no failure.
    wrong: Option<AtomicU64>,
}

impl Places {
    fn check(&self, is_right: bool, what: impl FnOnce() -> String) -> Result<()> {
        match &self.wrong {
            _ if is_right => Ok(()),
            None => Err(wrong(what())),
            Some(count) => {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }
    }
}

/// Where the two trees of a state file start.
#[derive(Clone, Copy)]
pub struct Roots {
    pub state: PageRef,
    /// Anchors of large subtrees.
    pub upper: PageRef,
    pub next_id: u64,
    /// The block of this state.
    block: u64,
    /// The list of free pages. None if the database is in use: then only a part of its pages belongs to this state.
    free: Option<PageRef>,
}

impl Roots {
    /// Of the newest state on disk, in a file that nobody writes to.
    pub fn of(db: &Database, pages: &dyn Pages) -> Result<Self> {
        let snapshot = db.begin_read(At::Head)?;
        let (generation, block, state, upper, next_id, _, _) = snapshot.ring_snapshot_info();
        // The two root pages take turns.
        let slot = generation & 1;
        let page = pages.page(slot)?;
        let (root, _) = RootPage::decode_with_major(&page, slot).context("damaged root page")?;
        ensure!(
            (
                root.generation,
                root.physical_root,
                root.merkle_root,
                root.next_id
            ) == (generation, state, upper, next_id),
            "the root page is of another state"
        );
        Ok(Self {
            state,
            upper,
            next_id,
            block: block.number,
            free: Some(root.free_list_head),
        })
    }

    /// Of the durable state that `snapshot` keeps from being changed, while blocks go on. The free pages are not
    /// checked then.
    pub fn in_use(snapshot: &ReadSnapshot) -> Self {
        let (_, block, state, upper, next_id, _, _) = snapshot.ring_snapshot_info();
        Self {
            state,
            upper,
            next_id,
            block: block.number,
            free: None,
        }
    }
}

/// Hashes of one entry: where they are on the page, and what they have to be.
pub type Parts = Vec<(usize, Vec<u8>)>;

/// The pages of a state file.
pub trait Pages: Sync {
    /// These are needed soon.
    fn want(&self, _: &[PageId]) {}
    fn page(&self, id: PageId) -> Result<Arc<AlignedPage>>;
    /// Called once for each entry with hashes that belongs to the current state.
    fn hashes(&self, page: &AlignedPage, id: PageId, entry: usize, parts: Parts) -> Result<()>;
}

/// The pages of a complete state file. Every hash in it has to be right.
pub struct Stored<'a> {
    file: &'a dyn PageStore,
    /// Read before they were asked for, which saves many small reads.
    ahead: Vec<Mutex<HashMap<PageId, Arc<AlignedPage>>>>,
}

impl<'a> Stored<'a> {
    pub fn new(file: &'a dyn PageStore) -> Self {
        Self {
            file,
            ahead: (0..64).map(|_| Mutex::default()).collect(),
        }
    }

    fn ahead(&self, id: PageId) -> MutexGuard<'_, HashMap<PageId, Arc<AlignedPage>>> {
        let part = &self.ahead[id as usize % self.ahead.len()];
        part.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl Pages for Stored<'_> {
    fn want(&self, ids: &[PageId]) {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        // Whoever needs a page that could not be read here tries again, and gets the error.
        if let Ok(batch) = self.file.read_pages(&ids) {
            for (id, page) in ids.into_iter().zip(batch.outcomes) {
                if let Ok(page) = page {
                    self.ahead(id).insert(id, page);
                }
            }
        }
    }

    fn page(&self, id: PageId) -> Result<Arc<AlignedPage>> {
        if let Some(page) = self.ahead(id).remove(&id) {
            return Ok(page);
        }
        let mut batch = self.file.read_pages(&[id])?;
        let page = batch.outcomes.pop().context("no page was read")?;
        Ok(page?)
    }

    fn hashes(&self, page: &AlignedPage, _: PageId, _: usize, parts: Parts) -> Result<()> {
        ensure!(
            has(page, &parts),
            wrong("a hash that is stored next to the accounts and slots is wrong")
        );
        Ok(())
    }
}

/// What a walk came across.
#[derive(Debug, Default)]
pub struct Walked {
    /// Hashes of all bytecode that accounts have.
    pub codes: HashSet<[u8; 32]>,
    pub accounts: u64,
    pub slots: u64,
    pub anchors: u64,
    /// Entries in a place where the engine does not look for them, if that was allowed.
    pub misplaced: u64,
}

/// Whether the page has exactly these hashes already.
pub fn has(page: &AlignedPage, parts: &Parts) -> bool {
    parts
        .iter()
        .all(|(at, bytes)| page.0.get(*at..at + bytes.len()) == Some(bytes))
}

/// Who uses each page of the file.
struct Owners {
    /// The page that refers to this one, or [`ROOT`]. 0 is a root page of the file, which refers to none.
    owners: Vec<AtomicU32>,
    /// Pages that were read and found right.
    visited: Vec<AtomicBool>,
}

const ROOT: u32 = 1;

impl Owners {
    fn new(roots: Roots) -> Result<Self> {
        // 16 TB. More would need wider numbers here.
        ensure!(
            roots.next_id >= 2 && roots.next_id < u64::from(u32::MAX),
            "the state file has an unsupported size"
        );
        let owners = Self {
            owners: (0..roots.next_id).map(|_| AtomicU32::new(0)).collect(),
            visited: (0..roots.next_id).map(|_| AtomicBool::new(false)).collect(),
        };
        for root in [roots.state, roots.upper] {
            if !root.is_null() {
                ensure!(
                    owners.claim(root.id, ROOT)?,
                    "both trees have the same root"
                );
            }
        }
        Ok(owners)
    }

    fn claim(&self, page: PageId, owner: u32) -> Result<bool> {
        let slot = self
            .owners
            .get(page as usize)
            .filter(|_| page >= 2)
            .with_context(|| format!("page {page} is out of range"))?;
        match slot.compare_exchange(0, owner, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => Ok(true),
            Err(before) if before == owner => Ok(false),
            Err(_) => Err(anyhow!("page {page} is used twice")),
        }
    }

    /// A page with all of its children. Several threads can come to the same one, and all find the same.
    fn visit(&self, page: PageId, children: &mut [PageId]) -> Result<()> {
        if self.visited[page as usize].load(Ordering::Acquire) {
            return Ok(());
        }
        children.sort_unstable();
        ensure!(
            children.array_windows().all(|[a, b]| a != b),
            "page {page} refers to another one twice"
        );
        for child in children {
            self.claim(*child, page as u32)?;
        }
        self.visited[page as usize].store(true, Ordering::Release);
        Ok(())
    }

    /// Every page must be used by a tree and visited, or belong to the list of free pages.
    fn finish(self, pages: &dyn Pages, roots: Roots, free: PageRef) -> Result<()> {
        let mut next = free;
        let mut end = 0;
        while !next.is_null() {
            ensure!(
                self.claim(next.id, ROOT)?,
                "the list of free pages is damaged"
            );
            self.visit(next.id, &mut [])?;
            let page = pages.page(next.id)?;
            let list = FreeListPage::decode(&page, Some(next), roots.next_id)
                .context("the list of free pages is damaged")?;
            for extent in list.extents {
                ensure!(extent.first_id >= end, "free pages are out of order");
                end = extent.end_id().context("damaged list of free pages")?;
                for page in extent.first_id..end {
                    ensure!(self.claim(page, ROOT)?, "page {page} is used and free");
                    self.visit(page, &mut [])?;
                }
            }
            next = list.next_page;
        }
        let unused = self.visited.iter().skip(2);
        let unused = unused.map(|visited| visited.load(Ordering::Relaxed));
        if let Some(page) = unused.into_iter().position(|visited| !visited) {
            return Err(anyhow!("page {} is neither used nor free", page + 2));
        }
        Ok(())
    }
}

/// Go through the state below `roots`, and give each of its hashes to `pages`. The accounts must have
/// this state root, and every page of the file one use, unless the database is in use. With
/// [`Placement::Reported`], anchors in a wrong place are only counted.
pub fn walk(
    pages: &dyn Pages,
    roots: Roots,
    state_root: H256,
    placement: Placement,
    stop: &AtomicBool,
) -> Result<Walked> {
    let places = Places {
        wrong: match placement {
            Placement::Required => None,
            Placement::Reported => Some(AtomicU64::new(0)),
        },
    };
    let (accounts, slots, anchors) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let codes = Mutex::new(HashSet::new());
    let owners = Owners::new(roots)?;
    let buckets = (0..1usize << (4 * STATE_DEPTH))
        .into_par_iter()
        // One at a time and in order: neighbours share pages.
        .with_max_len(1)
        .map(|index| {
            let prefix = prefix_from_bucket_index(index, STATE_DEPTH);
            let mut walker = Walker::new(pages, &places, roots.block);
            let range = Range::new(prefix)?;
            let leaves = |tree| Leaves::new(pages, &owners, &places, roots, tree, &range, stop);
            // Few entries of each tree are in memory at a time.
            let (mut upper, mut lower) = (leaves(Tree::Upper), leaves(Tree::State));
            let (mut next_upper, mut next_lower) = (upper.next()?, lower.next()?);
            loop {
                let from_upper = match (&next_upper, &next_lower) {
                    (Some(upper), Some(lower)) => {
                        places.check(upper.key != lower.key, || {
                            format!("{:?} is in both trees", upper.key)
                        })?;
                        upper.key < lower.key
                    }
                    (upper, None) if upper.is_none() => break,
                    (upper, _) => upper.is_some(),
                };
                let (next, tree) = match from_upper {
                    true => (&mut next_upper, &mut upper),
                    false => (&mut next_lower, &mut lower),
                };
                if let Some(entry) = std::mem::replace(next, tree.next()?) {
                    walker.entry(entry)?;
                }
            }
            let (summary, walked) = walker.finish()?;
            accounts.fetch_add(walked.accounts, Ordering::Relaxed);
            slots.fetch_add(walked.slots, Ordering::Relaxed);
            anchors.fetch_add(walked.anchors, Ordering::Relaxed);
            codes
                .lock()
                .map_err(|_| anyhow!("a check crashed"))?
                .extend(walked.codes);
            if let Some((prefix, _)) = &summary {
                debug_assert_eq!(bucket_index_from_path(prefix, STATE_DEPTH), index);
            }
            Ok(summary.map_or(SubtreeSummary::Empty, |(_, summary)| summary))
        })
        .collect::<Result<Vec<_>>>()?;
    let root = combine_bucket_summaries_to_root(STATE_DEPTH, &buckets);
    if root != state_root {
        return Err(wrong(format!(
            "the accounts give the state root {root:?}, expected {state_root:?}"
        )));
    }
    if let Some(free) = roots.free {
        owners.finish(pages, roots, free)?;
    }
    Ok(Walked {
        codes: codes.into_inner().map_err(|_| anyhow!("a check crashed"))?,
        accounts: accounts.into_inner(),
        slots: slots.into_inner(),
        anchors: anchors.into_inner(),
        misplaced: places.wrong.map_or(0, AtomicU64::into_inner),
    })
}

/// The keys of one bucket.
struct Range {
    /// The first byte of its keys.
    first: u8,
    low: DbKey,
    high: DbKey,
}

impl Range {
    fn new(prefix: NibblePath) -> Result<Self> {
        let first = prefix.get(0) << 4 | prefix.get(1);
        let mut last = [0xff; 32];
        last[0] = first;
        last[1] = prefix.get(2) << 4 | 15;
        // Shorter keys come before all others that begin like them. None is allowed, so somebody has to
        // see them.
        let mut len = prefix.len();
        while len > 0 && prefix.get(len - 1) == 0 {
            len -= 1;
        }
        Ok(Self {
            first,
            low: DbKey {
                path: prefix.slice(0, len),
                tag: KeyTag::StateNode,
            },
            high: DbKey::flat_storage(AccountHash(H256(last)), SlotHash(H256([0xff; 32]))),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tree {
    /// Accounts and slots, and the anchors next to them that no other anchor is below.
    State,
    /// All other anchors.
    Upper,
}

struct Entry {
    tree: Tree,
    key: DbKey,
    /// As the engine gives it. References to other entries of the page are resolved.
    value: Value,
    page: Arc<AlignedPage>,
    id: PageId,
    index: usize,
}

/// The value of an account takes at most 115 bytes: its generation, three lengths, nonce, balance, storage
/// root and code hash. That of a slot is shorter, and those of anchors are read from the page.
struct Value([u8; 128], usize);

impl Value {
    fn bytes(&self) -> &[u8] {
        &self.0[..self.1]
    }
}

/// Reads the entries of one bucket in the order of their keys. Holds one leaf, and the references of one path
/// to it.
struct Leaves<'a> {
    pages: &'a dyn Pages,
    owners: &'a Owners,
    places: &'a Places,
    tree: Tree,
    next_id: u64,
    range: &'a Range,
    stop: &'a AtomicBool,
    /// Pages to read, the next one last.
    left: Vec<Node>,
    entries: std::vec::IntoIter<Entry>,
}

/// A reference to a page, and what the pages above say about it.
struct Node {
    page: PageRef,
    /// None for the root of a tree.
    level: Option<u8>,
    /// All keys below are from the first on and before the second.
    low: Option<DbKey>,
    high: Option<DbKey>,
}

impl Node {
    fn holds(&self, key: &DbKey) -> bool {
        self.low.is_none_or(|low| low <= *key) && self.high.is_none_or(|high| *key < high)
    }

    fn overlaps(&self, range: &Range) -> bool {
        self.low.is_none_or(|low| low <= range.high)
            && self.high.is_none_or(|high| range.low < high)
    }
}

impl<'a> Leaves<'a> {
    fn new(
        pages: &'a dyn Pages,
        owners: &'a Owners,
        places: &'a Places,
        roots: Roots,
        tree: Tree,
        range: &'a Range,
        stop: &'a AtomicBool,
    ) -> Self {
        let root = Node {
            page: match tree {
                Tree::State => roots.state,
                Tree::Upper => roots.upper,
            },
            level: None,
            low: None,
            high: None,
        };
        Self {
            pages,
            owners,
            places,
            tree,
            next_id: roots.next_id,
            range,
            stop,
            left: match root.page.is_null() {
                true => Vec::new(),
                false => vec![root],
            },
            entries: Vec::new().into_iter(),
        }
    }

    fn next(&mut self) -> Result<Option<Entry>> {
        loop {
            if let Some(entry) = self.entries.next() {
                return Ok(Some(entry));
            }
            let Some(node) = self.left.pop() else {
                return Ok(None);
            };
            self.open(node)?;
        }
    }

    fn open(&mut self, node: Node) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Relaxed), "the check was stopped");
        let id = node.page.id;
        let page = self.pages.page(id)?;
        if node.level.is_none() && page_kind_fast(&page) == Some(PageKind::FanOut) {
            return self.open_root(node, &page);
        }
        let view = KvPageView::decode(&page, Some(node.page), None, Some(self.next_id))
            .context("damaged page")?;
        let level = view.header.tree_level;
        ensure!(
            node.level.is_none_or(|expected| expected == level) && level < MAX_LEVEL,
            "a page is on a wrong level of the tree"
        );
        // Keys in order and between those that the page above gives. So no entry can hide from the bucket that
        // it belongs to.
        let mut last = None;
        for index in 0..view.len() {
            let key = view.key_at(index);
            ensure!(
                node.holds(&key) && last.is_none_or(|last| last < key),
                WrongState("a key is not in its place".into())
            );
            last = Some(key);
        }
        if view.is_branch() {
            let level = level.checked_sub(1).context("damaged page")?;
            let first = [(view.header.aux_ref, node.low)];
            let others = (0..view.len()).map(|at| (view.child_ref_at(at), Some(view.key_at(at))));
            let all: Vec<_> = first.into_iter().chain(others).collect();
            let mut ids: Vec<_> = all.iter().map(|(page, _)| page.id).collect();
            self.owners.visit(id, &mut ids)?;
            let ends = all.iter().skip(1).map(|(_, low)| *low).chain([node.high]);
            let mut children: Vec<_> = all
                .iter()
                .zip(ends)
                .map(|((page, low), high)| Node {
                    page: *page,
                    level: Some(level),
                    low: *low,
                    high,
                })
                .filter(|child| child.overlaps(self.range))
                .collect();
            if level == 0 {
                let ids: Vec<_> = children.iter().map(|child| child.page.id).collect();
                self.pages.want(&ids);
            }
            children.reverse();
            self.left.append(&mut children);
            return Ok(());
        }
        self.owners.visit(id, &mut [])?;
        let mut entries = Vec::with_capacity(view.len());
        for index in 0..view.len() {
            let key = view.key_at(index);
            if key < self.range.low || key > self.range.high {
                continue;
            }
            let value = view.with_value_at(index, |bytes| {
                read_value(&key, Some((self.tree, self.places)), bytes)
            })?;
            entries.push(Entry {
                tree: self.tree,
                key,
                value,
                page: page.clone(),
                id,
                index,
            });
        }
        self.entries = entries.into_iter();
        Ok(())
    }

    /// A page with a child for each first byte of a key.
    fn open_root(&mut self, node: Node, page: &AlignedPage) -> Result<()> {
        let view = FanOutPageView::decode(page, Some(node.page), Some(self.next_id))
            .context("damaged page")?;
        let mut children: Vec<_> = view.iter_non_null().map(|(_, child, _)| child.id).collect();
        self.owners.visit(node.page.id, &mut children)?;
        let start = |byte: u8| {
            let path = NibblePath::from_nibbles(&[byte >> 4, byte & 15]).map_err(wrong)?;
            let tag = KeyTag::StateNode;
            anyhow::Ok(DbKey { path, tag })
        };
        let first = self.range.first;
        if let Some((child, level)) = view.child(first) {
            self.left.push(Node {
                page: child,
                level: Some(level),
                low: Some(start(first)?),
                high: first.checked_add(1).map(start).transpose()?,
            });
        }
        Ok(())
    }
}

/// Read a page again that has got computed hashes. Before that, some of its bytes were zero, and the engine can
/// have rules for what is there now. A page that it does not understand must not get into a database.
pub fn read_again(page: &AlignedPage) -> Result<()> {
    let view = KvPageView::decode(page, None, None, None).map_err(wrong)?;
    for index in 0..view.len() {
        let key = view.key_at(index);
        view.with_value_at(index, |bytes| {
            read_value(&key, None, bytes)?;
            if key.tag == KeyTag::FlatAccount {
                FlatAccountRow::decode_for_format(bytes, true).map_err(wrong)?;
            }
            anyhow::Ok(())
        })?;
    }
    view.verify_local_singleton_hashes().map_err(wrong)
}

/// Keep the value of an account or slot. That of an anchor is read from the page later, with the places of
/// its hashes. Here it has to be one that the engine understands, also if nothing uses it any more, and in the
/// right `tree`.
fn read_value(key: &DbKey, tree: Option<(Tree, &Places)>, bytes: &[u8]) -> Result<Value> {
    let is_in = |right: Tree| match tree {
        Some((tree, places)) => {
            places.check(tree == right, || format!("{key:?} is in the wrong tree"))
        }
        None => Ok(()),
    };
    let has_children = |is_right: bool| match tree {
        Some((_, places)) => {
            places.check(is_right, || format!("the anchor {key:?} has no children"))
        }
        None => Ok(()),
    };
    let mut value = Value([0; 128], 0);
    match key.tag {
        KeyTag::FlatAccount | KeyTag::FlatStorage => {
            if matches!(tree, Some((Tree::Upper, _))) {
                return Err(wrong(format!(
                    "{key:?} is where the engine does not find it"
                )));
            }
            let target = value.0.get_mut(..bytes.len()).context("damaged page")?;
            target.copy_from_slice(bytes);
            value.1 = bytes.len();
        }
        KeyTag::StateMerkleAnchor => {
            let summary = SubtreeSummary::decode_for_format(bytes, true).map_err(wrong)?;
            // Only the topmost ones of the account trie are there for few keys as well.
            let is_top = key.path.len() == STATE_DEPTH;
            has_children(is_top || summary.inline_children().is_some())?;
            is_in(
                match summary.is_leaf_split() && key.path.len() > STATE_DEPTH {
                    true => Tree::State,
                    false => Tree::Upper,
                },
            )?;
        }
        KeyTag::StorageMerkleAnchor => {
            let (_, summary) =
                SubtreeSummary::decode_storage_for_format(bytes, true).map_err(wrong)?;
            // Also if it is of an earlier contract: the engine would leave it behind when it makes one with
            // children in the other tree.
            has_children(summary.inline_children().is_some())?;
            is_in(match summary.is_leaf_split() {
                true => Tree::State,
                false => Tree::Upper,
            })?;
        }
        KeyTag::StateNode | KeyTag::StorageNode => {}
    }
    Ok(value)
}

/// The value of an account or a slot, as far as hashing needs it.
trait Leaf: Sized {
    /// Whether this is the trie of the accounts. Only an anchor there can refer to an entry on its own page.
    const IS_STATE: bool;

    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary;
}

impl Leaf for AccountState {
    const IS_STATE: bool = true;

    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary {
        compute_summary_from_sorted_accounts(leaves)
    }
}

impl Leaf for U256 {
    const IS_STATE: bool = false;

    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary {
        compute_summary_from_sorted_slots(leaves)
    }
}

/// An anchor whose subtree is being read.
struct Anchor {
    prefix: NibblePath,
    page: Arc<AlignedPage>,
    id: PageId,
    index: usize,
    /// Where its summary is on the page.
    start: usize,
    end: usize,
    /// Summaries of the children so far. None if it summarizes its keys without children.
    children: Option<Box<[SubtreeSummary; 16]>>,
    /// Children that say that they have an anchor of their own, and those that say that it is in the state's
    /// tree.
    split: u16,
    beside: u16,
    /// The child that is being read, and whether it had an anchor of its own.
    child: usize,
    anchored: bool,
}

impl Anchor {
    fn summary(&self) -> &[u8] {
        &self.page.0[self.start..self.end]
    }
}

/// An anchor with its children, as older versions of the engine wrote it. Each child has the general form
/// there, without a tag of its own.
const GENERAL_CHILDREN: u8 = 4;
/// The same with short forms for most children.
const SHORT_CHILDREN: u8 = 5;

/// Position of each child's summary in that of an anchor, by its tag.
fn children(summary: &[u8]) -> Option<[(u8, usize); 16]> {
    let is_general = *summary.first()? == GENERAL_CHILDREN;
    let mut at = 1 + node_len(summary.get(1..)?)?;
    let mut all = [(0, 0); 16];
    for child in &mut all {
        let tag = match is_general {
            true => 3,
            false => {
                at += 1;
                *summary.get(at - 1)?
            }
        };
        *child = (tag, at);
        at += match tag {
            0 => 0,
            1 | 2 | 4 => 32,
            3 => 2 + usize::from(u16::from_le_bytes(*summary.get(at..)?.first_chunk()?)),
            5 => 34,
            _ => return None,
        };
    }
    (at == summary.len()).then_some(all)
}

/// Length of a node's path and hash.
fn node_len(node: &[u8]) -> Option<usize> {
    let path = 1 + usize::from(*node.first()?).div_ceil(2);
    Some(match *node.get(path)? {
        0 => path + 33,
        inline @ 1..=31 => path + 1 + usize::from(inline),
        _ => path + 1,
    })
}

/// The tree with the anchor of a child, if it has one of its own.
fn tree_of(summary: &[u8], (tag, at): (u8, usize)) -> Option<Tree> {
    match (tag, summary.get(at + 2)) {
        (2, _) | (3, Some(3)) => Some(Tree::Upper),
        (4, _) | (3, Some(6)) => Some(Tree::State),
        _ => None,
    }
}

/// Writes the parts of one summary that are hashes, and compares the others.
struct Expect<'a> {
    page: &'a AlignedPage,
    has_references: bool,
    summary: &'a [u8],
    start: usize,
    parts: Parts,
}

impl Expect<'_> {
    fn same(&self, at: usize, bytes: &[u8]) -> Option<()> {
        (self.summary.get(at..at + bytes.len())? == bytes).then_some(())
    }

    fn part(&mut self, at: usize, bytes: &[u8]) -> Option<()> {
        self.summary.get(at..at + bytes.len())?;
        self.parts.push((self.start + at, bytes.to_vec()));
        Some(())
    }

    /// The path of a branch and its hash, or the branch itself if it is short.
    fn node(&mut self, at: usize, computed: &SubtreeSummary) -> Option<()> {
        let (path, reference) = branch(computed)?;
        self.same(at, &[path.len() as u8])?;
        self.same(at + 1, path.packed_bytes())?;
        let at = at + 1 + path.packed_len();
        match reference {
            MptChildRef::Hash(hash) => {
                self.same(at, &[0])?;
                self.part(at + 1, &hash.0)
            }
            MptChildRef::Inline { len, bytes } => {
                self.same(at, &[len])?;
                self.same(at + 1, bytes.get(..len.into())?)
            }
            MptChildRef::Empty => None,
        }
    }

    /// A summary without children, `len` bytes long.
    fn plain(&mut self, at: usize, len: usize, computed: &SubtreeSummary) -> Option<()> {
        match (*self.summary.get(at)?, computed) {
            (0, SubtreeSummary::Empty) => (len == 1).then_some(()),
            (1, SubtreeSummary::SingleLeaf { key, value_rlp }) => {
                let value = value_rlp.as_slice();
                self.part(at + 1, key.packed_bytes())?;
                self.same(at + 33, &(value.len() as u16).to_le_bytes())?;
                self.part(at + 35, value)?;
                (len == 35 + value.len()).then_some(())
            }
            (2 | 3 | 6, _) => {
                self.node(at + 1, computed)?;
                (len == 1 + node_len(&self.summary[at + 1..])?).then_some(())
            }
            _ => None,
        }
    }

    fn child(
        &mut self,
        (tag, at): (u8, usize),
        path: &NibblePath,
        computed: &SubtreeSummary,
    ) -> Option<()> {
        // `path` is what the engine takes for the place of a child in short form: below the branch that the
        // anchor names, which is further down if there is only one child.
        match tag {
            0 => matches!(computed, SubtreeSummary::Empty).then_some(()),
            1 | 2 | 4 => match branch(computed)? {
                (found, MptChildRef::Hash(hash)) if found == *path => self.part(at, &hash.0),
                _ => None,
            },
            3 => {
                let len = u16::from_le_bytes(*self.summary.get(at..)?.first_chunk()?);
                self.plain(at + 2, len.into(), computed)
            }
            // The place of the account on this page, and its hash.
            5 if self.has_references => {
                let SubtreeSummary::SingleLeaf { key, .. } = computed else {
                    return None;
                };
                if key.to_nibble_path().slice(0, path.len()) != *path {
                    return None;
                }
                let entry = u16::from_le_bytes(*self.summary.get(at..)?.first_chunk()?);
                let view = KvPageView::from_verified_cached(self.page).ok()?;
                let account = DbKey {
                    path: key.to_nibble_path(),
                    tag: KeyTag::FlatAccount,
                };
                if usize::from(entry) >= view.len() || view.key_at(entry.into()) != account {
                    return None;
                }
                match computed.to_child_ref(path.len()) {
                    MptChildRef::Hash(hash) => self.part(at + 2, &hash.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// The hashes that an anchor must have if it covers `computed`. None if anything else in it is different.
fn expected(anchor: &Anchor, computed: &SubtreeSummary, has_references: bool) -> Option<Parts> {
    let summary = anchor.summary();
    let mut expect = Expect {
        page: &anchor.page,
        has_references,
        summary,
        start: anchor.start,
        parts: Vec::new(),
    };
    match &anchor.children {
        None => expect.plain(0, summary.len(), computed)?,
        Some(all) => {
            expect.node(1, computed)?;
            let (own_path, _) = branch(computed)?;
            for (child, place) in children(summary)?.into_iter().enumerate() {
                let mut path = own_path;
                path.push(child as u8).ok()?;
                expect.child(place, &path, &all[child])?;
            }
        }
    }
    let parts = expect.parts;
    is_read_as(anchor, &parts, computed).then_some(parts)
}

/// Whether the engine reads the summary of an anchor, with these parts in place, as what was computed.
fn is_read_as(anchor: &Anchor, parts: &Parts, computed: &SubtreeSummary) -> bool {
    let read = || {
        let mut summary = anchor.summary().to_vec();
        for (at, bytes) in parts {
            let at = at.checked_sub(anchor.start)?;
            summary
                .get_mut(at..at + bytes.len())?
                .copy_from_slice(bytes);
        }
        if let Some(children_computed) = &anchor.children
            && summary[0] == SHORT_CHILDREN
        {
            // The engine resolves references to accounts on the page in the same way before it decodes.
            let mut resolved = summary[..1 + node_len(&summary[1..])?].to_vec();
            for (child, (tag, at)) in children(&summary)?.into_iter().enumerate() {
                let len = match tag {
                    0 => 0,
                    1 | 2 | 4 => 32,
                    3 => 2 + usize::from(u16::from_le_bytes(*summary[at..].first_chunk()?)),
                    _ => {
                        let leaf = children_computed[child].encode();
                        resolved.push(3);
                        resolved.extend_from_slice(&(leaf.len() as u16).to_le_bytes());
                        resolved.extend_from_slice(&leaf);
                        continue;
                    }
                };
                resolved.push(tag);
                resolved.extend_from_slice(&summary[at..at + len]);
            }
            summary = resolved;
        }
        SubtreeSummary::decode_for_format(&summary, true).ok()
    };
    let Some(read) = read() else {
        return false;
    };
    match (&anchor.children, read.inline_children()) {
        (None, None) => same(&read, computed),
        (Some(children), Some(read_children)) => {
            let mut all = read_children
                .to_summary_array()
                .into_iter()
                .zip(&**children);
            branch(&read) == branch(computed) && all.all(|(read, computed)| same(&read, computed))
        }
        _ => false,
    }
}

/// Whether two summaries describe the same subtree. Whether a child has an anchor of its own is compared
/// elsewhere.
fn same(read: &SubtreeSummary, computed: &SubtreeSummary) -> bool {
    use SubtreeSummary::{Empty, SingleLeaf};
    match (read, computed) {
        (Empty, Empty) => true,
        (SingleLeaf { .. }, SingleLeaf { .. }) => read == computed,
        _ => branch(read).is_some() && branch(read) == branch(computed),
    }
}

/// Position and hash of a branch.
fn branch(summary: &SubtreeSummary) -> Option<(NibblePath, MptChildRef)> {
    match summary {
        SubtreeSummary::BranchAt {
            branch_path,
            branch_ref,
        }
        | SubtreeSummary::SplitBranchAt {
            branch_path,
            branch_ref,
        }
        | SubtreeSummary::CoLocatedSplitBranchAt {
            branch_path,
            branch_ref,
        }
        | SubtreeSummary::SplitBranch16 {
            branch_path,
            branch_ref,
            ..
        } => Some((branch_path.to_nibble_path(), *branch_ref)),
        _ => None,
    }
}

/// One trie, read in the order of its keys.
struct Trie<L> {
    anchors: Vec<Anchor>,
    /// Keys below the current child of the innermost anchor, or of a trie without anchors.
    keys: Vec<(NibblePath, L)>,
    /// What the topmost anchor covers, once it is complete.
    top: Option<(NibblePath, SubtreeSummary)>,
}

impl<L> Default for Trie<L> {
    fn default() -> Self {
        Self {
            anchors: Vec::new(),
            keys: Vec::new(),
            top: None,
        }
    }
}

impl<L: Leaf> Trie<L> {
    /// Finish everything that `path` is not below.
    fn enter(&mut self, pages: &dyn Pages, path: &NibblePath) -> Result<()> {
        while let Some(anchor) = self.anchors.last()
            && !path.starts_with(&anchor.prefix)
        {
            self.close(pages)?;
        }
        if let Some(anchor) = self.anchors.last()
            && anchor.children.is_some()
        {
            // The same prefix again, from the other tree.
            ensure!(
                path.len() > anchor.prefix.len(),
                wrong(format!("the anchor at {path:?} is there twice"))
            );
            let next = path.get(anchor.prefix.len()).into();
            self.move_to(next)?;
        }
        Ok(())
    }

    /// Finish the children of the innermost anchor up to `next`, without that one.
    fn move_to(&mut self, next: usize) -> Result<()> {
        let Some(anchor) = self.anchors.last_mut() else {
            return Ok(());
        };
        let Some(children) = &mut anchor.children else {
            return Ok(());
        };
        while anchor.child < next {
            let split = anchor.split >> anchor.child & 1 == 1;
            if split != anchor.anchored || (split && !self.keys.is_empty()) {
                return Err(wrong(format!(
                    "child {:x} of the anchor at {:?} has an anchor or lacks one",
                    anchor.child, anchor.prefix
                )));
            }
            if !split {
                children[anchor.child] = L::summary(&self.keys);
                self.keys.clear();
            }
            anchor.anchored = false;
            anchor.child += 1;
        }
        Ok(())
    }

    /// Finish the innermost anchor.
    fn close(&mut self, pages: &dyn Pages) -> Result<()> {
        self.move_to(16)?;
        let Some(anchor) = self.anchors.pop() else {
            return Ok(());
        };
        let computed = match &anchor.children {
            None => L::summary(&self.keys),
            Some(children) => combine_children(anchor.prefix, children),
        };
        if anchor.children.is_none() {
            self.keys.clear();
        }
        let parts = expected(&anchor, &computed, L::IS_STATE).ok_or_else(|| {
            wrong(format!(
                "the anchor at {:?} does not match its keys",
                anchor.prefix
            ))
        })?;
        pages.hashes(&anchor.page, anchor.id, anchor.index, parts)?;
        match self.anchors.last_mut() {
            Some(parent) => {
                if let Some(children) = &mut parent.children {
                    children[parent.child] = computed;
                }
            }
            None => self.top = Some((anchor.prefix, computed)),
        }
        Ok(())
    }

    /// `prefix` is within the trie. `is_top` says whether an anchor may be there without a parent.
    fn anchor(
        &mut self,
        pages: &dyn Pages,
        places: &Places,
        prefix: NibblePath,
        entry: Entry,
        value: std::ops::Range<usize>,
        is_top: bool,
    ) -> Result<()> {
        let bad = |why: &str| wrong(format!("the anchor at {prefix:?} {why}"));
        self.enter(pages, &prefix)?;
        match self.anchors.last_mut() {
            None if is_top && self.keys.is_empty() && self.top.is_none() => {}
            None => return Err(bad("has no parent")),
            Some(parent) => {
                let depth = parent.prefix.len();
                if prefix.len() != depth + 1 {
                    return Err(bad("is not in its place"));
                }
                let child = prefix.get(depth);
                let expected = parent.children.is_some()
                    && !parent.anchored
                    && self.keys.is_empty()
                    && parent.split >> child & 1 == 1;
                let named = match parent.beside >> child & 1 == 1 {
                    true => Tree::State,
                    false => Tree::Upper,
                };
                if !expected {
                    return Err(bad("is not in its place"));
                }
                parent.anchored = true;
                places.check(named == entry.tree, || {
                    format!("the anchor at {prefix:?} is not in the tree that its parent names")
                })?;
            }
        }
        let summary = &entry.page.0[value.clone()];
        let (mut split, mut beside, mut computed) = (0, 0, None);
        match summary.first() {
            Some(&(GENERAL_CHILDREN | SHORT_CHILDREN)) if prefix.len() < 64 => {
                places.check(prefix.len() < TOO_DEEP, || {
                    format!("the anchor at {prefix:?} is too far down")
                })?;
                let children = children(summary).ok_or_else(|| bad("is damaged"))?;
                for (index, child) in children.into_iter().enumerate() {
                    let tree = tree_of(summary, child);
                    split |= u16::from(tree.is_some()) << index;
                    beside |= u16::from(tree == Some(Tree::State)) << index;
                }
                computed = Some(Box::new([const { SubtreeSummary::Empty }; 16]));
            }
            // `read_value` has looked whether that is allowed there.
            Some(0..=2) => {}
            _ => return Err(bad("is of an unknown kind")),
        }
        self.anchors.push(Anchor {
            prefix,
            page: entry.page,
            id: entry.id,
            index: entry.index,
            start: value.start,
            end: value.end,
            children: computed,
            split,
            beside,
            child: 0,
            anchored: false,
        });
        Ok(())
    }

    fn key(&mut self, pages: &dyn Pages, path: NibblePath, leaf: L) -> Result<()> {
        self.enter(pages, &path)?;
        if self.anchors.last().is_some_and(|anchor| anchor.anchored) {
            return Err(wrong(format!(
                "the anchor above {path:?} does not cover it"
            )));
        }
        if self.top.is_some() || self.keys.last().is_some_and(|(last, _)| *last >= path) {
            return Err(wrong(format!("{path:?} is out of order")));
        }
        // A limit of this check, and no proof of anything.
        ensure!(
            self.keys.len() < MAX_KEYS,
            "too many keys without an anchor at {path:?} to check them"
        );
        self.keys.push((path, leaf));
        Ok(())
    }

    /// Finish the trie, and give what its topmost anchor covers.
    fn finish(&mut self, pages: &dyn Pages) -> Result<Option<(NibblePath, SubtreeSummary)>> {
        while !self.anchors.is_empty() {
            self.close(pages)?;
        }
        Ok(self.top.take())
    }
}

struct Walker<'a> {
    pages: &'a dyn Pages,
    places: &'a Places,
    state: Trie<AccountState>,
    account: Option<Account>,
    /// No storage can have a later generation yet.
    newest: u64,
    walked: Walked,
}

struct Account {
    hash: H256,
    path: NibblePath,
    row: FlatAccountRow,
    /// Where it says that the topmost anchor of its storage is, and where that was.
    says: StorageAnchorLoc,
    top: Option<Tree>,
    /// Of the account itself.
    page: Arc<AlignedPage>,
    id: PageId,
    index: usize,
    storage: Trie<U256>,
}

impl<'a> Walker<'a> {
    fn new(pages: &'a dyn Pages, places: &'a Places, block: u64) -> Self {
        Self {
            pages,
            places,
            state: Trie::default(),
            account: None,
            newest: block.saturating_add(1),
            walked: Walked::default(),
        }
    }

    /// A contract that block `N` creates, or whose storage it clears, gets the generation `N + 1`. In a
    /// database that was loaded as a whole, all have 1. That is what separates it from the leftovers of
    /// an earlier contract at the same address. Slots and anchors of a later generation than this state can have
    /// would become part of a contract that a later block creates, so they are wrong also without an account.
    fn generation(&self, key: &DbKey, generation: u64) -> Result<u64> {
        if generation > self.newest {
            return Err(wrong(format!(
                "{key:?} has the storage generation {generation}, but the newest is {}",
                self.newest
            )));
        }
        Ok(generation)
    }

    fn entry(&mut self, entry: Entry) -> Result<()> {
        let damaged = || wrong("damaged entry");
        let key = entry.key;
        match key.tag {
            KeyTag::StateMerkleAnchor => {
                self.finish_account()?;
                self.walked.anchors += 1;
                let value = raw_value(&entry.page.0, entry.index).ok_or_else(damaged)?;
                let is_top = key.path.len() == STATE_DEPTH;
                self.state
                    .anchor(self.pages, self.places, key.path, entry, value, is_top)
            }
            KeyTag::FlatAccount => {
                self.finish_account()?;
                self.walked.accounts += 1;
                let (row, says) =
                    FlatAccountRow::decode_for_format(entry.value.bytes(), true).map_err(wrong)?;
                self.generation(&key, row.storage_generation)?;
                if row.account.code_hash != EMPTY_KECCAK_HASH {
                    self.walked.codes.insert(row.account.code_hash.0);
                }
                self.account = Some(Account {
                    hash: key.path.prefix_h256().ok_or_else(damaged)?,
                    path: key.path,
                    row,
                    says,
                    top: None,
                    page: entry.page,
                    id: entry.id,
                    index: entry.index,
                    storage: Trie::default(),
                });
                Ok(())
            }
            KeyTag::StorageMerkleAnchor | KeyTag::FlatStorage => {
                let value = raw_value(&entry.page.0, entry.index);
                let (row, generation) = match key.tag {
                    KeyTag::FlatStorage => {
                        let row = FlatStorageRow::decode(entry.value.bytes()).map_err(wrong)?;
                        (Some(row), row.storage_generation)
                    }
                    _ => {
                        let bytes = value.clone().and_then(|at| entry.page.0[at].first_chunk());
                        (None, u64::from_le_bytes(*bytes.ok_or_else(damaged)?))
                    }
                };
                self.generation(&key, generation)?;
                // Rows of a destroyed contract can stay behind, also without an account.
                let Some(account) = &mut self.account else {
                    return Ok(());
                };
                if key.path.prefix_h256() != Some(account.hash) {
                    return Ok(());
                }
                if generation != account.row.storage_generation {
                    return Ok(());
                }
                let path = key.path.slice(64, key.path.len());
                if let Some(row) = row {
                    self.walked.slots += 1;
                    return account.storage.key(self.pages, path, row.value);
                }
                let mut value = value.ok_or_else(damaged)?;
                value.start += 8;
                self.walked.anchors += 1;
                let is_top = path.is_empty();
                if is_top {
                    account.top = Some(entry.tree);
                }
                account
                    .storage
                    .anchor(self.pages, self.places, path, entry, value, is_top)
            }
            KeyTag::StateNode | KeyTag::StorageNode => Err(wrong("a node of an old format")),
        }
    }

    fn finish_account(&mut self) -> Result<()> {
        let Some(mut account) = self.account.take() else {
            return Ok(());
        };
        // Small tries have no anchor, so their keys are still here.
        let root = match account.storage.finish(self.pages)? {
            Some((_, summary)) => summary.to_root_hash(),
            None => U256::summary(&account.storage.keys).to_root_hash(),
        };
        // The engine looks for the anchor only there.
        let place = match account.top {
            _ if root == EMPTY_TRIE_HASH => StorageAnchorLoc::Unknown,
            None => StorageAnchorLoc::Inline,
            Some(Tree::State) => StorageAnchorLoc::CoLocated,
            Some(Tree::Upper) => StorageAnchorLoc::MerkleTree,
        };
        self.places.check(place == account.says, || {
            format!(
                "account {:?} names a wrong place for its storage anchor",
                account.hash
            )
        })?;
        let kind = kind(&account.page.0, account.index).unwrap_or_default();
        let value = raw_value(&account.page.0, account.index);
        let place = value.and_then(|value| {
            let root = storage_root(&account.page.0[value.clone()], kind)?;
            Some(value.start + root.start)
        });
        match place {
            Some(at) => {
                let parts = vec![(at, root.0.to_vec())];
                self.pages
                    .hashes(&account.page, account.id, account.index, parts)?;
            }
            // It is what the engine reads from the page, then. No download leaves it out.
            None if root == account.row.account.storage_root => {}
            None => {
                return Err(wrong(format!(
                    "the slots of account {:?} do not have its storage root",
                    account.hash
                )));
            }
        }
        account.row.account.storage_root = root;
        self.state
            .key(self.pages, account.path, account.row.account)?;
        if self.state.anchors.is_empty() {
            return Err(wrong(format!(
                "no anchor covers account {:?}",
                account.hash
            )));
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Option<(NibblePath, SubtreeSummary)>, Walked)> {
        self.finish_account()?;
        let top = self.state.finish(self.pages)?;
        Ok((top, self.walked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        leaf_page::seal,
        merkle_audit::{MerkleAudit, audit_durable},
        state_testing::*,
    };
    use ethrexdb::{PAGE_SIZE, PosixFileStore, keccak256};
    use std::{fs, path::Path};

    /// Check a file as a client does that has downloaded all of it.
    fn walk_file(path: &Path) -> Result<Walked> {
        let db = open(path)?;
        let file = PosixFileStore::open_read_only(path)?;
        let pages = Stored::new(&file);
        let root = db.durable_head().block.state_root;
        walk(
            &pages,
            Roots::of(&db, &pages)?,
            root,
            Placement::Required,
            &AtomicBool::new(false),
        )
    }

    /// Whether the walk and the engine's own page audit accept a state file.
    fn check(bytes: &[u8]) -> Result<(Result<()>, bool)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        fs::write(&path, bytes)?;
        let audit = open(&path).is_ok_and(|db| db.audit_allocator().is_ok());
        Ok((walk_file(&path).map(drop), audit))
    }

    /// A database whose blocks have left free pages.
    fn database() -> Result<Vec<u8>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        database_of(&path, 3_000, 20_000)?;
        Ok(fs::read(path)?)
    }

    /// Change pages at random and make their checksums right again. Whatever the old checks refuse, the walk has to
    /// refuse as well.
    #[test]
    fn nothing_passes_that_the_old_checks_refuse() -> Result<()> {
        let mut damage = Damage::new(11)?;
        for good in damage.intact() {
            assert!(old_checks_accept(good)? && check(good)?.0.is_ok());
        }
        let (mut refused, mut stricter) = (0, 0);
        for round in 0..400 {
            let bytes = damage.damaged()?;
            let (old, new) = (old_checks_accept(&bytes)?, check(&bytes)?.0);
            assert!(old || new.is_err(), "round {round} passes only the walk");
            refused += usize::from(!old);
            stricter += usize::from(old && new.is_err());
        }
        // Leftovers and empty bytes of a page make no difference to either.
        assert!(refused > 100 && refused < 400, "{refused}, {stricter}");
        Ok(())
    }

    fn audit(db: &Database, path: &Path) -> Result<MerkleAudit> {
        let file = PosixFileStore::open_read_only(path)?;
        Ok(audit_durable(db, &file, Placement::Required)?.1)
    }

    /// Whatever happens to contracts and accounts, the engine leaves a state that passes with all rules. Leftovers of
    /// destroyed contracts are part of this.
    #[test]
    fn no_history_of_a_database_is_refused() -> Result<()> {
        for seed in [5, 77_777] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("state.dat");
            let mut life = Life::new(&path, seed)?;
            let (mut most, mut least) = (0, u64::MAX);
            for block in 0..60 {
                life.live(true)?;
                let found = audit(&life.db, &path).with_context(|| format!("{seed} {block}"))?;
                (most, least) = (most.max(found.anchors), least.min(found.anchors));
                if block % 10 == 9 {
                    life.db.scrub_all_pages()?;
                    // A stopped database, with its free pages. Two of them cannot be open at a time.
                    let copy = dir.path().join("copy.dat");
                    fs::copy(&path, &copy)?;
                    walk_file(&copy)?;
                }
            }
            assert!(most > 100 && least < most / 2, "{least} {most}");
        }
        Ok(())
    }

    /// The node goes on while its state is checked.
    #[test]
    fn a_database_in_use_can_be_checked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        let mut life = Life::new(&path, 99)?;
        for _ in 0..10 {
            life.live(true)?;
        }
        let db = life.db.clone();
        let done = AtomicBool::new(false);
        let checks = std::thread::scope(|scope| {
            let checks = scope.spawn(|| {
                let mut checks = 0;
                while !done.load(Ordering::Relaxed) {
                    audit(&db, &path)?;
                    checks += 1;
                }
                anyhow::Ok(checks)
            });
            let lived = (0..150).try_for_each(|_| life.live(false));
            done.store(true, Ordering::Relaxed);
            lived?;
            checks.join().map_err(|_| anyhow!("crashed"))?
        })?;
        assert!(checks > 5, "{checks}");
        audit(&life.db, &path).map(drop)
    }

    struct Nothing;

    impl Pages for Nothing {
        fn page(&self, _: PageId) -> Result<Arc<AlignedPage>> {
            Err(anyhow!("no pages"))
        }

        fn hashes(&self, _: &AlignedPage, _: PageId, _: usize, _: Parts) -> Result<()> {
            Ok(())
        }
    }

    /// Only the topmost anchors of the account trie are there for few keys as well.
    #[test]
    fn other_anchors_have_children() -> Result<()> {
        let keys: Vec<_> = [0x11, 0x1f]
            .map(|last| {
                let mut hash = [0x11; 32];
                hash[31] = last;
                (NibblePath::from_h256(&H256(hash)), U256::from_u64(9))
            })
            .into();
        let summary = U256::summary(&keys);
        let is_accepted = |key: &DbKey, value: &[u8]| {
            let places = Places { wrong: None };
            let strict = read_value(key, Some((Tree::Upper, &places)), value).is_ok();
            // Elsewhere it is counted.
            let places = Places {
                wrong: Some(AtomicU64::new(0)),
            };
            assert!(read_value(key, Some((Tree::Upper, &places)), value).is_ok());
            assert_eq!(places.wrong.unwrap().into_inner(), u64::from(!strict));
            strict
        };
        let state = |depth| {
            let prefix = NibblePath::from_nibbles(&vec![1; depth]).map_err(wrong)?;
            anyhow::Ok(DbKey::state_merkle_anchor(prefix)?)
        };
        assert!(is_accepted(&state(3)?, &summary.encode_v4()));
        assert!(!is_accepted(&state(4)?, &summary.encode_v4()));
        let account = AccountHash(H256([1; 32]));
        let storage = DbKey::storage_merkle_anchor(account, NibblePath::empty())?;
        assert!(!is_accepted(&storage, &summary.encode_storage_v4(7)));
        Ok(())
    }

    /// The same anchor from both trees is an error, also where places are only counted.
    #[test]
    fn an_anchor_cannot_be_there_twice() -> Result<()> {
        let prefix = NibblePath::from_nibbles(&[1, 1, 1]).map_err(wrong)?;
        let mut children = [const { SubtreeSummary::Empty }; 16];
        for (child, last) in [(2, 0x12), (3, 0x13)] {
            let mut hash = [0x11; 32];
            hash[1] = last;
            let key = (NibblePath::from_h256(&H256(hash)), U256::from_u64(9));
            children[child] = U256::summary(&[key]);
        }
        let summary = combine_children(prefix, &children)
            .into_split16(&children)
            .encode_v4();
        let mut page = AlignedPage([0; PAGE_SIZE]);
        page.0[100..100 + summary.len()].copy_from_slice(&summary);
        let page = Arc::new(page);
        let places = Places {
            wrong: Some(AtomicU64::new(0)),
        };
        let mut trie = Trie::<U256>::default();
        for is_first in [true, false] {
            let entry = Entry {
                tree: Tree::State,
                key: DbKey::state_merkle_anchor(prefix)?,
                value: Value([0; 128], 0),
                page: page.clone(),
                id: 2,
                index: 0,
            };
            let place = 100..100 + summary.len();
            let result = trie.anchor(&Nothing, &places, prefix, entry, place, true);
            assert_eq!(result.is_ok(), is_first);
        }
        Ok(())
    }

    /// The engine could not change what is below such an anchor.
    #[test]
    fn anchors_with_children_are_not_too_far_down() -> Result<()> {
        for (depth, is_right) in [(6, true), (7, false)] {
            let prefix = NibblePath::from_nibbles(&vec![1; depth]).map_err(wrong)?;
            let keys: Vec<_> = [[0x11; 32], [0x1f; 32]]
                .into_iter()
                .map(|mut hash| {
                    hash[..4].copy_from_slice(&[0x11, 0x11, 0x11, 0x11]);
                    hash[depth / 2] = if depth % 2 == 0 {
                        hash[8]
                    } else {
                        0x10 | hash[8] & 15
                    };
                    (NibblePath::from_h256(&H256(hash)), U256::from_u64(9))
                })
                .collect();
            let all: [SubtreeSummary; 16] = std::array::from_fn(|child| {
                let below = |(path, _): &&(NibblePath, U256)| usize::from(path.get(depth)) == child;
                U256::summary(&keys.iter().filter(below).copied().collect::<Vec<_>>())
            });
            let summary = combine_children(prefix, &all)
                .into_split16(&all)
                .encode_v4();
            let mut page = AlignedPage([0; PAGE_SIZE]);
            page.0[100..100 + summary.len()].copy_from_slice(&summary);
            let entry = Entry {
                tree: Tree::State,
                key: DbKey::flat_storage(AccountHash(H256([0; 32])), SlotHash(H256([0; 32]))),
                value: Value([0; 128], 0),
                page: Arc::new(page),
                id: 2,
                index: 0,
            };
            let mut trie = Trie::<U256>::default();
            let place = 100..100 + summary.len();
            let result = trie.anchor(
                &Nothing,
                &Places { wrong: None },
                prefix,
                entry,
                place,
                true,
            );
            assert_eq!(result.is_ok(), is_right, "{depth}");
        }
        Ok(())
    }

    /// Anchors that an older version of the engine wrote have another form, and accounts can have the largest numbers.
    #[test]
    fn all_valid_forms_are_accepted() -> Result<()> {
        let prefix = NibblePath::from_nibbles(&[1, 2, 3]).map_err(wrong)?;
        let mut keys: Vec<_> = (0..200u64)
            .map(|number| {
                let mut hash = keccak256(&number.to_le_bytes());
                hash.0[0] = 0x12;
                hash.0[1] = 0x30 | hash.0[1] & 15;
                (NibblePath::from_h256(&hash), U256::from_u64(number + 1))
            })
            .collect();
        keys.sort_by_key(|(path, _)| *path);
        // One child without keys, and one with a single one.
        keys.retain(|(path, _)| path.get(3) != 4);
        let single = keys.iter().position(|(path, _)| path.get(3) == 9);
        let single = keys[single.context("no such key")?].0;
        keys.retain(|(path, _)| path.get(3) != 9 || *path == single);
        let all: [SubtreeSummary; 16] = std::array::from_fn(|child| {
            let below = |(path, _): &&(NibblePath, U256)| usize::from(path.get(3)) == child;
            U256::summary(&keys.iter().filter(below).copied().collect::<Vec<_>>())
        });
        let computed = combine_children(prefix, &all);
        let stored = computed.clone().into_split16(&all);
        for (tag, summary) in [
            (GENERAL_CHILDREN, stored.encode()),
            (SHORT_CHILDREN, stored.encode_v4()),
        ] {
            assert_eq!(summary[0], tag);
            for change in [false, true] {
                let mut page = AlignedPage([0; PAGE_SIZE]);
                page.0[100..100 + summary.len()].copy_from_slice(&summary);
                let split = children(&summary).context("no children")?;
                assert!(
                    split
                        .iter()
                        .all(|child| tree_of(&summary, *child).is_none())
                );
                let mut children = Box::new(all.clone());
                if change {
                    children[9] = SubtreeSummary::Empty;
                }
                let anchor = Anchor {
                    prefix,
                    page: Arc::new(page),
                    id: 2,
                    index: 0,
                    start: 100,
                    end: 100 + summary.len(),
                    children: Some(children),
                    split: 0,
                    beside: 0,
                    child: 16,
                    anchored: false,
                };
                let parts = expected(&anchor, &computed, false);
                assert_eq!(parts.is_some(), !change, "{tag}");
                assert!(parts.is_none_or(|parts| parts.len() > 14 && has(&anchor.page, &parts)));
            }
        }

        let row = FlatAccountRow {
            storage_generation: u64::MAX,
            account: AccountState {
                nonce: u64::MAX,
                balance: U256([0xff; 32]),
                storage_root: H256([1; 32]),
                code_hash: H256([2; 32]),
            },
        };
        let bytes = row.encode();
        assert_eq!(bytes.len(), 115);
        let key = DbKey::flat_account(AccountHash(H256([3; 32])));
        let strict = Places { wrong: None };
        let value = read_value(&key, Some((Tree::State, &strict)), &bytes)?;
        // The engine would not find the account there, so it does not matter whose database it is.
        let counted = Places {
            wrong: Some(AtomicU64::new(0)),
        };
        for places in [&strict, &counted] {
            assert!(read_value(&key, Some((Tree::Upper, places)), &bytes).is_err());
        }
        assert_eq!(FlatAccountRow::decode(value.bytes())?, row);
        Ok(())
    }

    /// An anchor can name a single account, on its own page or on another one. The engine only reads a page if the
    /// key of the latter is right as far as it follows from the anchor's place.
    #[test]
    fn anchors_can_name_accounts_of_other_pages() -> Result<()> {
        let bytes = many_accounts(60_000)?;
        let (mut on_page, mut elsewhere) = (0, 0);
        let (_, newest, _) = root(&bytes)?;
        let upper = below(&bytes, newest.merkle_root, 0)?;
        for leaf in on_level(&bytes, 0)?.into_iter().chain(upper) {
            let page = AlignedPage(bytes.as_chunks::<PAGE_SIZE>().0[leaf.id as usize]);
            let view = KvPageView::decode(&page, Some(leaf), None, None)?;
            for index in 0..view.len() {
                if view.entry_tag(index) != KeyTag::StateMerkleAnchor {
                    continue;
                }
                let value = raw_value(&page.0, index).context("no value")?;
                let summary = &page.0[value];
                for (tag, at) in children(summary).into_iter().flatten() {
                    on_page += usize::from(tag == 5);
                    elsewhere += usize::from(tag == 3 && summary[at + 2] == 1);
                }
            }
        }
        assert!(on_page > 100 && elsewhere > 10, "{on_page} {elsewhere}");
        assert!(old_checks_accept(&bytes)? && check(&bytes)?.0.is_ok());
        Ok(())
    }

    #[test]
    fn every_page_has_one_use() -> Result<()> {
        let good = database()?;
        let (result, audit) = check(&good)?;
        result?;
        assert!(audit);
        let (_, newest, _) = root(&good)?;
        assert!(!newest.free_list_head.is_null());

        let refused = |what: &str, bytes: &[u8]| -> Result<()> {
            let (result, audit) = check(bytes)?;
            assert!(result.is_err(), "{what} is accepted");
            assert!(!audit, "{what} is accepted by the engine");
            Ok(())
        };
        // Free pages that nothing knows of.
        let mut bytes = good.clone();
        change_root(&mut bytes, |root| root.free_list_head = PageRef::NULL)?;
        refused("a lost list of free pages", &bytes)?;

        // One tree in place of both.
        let mut bytes = good.clone();
        change_root(&mut bytes, |root| root.merkle_root = root.physical_root)?;
        refused("one root for two trees", &bytes)?;

        // Both trees in each other's place. Only the walk knows where an entry belongs.
        let mut bytes = good.clone();
        change_root(&mut bytes, |root| {
            std::mem::swap(&mut root.merkle_root, &mut root.physical_root);
        })?;
        let err = check(&bytes)?.0.unwrap_err();
        assert!(err.downcast_ref::<WrongState>().is_some(), "{err:#}");
        // The engine finds no account then, so the node that made it must not use it either.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        let account = AccountHash(hash("account", 1));
        for (bytes, is_right) in [(&good, true), (&bytes, false)] {
            fs::write(&path, bytes)?;
            let (db, file) = (open(&path)?, PosixFileStore::open_read_only(&path)?);
            let found = db.begin_read(At::Head)?.account(account);
            assert_eq!(found.is_ok_and(|account| account.is_some()), is_right);
            let result = audit_durable(&db, &file, Placement::Reported);
            assert_eq!(result.is_ok(), is_right);
        }

        // One more page at the end.
        let mut bytes = good.clone();
        bytes.truncate(newest.next_id as usize * PAGE_SIZE);
        bytes.extend([0; PAGE_SIZE]);
        change_root(&mut bytes, |root| root.next_id += 1)?;
        refused("an unused page", &bytes)?;

        // A page of the tree that is also free.
        let leaves = on_level(&good, 0)?;
        let mut bytes = good.clone();
        let free = newest.free_list_head;
        let list = AlignedPage(*page(&mut bytes, free.id));
        let mut list = FreeListPage::decode(&list, Some(free), newest.next_id)?;
        let used = leaves
            .iter()
            .map(|leaf| leaf.id)
            .find(|id| list.extents.iter().all(|extent| *id < extent.first_id))
            .context("every leaf is behind a free page")?;
        list.extents[0].page_count += list.extents[0].first_id - used;
        list.extents[0].first_id = used;
        *page(&mut bytes, free.id) = list.encode()?.0;
        refused("a page that is used and free", &bytes)?;

        // Two references to one leaf, and none to another.
        let branch = on_level(&good, 1)?
            .into_iter()
            .find(|branch| {
                let page = &good.as_chunks::<PAGE_SIZE>().0[branch.id as usize];
                u16::from_le_bytes([page[12], page[13]]) >= 2
            })
            .context("no branch with two entries")?;
        let mut bytes = good;
        let copy = AlignedPage(*page(&mut bytes, branch.id));
        let view = KvPageView::decode(&copy, Some(branch), None, None)?;
        let (first, second) = (view.value_at(0), view.value_at(1));
        let at = second.as_ptr() as usize - copy.0.as_ptr() as usize;
        let target = page(&mut bytes, branch.id);
        target[at..at + first.len()].copy_from_slice(first);
        seal(target);
        refused("a leaf with two parents", &bytes)?;
        Ok(())
    }

    /// Slots of a generation that is still to come would belong to a contract that is created later.
    #[test]
    fn no_generation_is_still_to_come() -> Result<()> {
        // Three blocks, so the last ones are of generation 4.
        let mut bytes = database()?;
        for (block, is_accepted) in [(4, true), (3, true), (2, false), (0, false)] {
            change_root(&mut bytes, |root| root.block_number = block)?;
            let result = check(&bytes)?.0;
            assert_eq!(result.is_ok(), is_accepted, "{block} {result:?}");
            if let Err(err) = result {
                let text = err.downcast_ref::<WrongState>().context("another error")?;
                assert!(text.to_string().contains("generation"), "{text}");
            }
        }

        // The same for slots and anchors without an account, which are not part of the state. All here count as such,
        // as the walker has not seen an account.
        let places = Places {
            wrong: Some(AtomicU64::new(0)),
        };
        let (mut slots, mut anchors) = (0, 0);
        let (_, newest, _) = root(&bytes)?;
        let upper = below(&bytes, newest.merkle_root, 0)?;
        for leaf in on_level(&bytes, 0)?.into_iter().chain(upper).step_by(7) {
            let page = AlignedPage(bytes.as_chunks::<PAGE_SIZE>().0[leaf.id as usize]);
            let view = KvPageView::decode(&page, Some(leaf), None, None)?;
            for index in 0..view.len() {
                let key = view.key_at(index);
                let (value, generation) = view.with_value_at(index, |bytes| {
                    let generation = bytes.first_chunk().context("too short")?;
                    anyhow::Ok((
                        read_value(&key, None, bytes)?,
                        u64::from_le_bytes(*generation),
                    ))
                })?;
                match key.tag {
                    KeyTag::FlatStorage => slots += 1,
                    KeyTag::StorageMerkleAnchor => anchors += 1,
                    _ => continue,
                }
                assert!((2..=4).contains(&generation), "{generation}");
                for (block, is_accepted) in [(generation - 1, true), (generation - 2, false)] {
                    let entry = Entry {
                        tree: Tree::State,
                        key,
                        value: Value(value.0, value.1),
                        page: Arc::new(AlignedPage(page.0)),
                        id: leaf.id,
                        index,
                    };
                    let result = Walker::new(&Nothing, &places, block).entry(entry);
                    assert_eq!(result.is_ok(), is_accepted, "{key:?} {block} {result:?}");
                }
            }
        }
        assert!(slots > 100 && anchors > 10, "{slots} {anchors}");
        Ok(())
    }

    #[test]
    fn stored_hashes_and_values_have_to_be_right() -> Result<()> {
        let good = database()?;
        let (mut hashes, mut values) = (0, 0);
        for leaf in on_level(&good, 0)?.into_iter().step_by(97) {
            let copy = AlignedPage(good.as_chunks::<PAGE_SIZE>().0[leaf.id as usize]);
            let view = KvPageView::decode(&copy, Some(leaf), None, None)?;
            let Some(index) = (0..view.len()).find(|index| raw_value(&copy.0, *index).is_some())
            else {
                continue;
            };
            let value = raw_value(&copy.0, index).context("no value")?;
            // The last byte of an anchor belongs to a hash, unless its last children are empty.
            let is_anchor = !matches!(
                view.entry_tag(index),
                KeyTag::FlatAccount | KeyTag::FlatStorage
            );
            let at = value.end - 1;
            if copy.0[at] < 2 {
                continue;
            }
            let mut bytes = good.clone();
            let target = page(&mut bytes, leaf.id);
            target[at] ^= 1;
            seal(target);
            let (result, _) = check(&bytes)?;
            let err = match result {
                Err(err) => err,
                // Leftovers of a destroyed contract are not part of the state.
                Ok(()) => continue,
            };
            assert!(err.downcast_ref::<WrongState>().is_some(), "{err:#}");
            match is_anchor {
                true => hashes += 1,
                false => values += 1,
            }
        }
        assert!(hashes > 2 && values > 2, "{hashes} {values}");
        Ok(())
    }
}
