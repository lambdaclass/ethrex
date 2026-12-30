//! Compute every Merkle hash that a state file holds from its accounts and slots alone.
//!
//! EthrexDB keeps summaries of subtrees ("anchors") next to the accounts and slots, and a storage root
//! in each contract. They are a fifth of a compressed snapshot, and hashes do not compress. A client
//! computes all of them anyway to check the state root. So it can fill in those it did not download,
//! and compare the others.
//!
//! Keys are stored in order, an anchor directly before everything below it. One pass over the keys is
//! enough, with one path of anchors in memory. Nothing that is stored is used to compute a hash, only
//! accounts and slots, so a result is right whatever the file said. `ethrex_storage::merkle_audit` has
//! the rules for which anchors there have to be. Which of the two trees an entry belongs to is a rule of the
//! engine, which looks for it only there.
//!
//! The same pass comes to every page of the trees. So it also finds out whether each page of the file is
//! used once or free, like `Database::audit_allocator`, which reads all of them again.
use crate::packing::{kind, raw_value, storage_root};
use anyhow::{Context, Result, anyhow, ensure};
use ethrexdb::{
    AccountHash, AccountState, AlignedPage, At, Database, DbKey, EMPTY_KECCAK_HASH,
    EMPTY_TRIE_HASH, H256, PAGE_SIZE, PageId, PageRef, SlotHash, StorageAnchorLoc, U256,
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
    collections::HashSet,
    fs::File,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
};

/// Depth of the topmost anchors in the account trie. Subtrees at this depth do not depend on each other.
const STATE_DEPTH: usize = 3;
/// More keys than this below one child without an anchor of its own are not normal: EthrexDB gives a
/// child an anchor from 20 or 80 keys on. Whole tries without anchors can be larger.
const MAX_KEYS: usize = 1 << 16;
/// A tree of pages is never this high.
const MAX_LEVEL: u8 = 16;

/// The state does not have the hashes that it should have. Any other failure can have local causes.
#[derive(Debug)]
pub(crate) struct WrongState(String);

impl std::fmt::Display for WrongState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WrongState {}

impl WrongState {
    pub(crate) fn new(what: &str) -> Self {
        Self(what.into())
    }
}

fn wrong(what: impl std::fmt::Display) -> anyhow::Error {
    WrongState(what.to_string()).into()
}

/// Where the two trees of a state file start.
#[derive(Clone, Copy)]
pub(crate) struct Roots {
    pub(crate) state: PageRef,
    /// Anchors of large subtrees.
    pub(crate) upper: PageRef,
    pub(crate) next_id: u64,
    /// The list of free pages.
    free: PageRef,
}

impl Roots {
    /// Of the newest state on disk.
    pub(crate) fn of(db: &Database, pages: &dyn Pages) -> Result<Self> {
        let snapshot = db.begin_read(At::Head)?;
        let (generation, _, state, upper, next_id, _, _) = snapshot.ring_snapshot_info();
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
            free: root.free_list_head,
        })
    }
}

/// Hashes of one entry: where they are on the page, and what they have to be.
pub(crate) type Parts = Vec<(usize, Vec<u8>)>;

/// The pages of a state file.
pub(crate) trait Pages: Sync {
    /// These are needed soon.
    fn want(&self, _: &[PageId]) {}
    fn page(&self, id: PageId) -> Result<Arc<AlignedPage>>;
    /// Called once for each entry with hashes that belongs to the current state.
    fn hashes(&self, page: &AlignedPage, id: PageId, entry: usize, parts: Parts) -> Result<()>;
}

/// What a walk came across.
#[derive(Default)]
pub(crate) struct Walked {
    /// Hashes of all bytecode that accounts have.
    pub(crate) codes: HashSet<[u8; 32]>,
    pub(crate) accounts: u64,
    pub(crate) slots: u64,
    pub(crate) anchors: u64,
}

/// Says which hashes of a stopped database follow from its accounts and slots, so that a snapshot can
/// do without them. Leftovers of destroyed contracts have hashes that nothing follows from.
pub(crate) struct Known {
    file: File,
    /// How many entries of each page have hashes that are right.
    entries: Vec<AtomicU8>,
}

impl Known {
    /// Nothing yet, for a [walk] through the state file at `path`.
    pub(crate) fn nothing(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let pages = file.metadata()?.len() / PAGE_SIZE as u64;
        Ok(Self {
            file,
            entries: (0..pages).map(|_| AtomicU8::new(0)).collect(),
        })
    }

    /// Compare all hashes in the state file at `path`.
    pub(crate) fn find(path: &Path) -> Result<Self> {
        let db = crate::open(path)?;
        let known = Self::nothing(path)?;
        let roots = Roots::of(&db, &known)?;
        let root = db.durable_head().block.state_root;
        walk(&known, roots, root, &AtomicBool::new(false))?;
        Ok(known)
    }

    /// Whether all hashes of a page with this many entries that have some are right.
    pub(crate) fn all_of(&self, page: PageId, entries: usize) -> bool {
        let known = self.entries.get(page as usize);
        known.is_some_and(|known| usize::from(known.load(Ordering::Relaxed)) == entries)
    }
}

impl Pages for Known {
    fn page(&self, id: PageId) -> Result<Arc<AlignedPage>> {
        let mut page = AlignedPage([0; PAGE_SIZE]);
        self.file
            .read_exact_at(&mut page.0, id * PAGE_SIZE as u64)?;
        Ok(Arc::new(page))
    }

    fn hashes(&self, page: &AlignedPage, id: PageId, _: usize, parts: Parts) -> Result<()> {
        ensure!(has(page, &parts), wrong("a stored hash is wrong"));
        // A page has room for less than 256 anchors and accounts with a storage root.
        self.entries[id as usize].fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// Whether the page has exactly these hashes already.
pub(crate) fn has(page: &AlignedPage, parts: &Parts) -> bool {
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
    fn finish(self, pages: &dyn Pages, roots: Roots) -> Result<()> {
        let mut next = roots.free;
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
/// this state root, and every page of the file one use.
pub(crate) fn walk(
    pages: &dyn Pages,
    roots: Roots,
    state_root: H256,
    stop: &AtomicBool,
) -> Result<Walked> {
    let (accounts, slots, anchors) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let codes = Mutex::new(HashSet::new());
    let owners = Owners::new(roots)?;
    let buckets = (0..1usize << (4 * STATE_DEPTH))
        .into_par_iter()
        // One at a time and in order: neighbours share pages.
        .with_max_len(1)
        .map(|index| {
            let prefix = prefix_from_bucket_index(index, STATE_DEPTH);
            let mut walker = Walker::new(pages);
            let range = Range::new(prefix)?;
            let leaves = |tree| Leaves::new(pages, &owners, roots, tree, &range, stop);
            // Few entries of each tree are in memory at a time.
            let (mut upper, mut lower) = (leaves(Tree::Upper), leaves(Tree::State));
            let (mut next_upper, mut next_lower) = (upper.next()?, lower.next()?);
            loop {
                let from_upper = match (&next_upper, &next_lower) {
                    (Some(upper), Some(lower)) => upper.key < lower.key,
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
    owners.finish(pages, roots)?;
    Ok(Walked {
        codes: codes.into_inner().map_err(|_| anyhow!("a check crashed"))?,
        accounts: accounts.into_inner(),
        slots: slots.into_inner(),
        anchors: anchors.into_inner(),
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
            let value =
                view.with_value_at(index, |bytes| read_value(&key, Some(self.tree), bytes))?;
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
pub(crate) fn read_again(page: &AlignedPage) -> Result<()> {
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
fn read_value(key: &DbKey, tree: Option<Tree>, bytes: &[u8]) -> Result<Value> {
    let is_in = |right: Tree| {
        ensure!(
            tree.is_none_or(|tree| tree == right),
            wrong(format!("{key:?} is in the wrong tree"))
        );
        Ok(())
    };
    let mut value = Value([0; 128], 0);
    match key.tag {
        KeyTag::FlatAccount | KeyTag::FlatStorage => {
            is_in(Tree::State)?;
            let target = value.0.get_mut(..bytes.len()).context("damaged page")?;
            target.copy_from_slice(bytes);
            value.1 = bytes.len();
        }
        KeyTag::StateMerkleAnchor => {
            let summary = SubtreeSummary::decode_for_format(bytes, true).map_err(wrong)?;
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
    /// Whether an anchor can refer to such an entry on its own page.
    const HAS_REFERENCES: bool;

    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary;
}

impl Leaf for AccountState {
    const HAS_REFERENCES: bool = true;

    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary {
        compute_summary_from_sorted_accounts(leaves)
    }
}

impl Leaf for U256 {
    const HAS_REFERENCES: bool = false;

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
        let parts = expected(&anchor, &computed, L::HAS_REFERENCES).ok_or_else(|| {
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
                let expected = || {
                    let child = prefix.get(depth);
                    let tree = match parent.beside >> child & 1 == 1 {
                        true => Tree::State,
                        false => Tree::Upper,
                    };
                    parent.split >> child & 1 == 1 && tree == entry.tree
                };
                let expected = parent.children.is_some()
                    && prefix.len() == depth + 1
                    && !parent.anchored
                    && self.keys.is_empty()
                    && expected();
                if !expected {
                    return Err(bad("is not in its place"));
                }
                parent.anchored = true;
            }
        }
        let summary = &entry.page.0[value.clone()];
        let (mut split, mut beside, mut computed) = (0, 0, None);
        match summary.first() {
            Some(&(GENERAL_CHILDREN | SHORT_CHILDREN)) if prefix.len() < 64 => {
                let children = children(summary).ok_or_else(|| bad("is damaged"))?;
                for (index, child) in children.into_iter().enumerate() {
                    let tree = tree_of(summary, child);
                    split |= u16::from(tree.is_some()) << index;
                    beside |= u16::from(tree == Some(Tree::State)) << index;
                }
                computed = Some(Box::new([const { SubtreeSummary::Empty }; 16]));
            }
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
        if self.keys.len() == MAX_KEYS {
            return Err(wrong(format!(
                "too many keys without an anchor at {path:?}"
            )));
        }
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
    state: Trie<AccountState>,
    account: Option<Account>,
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
    fn new(pages: &'a dyn Pages) -> Self {
        Self {
            pages,
            state: Trie::default(),
            account: None,
            walked: Walked::default(),
        }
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
                    .anchor(self.pages, key.path, entry, value, is_top)
            }
            KeyTag::FlatAccount => {
                self.finish_account()?;
                self.walked.accounts += 1;
                let (row, says) =
                    FlatAccountRow::decode_for_format(entry.value.bytes(), true).map_err(wrong)?;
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
                // Rows of a destroyed contract can stay behind, also without an account.
                let Some(account) = &mut self.account else {
                    return Ok(());
                };
                if key.path.prefix_h256() != Some(account.hash) {
                    return Ok(());
                }
                let path = key.path.slice(64, key.path.len());
                if key.tag == KeyTag::FlatStorage {
                    let row = FlatStorageRow::decode(entry.value.bytes()).map_err(wrong)?;
                    if row.storage_generation != account.row.storage_generation {
                        return Ok(());
                    }
                    self.walked.slots += 1;
                    return account.storage.key(self.pages, path, row.value);
                }
                let mut value = raw_value(&entry.page.0, entry.index).ok_or_else(damaged)?;
                let generation = entry.page.0[value.clone()].first_chunk();
                let generation = u64::from_le_bytes(*generation.ok_or_else(damaged)?);
                if generation != account.row.storage_generation {
                    return Ok(());
                }
                value.start += 8;
                self.walked.anchors += 1;
                let is_top = path.is_empty();
                if is_top {
                    account.top = Some(entry.tree);
                }
                account
                    .storage
                    .anchor(self.pages, path, entry, value, is_top)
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
        ensure!(
            place == account.says,
            wrong(format!(
                "account {:?} names a wrong place for its storage anchor",
                account.hash
            ))
        );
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
    use crate::packing::seal;
    use ethrexdb::{BlockId, Config, FlatBlockUpdate, keccak256};
    use std::fs;

    type Page = [u8; PAGE_SIZE];

    /// A database whose blocks have left free pages.
    fn database() -> Result<Vec<u8>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        crate::packing::tests::database(&path)?;
        Ok(fs::read(path)?)
    }

    /// Whether the check that this one replaces accepts the hashes of a state file.
    fn old_check(bytes: &[u8]) -> Result<bool> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        fs::write(&path, bytes)?;
        let Ok(db) = crate::open(&path) else {
            return Ok(false);
        };
        let pages = ethrexdb::PosixFileStore::open_read_only(&path)?;
        let hashes = ethrex_storage::merkle_audit::audit_durable(&db, &pages);
        Ok(hashes.is_ok() && db.audit_allocator().is_ok())
    }

    fn random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 8) as usize
    }

    /// Plain accounts, half of them close together, so that there are anchors far down in the account trie.
    fn many_accounts(count: u64) -> Result<Vec<u8>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        let genesis = BlockId {
            number: 0,
            hash: H256([1; 32]),
            state_root: ethrexdb::EMPTY_TRIE_HASH,
        };
        let store = Arc::new(ethrexdb::PosixFileStore::create_new(&path)?);
        let config = Config::default()
            .cache_bytes(64 << 20)
            .async_checkpoint(false);
        let db = Database::create_v6(store, config, genesis)?;
        let mut accounts: Vec<_> = (0..count)
            .map(|number| {
                let state = AccountState {
                    nonce: number,
                    balance: U256::from_u64(number * 1_000_003),
                    storage_root: ethrexdb::EMPTY_TRIE_HASH,
                    code_hash: EMPTY_KECCAK_HASH,
                };
                let mut hash = keccak256(&number.to_le_bytes());
                if number % 2 == 0 {
                    hash.0[0] = 0x5a;
                    hash.0[1] &= 0x1f;
                }
                (AccountHash(hash), Some(state))
            })
            .collect();
        accounts.sort_by_key(|(account, _)| *account);
        let block = H256([2; 32]);
        db.commit_flat_v2(FlatBlockUpdate {
            parent: genesis,
            block_number: 1,
            block_hash: block,
            accounts,
            storage: vec![],
            wiped_storages: vec![],
        })?;
        db.checkpoint_through(block)?;
        drop(db);
        Ok(fs::read(&path)?)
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
        let value = read_value(&key, Some(Tree::State), &bytes)?;
        assert!(read_value(&key, Some(Tree::Upper), &bytes).is_err());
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
        assert!(old_check(&bytes)? && check(&bytes)?.0.is_ok());
        crate::download::rebuilds(&bytes)
    }

    /// Change pages at random and make their checksums right again. Whatever the old checks refuse, the walk has to
    /// refuse as well.
    #[test]
    fn nothing_passes_that_the_old_checks_refuse() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        crate::packing::tests::database_of(&path, 240, 600)?;
        let mut databases = Vec::new();
        for good in [fs::read(path)?, many_accounts(4_000)?] {
            assert!(old_check(&good)? && check(&good)?.0.is_ok());
            crate::download::rebuilds(&good)?;
            let (_, newest, _) = root(&good)?;
            let mut used = Vec::new();
            for level in 0..=2 {
                used.extend(on_level(&good, level)?);
                used.extend(below(&good, newest.merkle_root, level)?);
            }
            databases.push((good, used));
        }
        let (mut seed, mut refused, mut stricter) = (11, 0, 0);
        for round in 0..400 {
            let (good, used) = &databases[round / 2 % 2];
            let mut bytes = good.clone();
            for _ in 0..1 + round % 2 {
                let id = used[random(&mut seed) % used.len()].id;
                let other = used[random(&mut seed) % used.len()].id;
                let source = good.as_chunks::<PAGE_SIZE>().0[other as usize];
                let target = page(&mut bytes, id);
                let at = random(&mut seed) % PAGE_SIZE;
                match random(&mut seed) % 5 {
                    0 => target[at] ^= 1 << (random(&mut seed) % 8),
                    1 => target[at] = random(&mut seed) as u8,
                    // The start has the directory, the prefix and the tags.
                    2 => target[at % 200] = random(&mut seed) as u8,
                    3 => {
                        let len = (random(&mut seed) % 64).min(PAGE_SIZE - at);
                        let from = random(&mut seed) % (PAGE_SIZE - len);
                        target[at..at + len].copy_from_slice(&source[from..from + len]);
                    }
                    // The contents of another page, under its own number.
                    _ => {
                        let own: [u8; 16] = *target[24..].first_chunk().context("short")?;
                        *target = source;
                        target[24..40].copy_from_slice(&own);
                    }
                }
                seal(target);
            }
            let (old, new) = (old_check(&bytes)?, check(&bytes)?.0);
            assert!(old || new.is_err(), "round {round} passes only the walk");
            // The same for a client that gets the pages without any hashes.
            let rebuilt = crate::download::rebuilds(&bytes);
            assert!(
                old || rebuilt.is_err(),
                "round {round} passes only a download"
            );
            refused += usize::from(!old);
            stricter += usize::from(old && new.is_err());
        }
        // Leftovers and empty bytes of a page make no difference to either.
        assert!(refused > 100 && refused < 400, "{refused}, {stricter}");
        Ok(())
    }

    /// Whether the walk and the engine's own page audit accept a state file.
    fn check(bytes: &[u8]) -> Result<(Result<()>, bool)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        fs::write(&path, bytes)?;
        let audit = crate::open(&path).is_ok_and(|db| db.audit_allocator().is_ok());
        Ok((Known::find(&path).map(drop), audit))
    }

    fn page(bytes: &mut [u8], id: PageId) -> &mut Page {
        &mut bytes.as_chunks_mut::<PAGE_SIZE>().0[id as usize]
    }

    /// The newest root page and its number.
    fn root(bytes: &[u8]) -> Result<(u64, RootPage, u16)> {
        let pages = bytes.as_chunks::<PAGE_SIZE>().0;
        let root = |slot: u64| {
            let page = AlignedPage(pages[slot as usize]);
            let root = RootPage::decode_with_major(&page, slot).ok();
            root.map(|(root, major)| (slot, root, major))
        };
        let found = [root(0), root(1)].into_iter().flatten();
        let newest = found.max_by_key(|(_, root, _)| root.generation);
        newest.context("no root page")
    }

    fn change_root(bytes: &mut [u8], change: impl FnOnce(&mut RootPage)) -> Result<()> {
        let (slot, mut root, major) = root(bytes)?;
        change(&mut root);
        *page(bytes, slot) = root.encode_with_major(major)?.0;
        Ok(())
    }

    /// Pages of the state's tree on this level.
    fn on_level(bytes: &[u8], wanted: u8) -> Result<Vec<PageRef>> {
        let (_, newest, _) = root(bytes)?;
        below(bytes, newest.physical_root, wanted)
    }

    fn below(bytes: &[u8], root: PageRef, wanted: u8) -> Result<Vec<PageRef>> {
        let pages = bytes.as_chunks::<PAGE_SIZE>().0;
        let (mut left, mut found) = (vec![root], Vec::new());
        while let Some(next) = left.pop() {
            let page = AlignedPage(pages[next.id as usize]);
            if page_kind_fast(&page) == Some(PageKind::FanOut) {
                let view = FanOutPageView::decode(&page, Some(next), None)?;
                left.extend(view.iter_non_null().map(|(_, child, _)| child));
                continue;
            }
            let view = KvPageView::decode(&page, Some(next), None, None)?;
            if view.header.tree_level == wanted {
                found.push(next);
            } else if view.is_branch() {
                left.push(view.header.aux_ref);
                left.extend((0..view.len()).map(|index| view.child_ref_at(index)));
            }
        }
        Ok(found)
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
