//! Recompute the state root from the accounts and slots alone, and compare every Merkle hash that is
//! stored next to them with the recomputed one.
//!
//! EthrexDB keeps summaries of subtrees ("anchors") so that a block only has to hash what it changed.
//! Its own checks recompute the root and look at the structure of the anchors, but never compare
//! their hashes. A wrong anchor stays unnoticed until a block touches its subtree. The node then
//! computes a wrong root and refuses a valid block.
//!
//! An anchor for a prefix `P` holds the hash of that subtree and a summary of each of its 16
//! children. A child with many keys has an anchor of its own. By induction over the prefixes, all
//! anchors are right if
//!
//! - the hash of each anchor follows from its 16 children,
//! - a child without an anchor of its own is what its accounts or slots give,
//! - a child with an anchor of its own has the hash of that anchor, which exists,
//! - no anchor is there without such a parent, except the topmost ones, and
//! - the topmost ones give the storage root in the account, and the state root in the header.
//!
//! Keys are stored in order, an anchor directly before everything below it. So one pass is enough,
//! with one path of anchors in memory.
use crate::error::StoreError;
use ethrexdb::{
    AccountHash, AccountState, At, BlockId, Database, DbKey, EMPTY_KECCAK_HASH, H256, PageRef,
    PageStore, S3FifoPageCache, SlotHash, U256,
    codec::{FlatAccountRow, FlatStorageRow},
    key::{KeyTag, NibblePath},
    merkle_v2::{
        SplitChildren16, SubtreeSummary, bucket_index_from_path, combine_bucket_summaries_to_root,
        combine_children, compute_summary_from_sorted_accounts, compute_summary_from_sorted_slots,
    },
    tree::scan_range,
};
use rayon::prelude::*;
use std::{
    collections::HashSet,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// Depth of the topmost anchors in the account trie.
const STATE_DEPTH: usize = 3;
/// More keys than this below a child without an anchor of its own are not normal. EthrexDB gives a
/// child an anchor from about 20 keys on. Whole tries without anchors can be larger.
const MAX_KEYS: usize = 1 << 16;

/// What was compared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MerkleAudit {
    pub accounts: u64,
    pub slots: u64,
    pub anchors: u64,
}

const WRONG: &str = "wrong state data: ";

fn bad(what: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(format!("{WRONG}{what}"))
}

/// The pages could not be read. That may be a local problem.
fn unread(what: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(format!("cannot read the state: {what}"))
}

/// Whether an audit found data that is surely wrong.
pub fn is_wrong_data(err: &StoreError) -> bool {
    matches!(err, StoreError::Custom(text) if text.starts_with(WRONG))
}

/// Whether a page audit accounts for every page of the file.
pub fn check_page_count(audit: &ethrexdb::AuditReport) -> Result<(), StoreError> {
    let known =
        audit.live_tree_pages + audit.free_list_meta_pages + audit.free_or_quarantined_pages;
    // The first two pages are the roots.
    let pages = audit.next_id.saturating_sub(2);
    if known != pages {
        return Err(StoreError::Custom(format!(
            "state file: {known} of {pages} pages are in use or free"
        )));
    }
    Ok(())
}

/// Check the durable state of `db`, whose pages `store` reads. Its root has to be `state_root`.
pub fn audit_merkle(
    db: &Database,
    store: &dyn PageStore,
    state_root: ethrex_common::H256,
) -> Result<MerkleAudit, StoreError> {
    audit_merkle_and_codes(db, store, state_root).map(|(audit, _)| audit)
}

/// [`audit_merkle`], and the hashes of all bytecode that accounts have.
pub fn audit_merkle_and_codes(
    db: &Database,
    store: &dyn PageStore,
    state_root: ethrex_common::H256,
) -> Result<(MerkleAudit, HashSet<[u8; 32]>), StoreError> {
    let (block, audit, codes) = audit(db, store)?;
    if block.state_root.0 != state_root.0 {
        return Err(bad(format!(
            "the root is {:?} and not {state_root:?}",
            block.state_root
        )));
    }
    Ok((audit, codes))
}

/// Check the durable state of `db` against the state root that it names, while blocks go on. The
/// caller has to compare the block with the chain. The last part is the hashes of all bytecode that
/// accounts have.
#[allow(clippy::type_complexity)]
pub fn audit_durable(
    db: &Database,
    store: &dyn PageStore,
) -> Result<(BlockId, MerkleAudit, HashSet<[u8; 32]>), StoreError> {
    audit(db, store)
}

#[allow(clippy::type_complexity)]
fn audit(
    db: &Database,
    store: &dyn PageStore,
) -> Result<(BlockId, MerkleAudit, HashSet<[u8; 32]>), StoreError> {
    if !db.is_format_v6() {
        return Err(bad("only database format v6 can be checked"));
    }
    // Pins the pages.
    let snapshot = db.begin_read(At::Head).map_err(unread)?;
    let (_, block, state, merkle, next_id, _, _) = snapshot.ring_snapshot_info();
    let state_root = ethrex_common::H256(block.state_root.0);
    let (accounts, slots, anchors) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let codes = Mutex::new(HashSet::new());
    // Topmost anchors belong to one value of the first byte, and so does everything below them.
    let parts = (0..=u8::MAX)
        .into_par_iter()
        .map(|byte| {
            let mut checker = Checker::default();
            let upper = entries(store, merkle, next_id, byte)?;
            let mut upper = upper.into_iter().peekable();
            let mut failure = None;
            scan(store, state, next_id, byte, |key, value| {
                if failure.is_some() {
                    return;
                }
                let mut step = || {
                    while let Some((key, value)) = upper.next_if(|(upper, _)| *upper < key) {
                        checker.entry(key, &value)?;
                    }
                    checker.entry(key, value)
                };
                failure = step().err();
            })?;
            if let Some(failure) = failure {
                return Err(failure);
            }
            for (key, value) in upper {
                checker.entry(key, &value)?;
            }
            let seen = std::mem::take(&mut checker.codes);
            codes
                .lock()
                .map_err(|_| StoreError::LockError)?
                .extend(seen);
            let found = checker.finish()?;
            accounts.fetch_add(found.1.accounts, Ordering::Relaxed);
            slots.fetch_add(found.1.slots, Ordering::Relaxed);
            anchors.fetch_add(found.1.anchors, Ordering::Relaxed);
            Ok(found.0)
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    check_root(parts.into_iter().flatten(), state_root)?;
    let audit = MerkleAudit {
        accounts: accounts.into_inner(),
        slots: slots.into_inner(),
        anchors: anchors.into_inner(),
    };
    let codes = codes.into_inner().map_err(|_| StoreError::LockError)?;
    Ok((block, audit, codes))
}

fn check_root(
    tops: impl IntoIterator<Item = (usize, SubtreeSummary)>,
    state_root: ethrex_common::H256,
) -> Result<(), StoreError> {
    let mut buckets = vec![SubtreeSummary::Empty; 1 << (4 * STATE_DEPTH)];
    for (index, summary) in tops {
        buckets[index] = summary;
    }
    let root = combine_bucket_summaries_to_root(STATE_DEPTH, &buckets);
    if root.0 != state_root.0 {
        return Err(bad(format!(
            "the accounts give the state root {root:?}, expected {state_root:?}"
        )));
    }
    Ok(())
}

fn scan(
    store: &dyn PageStore,
    root: PageRef,
    next_id: u64,
    byte: u8,
    visit: impl FnMut(DbKey, &[u8]),
) -> Result<(), StoreError> {
    if root.is_null() {
        return Ok(());
    }
    let low = DbKey {
        path: NibblePath::from_nibbles(&[byte >> 4, byte & 15]).map_err(bad)?,
        tag: KeyTag::StateNode,
    };
    let mut last = [0xff; 32];
    last[0] = byte;
    let high = DbKey::flat_storage(AccountHash(H256(last)), SlotHash(H256([0xff; 32])));
    // Small, so that pages come from the disk and not from an earlier use.
    let cache = S3FifoPageCache::new(4 * 1024 * 1024);
    scan_range(root, next_id, low, high, store, &cache, visit).map_err(unread)
}

type Entry = (DbKey, Vec<u8>);

/// The upper anchors, about 10 MB for each byte on Mainnet.
fn entries(
    store: &dyn PageStore,
    root: PageRef,
    next_id: u64,
    byte: u8,
) -> Result<Vec<Entry>, StoreError> {
    let mut all = Vec::new();
    scan(store, root, next_id, byte, |key, value| {
        all.push((key, value.to_vec()));
    })?;
    Ok(all)
}

/// The value of an account or a slot, as far as hashing needs it.
trait Leaf: Sized {
    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary;
}

impl Leaf for AccountState {
    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary {
        compute_summary_from_sorted_accounts(leaves)
    }
}

impl Leaf for U256 {
    fn summary(leaves: &[(NibblePath, Self)]) -> SubtreeSummary {
        compute_summary_from_sorted_slots(leaves)
    }
}

/// An anchor whose subtree is being read.
struct Frame {
    prefix: NibblePath,
    /// None if it summarizes its keys without children.
    children: Option<Box<[SubtreeSummary; 16]>>,
    summary: SubtreeSummary,
    /// The child that is being read, and whether it had an anchor of its own.
    child: usize,
    anchored: bool,
}

/// One trie, read in the order of its keys.
struct Walk<L> {
    frames: Vec<Frame>,
    /// Keys below the current child of the innermost frame, or of a trie without anchors.
    keys: Vec<(NibblePath, L)>,
}

impl<L> Default for Walk<L> {
    fn default() -> Self {
        Self {
            frames: Vec::new(),
            keys: Vec::new(),
        }
    }
}

/// Whether two summaries describe the same subtree, seen from its parent.
fn same(stored: &SubtreeSummary, computed: &SubtreeSummary, depth: usize) -> bool {
    use SubtreeSummary::{BranchAt, Empty, HashedSingleLeaf, SingleLeaf};
    match (stored, computed) {
        (Empty, Empty) => true,
        (SingleLeaf { .. }, SingleLeaf { .. }) => stored == computed,
        (
            HashedSingleLeaf {
                key,
                leaf_hash,
                child_depth,
            },
            SingleLeaf {
                key: computed_key, ..
            },
        ) => {
            key == computed_key
                && usize::from(*child_depth) == depth
                && computed.to_child_ref(depth)
                    == ethrexdb::merkle_v2::MptChildRef::Hash(*leaf_hash)
        }
        (BranchAt { .. }, BranchAt { .. }) => stored == computed,
        _ => false,
    }
}

/// Position and hash of a branch.
fn branch(summary: &SubtreeSummary) -> Option<(NibblePath, ethrexdb::merkle_v2::MptChildRef)> {
    use SubtreeSummary::{BranchAt, CoLocatedSplitBranchAt, SplitBranch16, SplitBranchAt};
    match summary {
        BranchAt {
            branch_path,
            branch_ref,
        }
        | SplitBranchAt {
            branch_path,
            branch_ref,
        }
        | CoLocatedSplitBranchAt {
            branch_path,
            branch_ref,
        }
        | SplitBranch16 {
            branch_path,
            branch_ref,
            ..
        } => Some((branch_path.to_nibble_path(), *branch_ref)),
        _ => None,
    }
}

impl<L: Leaf> Walk<L> {
    /// Finish everything that `path` is not below.
    fn enter(&mut self, path: &NibblePath) -> Result<(), StoreError> {
        while let Some(frame) = self.frames.last()
            && !path.starts_with(&frame.prefix)
        {
            self.close()?;
        }
        if let Some(frame) = self.frames.last()
            && frame.children.is_some()
        {
            let next = path.get(frame.prefix.len()).into();
            self.move_to(next)?;
        }
        Ok(())
    }

    /// Check the children of the innermost frame up to `next`, without that one.
    fn move_to(&mut self, next: usize) -> Result<(), StoreError> {
        let Some(Frame {
            prefix,
            children: Some(children),
            child,
            anchored,
            ..
        }) = self.frames.last_mut()
        else {
            return Ok(());
        };
        while *child < next {
            let stored = &children[*child];
            let computed = L::summary(&self.keys);
            // A child with an anchor was compared with it when that came.
            let right = if stored.is_split() {
                *anchored && self.keys.is_empty()
            } else {
                !*anchored && same(stored, &computed, prefix.len() + 1)
            };
            if !right {
                return Err(bad(format!(
                    "child {child:x} of the anchor at {prefix:?} does not match its keys"
                )));
            }
            self.keys.clear();
            *anchored = false;
            *child += 1;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), StoreError> {
        self.move_to(16)?;
        if let Some(frame) = self.frames.pop()
            && frame.children.is_none()
        {
            let right = same(&frame.summary, &L::summary(&self.keys), frame.prefix.len());
            self.keys.clear();
            if !right {
                return Err(bad(format!(
                    "the anchor at {:?} does not match its keys",
                    frame.prefix
                )));
            }
        }
        Ok(())
    }

    /// `prefix` is within the trie. `is_top` says whether an anchor may be there without a parent.
    fn anchor(
        &mut self,
        prefix: NibblePath,
        summary: SubtreeSummary,
        is_top: bool,
    ) -> Result<(), StoreError> {
        let wrong = |why: &str| bad(format!("the anchor at {prefix:?} {why}"));
        self.enter(&prefix)?;
        match self.frames.last_mut() {
            None if is_top && self.keys.is_empty() => {}
            None => return Err(wrong("has no parent")),
            Some(parent) => {
                let depth = parent.prefix.len();
                let Some(children) = &parent.children else {
                    return Err(wrong("is below one without children"));
                };
                if prefix.len() != depth + 1 || parent.anchored || !self.keys.is_empty() {
                    return Err(wrong("is not in its place"));
                }
                let stored = &children[usize::from(prefix.get(depth))];
                if !stored.is_split() || branch(stored) != branch(&summary) {
                    return Err(wrong("does not match its parent"));
                }
                parent.anchored = true;
            }
        }
        let children = summary
            .inline_children()
            .map(|children: &SplitChildren16| Box::new(children.to_summary_array()));
        if let Some(children) = &children {
            let depth = prefix.len() + 1;
            let misplaced = children.iter().any(|child| {
                matches!(child, SubtreeSummary::HashedSingleLeaf { child_depth, .. }
                    if usize::from(*child_depth) != depth)
            });
            if misplaced || branch(&combine_children(prefix, children)) != branch(&summary) {
                return Err(wrong("does not have the hash of its children"));
            }
        } else if summary.is_split() {
            return Err(wrong("lacks its children"));
        }
        self.frames.push(Frame {
            prefix,
            children,
            summary,
            child: 0,
            anchored: false,
        });
        Ok(())
    }

    fn key(&mut self, path: NibblePath, leaf: L) -> Result<(), StoreError> {
        self.enter(&path)?;
        if self.frames.last().is_some_and(|frame| frame.anchored) {
            return Err(bad(format!("the anchor above {path:?} does not cover it")));
        }
        if self.keys.last().is_some_and(|(last, _)| *last >= path) {
            return Err(bad(format!("{path:?} is out of order")));
        }
        if self.keys.len() == MAX_KEYS {
            return Err(bad(format!("too many keys without an anchor at {path:?}")));
        }
        self.keys.push((path, leaf));
        Ok(())
    }

    fn close_all(&mut self) -> Result<(), StoreError> {
        while !self.frames.is_empty() {
            self.close()?;
        }
        Ok(())
    }
}

/// The accounts and slots of a part of the state.
#[derive(Default)]
struct Checker {
    state: Walk<AccountState>,
    tops: Vec<(usize, SubtreeSummary)>,
    account: Option<Account>,
    found: MerkleAudit,
    codes: HashSet<[u8; 32]>,
}

struct Account {
    hash: H256,
    path: NibblePath,
    row: FlatAccountRow,
    /// Root of the topmost storage anchor.
    root: Option<H256>,
    storage: Walk<U256>,
}

impl Checker {
    fn entry(&mut self, key: DbKey, value: &[u8]) -> Result<(), StoreError> {
        match key.tag {
            KeyTag::StateMerkleAnchor => {
                self.finish_account()?;
                self.found.anchors += 1;
                let summary = SubtreeSummary::decode_for_format(value, true).map_err(bad)?;
                let is_top = key.path.len() == STATE_DEPTH;
                if is_top {
                    self.state.close_all()?;
                    let index = bucket_index_from_path(&key.path, STATE_DEPTH);
                    self.tops.push((index, summary.clone()));
                }
                self.state.anchor(key.path, summary, is_top)
            }
            KeyTag::FlatAccount => {
                self.finish_account()?;
                self.found.accounts += 1;
                let (row, _) = FlatAccountRow::decode_for_format(value, true).map_err(bad)?;
                if row.account.code_hash != EMPTY_KECCAK_HASH {
                    self.codes.insert(row.account.code_hash.0);
                }
                self.account = Some(Account {
                    hash: key.path.prefix_h256().ok_or_else(|| bad("short account"))?,
                    path: key.path,
                    row,
                    root: None,
                    storage: Walk::default(),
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
                    let row = FlatStorageRow::decode(value).map_err(bad)?;
                    if row.storage_generation != account.row.storage_generation {
                        return Ok(());
                    }
                    self.found.slots += 1;
                    return account.storage.key(path, row.value);
                }
                let (generation, summary) =
                    SubtreeSummary::decode_storage_for_format(value, true).map_err(bad)?;
                if generation != account.row.storage_generation {
                    return Ok(());
                }
                self.found.anchors += 1;
                let is_top = path.is_empty();
                if is_top {
                    account.root = Some(summary.to_root_hash());
                }
                account.storage.anchor(path, summary, is_top)
            }
            KeyTag::StateNode | KeyTag::StorageNode => Err(bad("a node of an old format")),
        }
    }

    fn finish_account(&mut self) -> Result<(), StoreError> {
        let Some(mut account) = self.account.take() else {
            return Ok(());
        };
        account.storage.close_all()?;
        // Small tries have no anchor, so their keys are still here.
        let root = account
            .root
            .unwrap_or_else(|| U256::summary(&account.storage.keys).to_root_hash());
        if root != account.row.account.storage_root {
            return Err(bad(format!(
                "the slots of account {:?} do not have its storage root",
                account.hash
            )));
        }
        self.state.key(account.path, account.row.account)?;
        if self.state.frames.is_empty() {
            return Err(bad(format!("no anchor covers account {:?}", account.hash)));
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Vec<(usize, SubtreeSummary)>, MerkleAudit), StoreError> {
        self.finish_account()?;
        self.state.close_all()?;
        Ok((self.tops, self.found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrexdb::{
        BlockId, Config, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, FlatBlockUpdate, PosixFileStore,
        merkle_v2::{MptChildRef, SmallRlp},
    };
    use std::sync::Arc;

    fn hash(seed: u64) -> H256 {
        H256(ethrex_common::utils::keccak(seed.to_be_bytes()).0)
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        db: Database,
        store: Arc<PosixFileStore>,
        root: ethrex_common::H256,
    }

    /// Accounts and contracts of all sizes, changed by several blocks, so that anchors come from
    /// EthrexDB's incremental updates and not only from a first build.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.dat");
        let genesis = BlockId {
            number: 0,
            hash: H256([1; 32]),
            state_root: EMPTY_TRIE_HASH,
        };
        let db = Database::create_v6(
            Arc::new(PosixFileStore::create_new(&path).unwrap()),
            Config::default()
                .cache_bytes(64 * 1024 * 1024)
                .async_checkpoint(false),
            genesis,
        )
        .unwrap();
        let mut parent = genesis;
        for number in 1..=6u64 {
            let account = |seed: u64, nonce| {
                let state = AccountState {
                    nonce,
                    balance: U256::from_u64(seed),
                    storage_root: EMPTY_TRIE_HASH,
                    code_hash: EMPTY_KECCAK_HASH,
                };
                (AccountHash(hash(seed)), Some(state))
            };
            // Many below one bucket, some removed again.
            let mut accounts: Vec<_> = (0..20_000)
                .filter(|seed| seed % 7 == number || number == 1)
                .map(|seed| account(seed, number))
                .collect();
            for (seed, slot) in accounts.iter_mut().enumerate() {
                if number == 5 && seed % 3 == 0 {
                    slot.1 = None;
                }
            }
            let sizes = [1u64, 5, 19, 20, 21, 300, 20_000];
            let mut storage = Vec::new();
            for (index, size) in sizes.iter().enumerate() {
                let owner = 1_000_000 + index as u64;
                accounts.push(account(owner, number));
                let mut slots: Vec<_> = (0..*size)
                    .filter(|slot| number == 1 || slot % 5 == number % 5)
                    .map(|slot| {
                        let gone = number == 4 && slot % 2 == 0;
                        let value = (!gone).then(|| U256::from_u64(slot + number));
                        (SlotHash(hash(slot)), value)
                    })
                    .collect();
                slots.sort_by_key(|(slot, _)| *slot);
                storage.push((AccountHash(hash(owner)), slots));
            }
            accounts.sort_by_key(|(account, _)| *account);
            storage.sort_by_key(|(account, _)| *account);
            parent = db
                .commit_flat_v2(FlatBlockUpdate {
                    parent,
                    block_number: number,
                    block_hash: H256([number as u8 + 1; 32]),
                    accounts,
                    storage,
                    wiped_storages: vec![],
                })
                .unwrap()
                .visible
                .block;
        }
        db.checkpoint_through(parent.hash).unwrap();
        let store = Arc::new(PosixFileStore::open_read_only(&path).unwrap());
        Fixture {
            _tmp: tmp,
            db,
            store,
            root: ethrex_common::H256(parent.state_root.0),
        }
    }

    /// The same kinds of accounts from a bulk load, as after a snap sync or a rebuilt download.
    fn bulk_fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.dat");
        let mut accounts: Vec<_> = (0..20_000)
            .map(|seed| (hash(seed), seed, 0))
            .chain((0..6).map(|n| (hash(1_000_000 + n), 7, 4u64.pow(n as u32 + 1))))
            .collect();
        accounts.sort();
        let sizes: std::collections::HashMap<_, _> = accounts
            .iter()
            .map(|(hash, _, size)| (*hash, *size))
            .collect();
        let rows = accounts.iter().map(|(hash, nonce, _)| {
            let state = AccountState {
                nonce: *nonce,
                balance: U256::from_u64(1),
                storage_root: EMPTY_TRIE_HASH,
                code_hash: EMPTY_KECCAK_HASH,
            };
            Ok::<_, ethrexdb::BulkError>((AccountHash(*hash), state))
        });
        let (_db, _, root) = ethrexdb::EthrexStateStore::bulk_load_v6_streaming_bounded_path(
            &path,
            Config::default(),
            7,
            H256([7; 32]),
            None,
            ethrexdb::BulkConfig::default(),
            rows,
            |account| {
                let mut slots: Vec<_> = (0..sizes[&account.0]).map(hash).collect();
                slots.sort();
                let slots = slots.into_iter();
                Ok(slots.map(|slot| Ok((SlotHash(slot), U256::from_u64(9)))))
            },
        )
        .unwrap();
        let store = Arc::new(PosixFileStore::open_read_only(&path).unwrap());
        let db = Database::open_read_only(store.clone(), Config::default()).unwrap();
        Fixture {
            _tmp: tmp,
            db,
            store,
            root: ethrex_common::H256(root.0),
        }
    }

    impl Fixture {
        /// Everything that is stored, in order.
        fn entries(&self) -> Vec<Entry> {
            let snapshot = self.db.begin_read(At::Head).unwrap();
            let (_, _, state, merkle, next_id, _, _) = snapshot.ring_snapshot_info();
            let mut all = Vec::new();
            for byte in 0..=u8::MAX {
                for root in [state, merkle] {
                    all.extend(entries(self.store.as_ref(), root, next_id, byte).unwrap());
                }
            }
            all.sort_by_key(|(key, _)| *key);
            all
        }

        fn check(&self, entries: &[Entry]) -> Result<MerkleAudit, StoreError> {
            let mut checker = Checker::default();
            for (key, value) in entries {
                checker.entry(*key, value)?;
            }
            let (tops, found) = checker.finish()?;
            check_root(tops, self.root).map(|()| found)
        }
    }

    #[test]
    fn stored_hashes_have_to_follow_from_the_keys() {
        let mut kinds = refuses_every_change(&fixture());
        kinds.extend(refuses_every_change(&bulk_fixture()));
        // Hashes of single keys are rare here, see below.
        assert!(kinds.len() >= 5, "{kinds:?}");
    }

    #[test]
    fn the_hash_of_a_single_key_is_compared() {
        let path = NibblePath::from_nibbles(&[7; 64]).unwrap();
        let computed = U256::summary(&[(path, U256::from_u64(5))]);
        let SubtreeSummary::SingleLeaf { key, .. } = &computed else {
            panic!("{computed:?}");
        };
        // Long enough to be hashed at depth 4.
        let MptChildRef::Hash(leaf_hash) = computed.to_child_ref(4) else {
            panic!("inline");
        };
        let stored = |leaf_hash, child_depth| SubtreeSummary::HashedSingleLeaf {
            key: *key,
            leaf_hash,
            child_depth,
        };
        assert!(same(&stored(leaf_hash, 4), &computed, 4));
        assert!(!same(&stored(H256([1; 32]), 4), &computed, 4));
        assert!(!same(&stored(leaf_hash, 5), &computed, 4));
        let other = NibblePath::from_nibbles(&[8; 64]).unwrap();
        let other = U256::summary(&[(other, U256::from_u64(5))]);
        assert!(!same(&stored(leaf_hash, 4), &other, 4));
        assert!(!same(&SubtreeSummary::Empty, &computed, 4));
        assert!(!same(&computed, &SubtreeSummary::Empty, 4));
    }

    fn refuses_every_change(fixture: &Fixture) -> std::collections::BTreeSet<&'static str> {
        let audit = audit_merkle(&fixture.db, fixture.store.as_ref(), fixture.root).unwrap();
        assert!(audit.accounts > 15_000 && audit.slots > 5_000, "{audit:?}");
        let entries = fixture.entries();
        assert_eq!(fixture.check(&entries).unwrap(), audit);
        let anchors: Vec<usize> = (0..entries.len())
            .filter(|index| {
                matches!(
                    entries[*index].0.tag,
                    KeyTag::StateMerkleAnchor | KeyTag::StorageMerkleAnchor
                )
            })
            .collect();
        assert_eq!(audit.anchors, anchors.len() as u64);
        let wrong_root = ethrex_common::H256::repeat_byte(1);
        assert!(audit_merkle(&fixture.db, fixture.store.as_ref(), wrong_root).is_err());

        // Change one hash in one anchor after the other. Each must be noticed.
        let flip = |hash: &mut MptChildRef| {
            if let MptChildRef::Hash(hash) = hash {
                hash.0[31] ^= 1;
            }
        };
        let mut kinds = std::collections::BTreeSet::new();
        // The part that a change is in has to notice it by itself.
        let part = |entries: &[Entry]| {
            let mut checker = Checker::default();
            for (key, value) in entries {
                checker.entry(*key, value)?;
            }
            checker.finish()
        };
        for index in anchors.iter().copied().step_by(anchors.len() / 400 + 1) {
            let (key, value) = &entries[index];
            let byte = |key: &DbKey| (key.path.get(0), key.path.get(1));
            let from = entries.partition_point(|(k, _)| byte(k) < byte(key));
            let to = entries.partition_point(|(k, _)| byte(k) <= byte(key));
            let (near, index) = (&entries[from..to], index - from);
            assert!(part(near).is_ok());
            let storage = key.tag == KeyTag::StorageMerkleAnchor;
            let (generation, summary) = if storage {
                SubtreeSummary::decode_storage_for_format(value, true).unwrap()
            } else {
                (0, SubtreeSummary::decode_for_format(value, true).unwrap())
            };
            let encode = |summary: &SubtreeSummary| {
                if storage {
                    summary.encode_storage_v4(generation)
                } else {
                    summary.encode_v4()
                }
            };
            let mut variants = Vec::new();
            let mut own = summary.clone();
            match &mut own {
                SubtreeSummary::SplitBranch16 { branch_ref, .. }
                | SubtreeSummary::BranchAt { branch_ref, .. } => flip(branch_ref),
                _ => continue,
            }
            variants.push(("its own hash", own));
            if let SubtreeSummary::SplitBranch16 {
                branch_path,
                branch_ref,
                children,
                child_heap_bytes,
            } = &summary
            {
                let all = children.to_summary_array();
                for child in 0..16 {
                    let mut changed = all.clone();
                    let kind = match &mut changed[child] {
                        SubtreeSummary::BranchAt { branch_ref, .. } => {
                            flip(branch_ref);
                            "a child's hash"
                        }
                        SubtreeSummary::HashedSingleLeaf { leaf_hash, .. } => {
                            leaf_hash.0[0] ^= 1;
                            "a single key's hash"
                        }
                        SubtreeSummary::SplitBranchAt { branch_ref, .. }
                        | SubtreeSummary::CoLocatedSplitBranchAt { branch_ref, .. } => {
                            flip(branch_ref);
                            "an anchored child's hash"
                        }
                        SubtreeSummary::Empty => {
                            changed[child] = all
                                .iter()
                                .find(|c| **c != SubtreeSummary::Empty)
                                .unwrap()
                                .clone();
                            "an invented child"
                        }
                        SubtreeSummary::SingleLeaf { value_rlp, .. } => {
                            let mut value = value_rlp.as_ref().to_vec();
                            *value.last_mut().unwrap() ^= 1;
                            *value_rlp = SmallRlp::from_vec(value);
                            "a single key's value"
                        }
                        _ => continue,
                    };
                    let wrong = SubtreeSummary::SplitBranch16 {
                        branch_path: *branch_path,
                        branch_ref: *branch_ref,
                        children: Arc::new(SplitChildren16::from_array_v6(changed)),
                        child_heap_bytes: *child_heap_bytes,
                    };
                    variants.push((kind, wrong));
                }
            }
            for (kind, wrong) in variants {
                if wrong == summary {
                    continue;
                }
                kinds.insert(kind);
                let mut changed = near.to_vec();
                changed[index].1 = encode(&wrong);
                // An invented child can be unencodable, which is as good.
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| part(&changed)));
                assert!(!matches!(result, Ok(Ok(_))), "{kind} at {key:?}");
            }
            // A missing anchor.
            let mut fewer = near.to_vec();
            fewer.remove(index);
            assert!(part(&fewer).is_err(), "without {key:?}");
        }
        // Leaves decide, whatever the anchors say.
        for tag in [KeyTag::FlatAccount, KeyTag::FlatStorage] {
            let index = entries.iter().position(|(key, _)| key.tag == tag).unwrap();
            let mut fewer = entries.clone();
            fewer.remove(index);
            assert!(fixture.check(&fewer).is_err(), "{tag:?}");
        }
        kinds
    }

    /// 20,000 accounts, and a contract with 2,000 slots whose values are easy to find in the file.
    fn on_disk(path: &std::path::Path) -> (Database, BlockId) {
        let genesis = BlockId {
            number: 0,
            hash: H256([1; 32]),
            state_root: EMPTY_TRIE_HASH,
        };
        let store = Arc::new(PosixFileStore::create_new(path).unwrap());
        let config = Config::default().async_checkpoint(false);
        let db = Database::create_v6(store, config, genesis).unwrap();
        let state = AccountState {
            nonce: 1,
            balance: U256::from_u64(5),
            storage_root: EMPTY_TRIE_HASH,
            code_hash: EMPTY_KECCAK_HASH,
        };
        let mut accounts: Vec<_> = (0..20_000)
            .map(|seed| (AccountHash(hash(seed)), Some(state)))
            .collect();
        accounts.sort_by_key(|(account, _)| *account);
        let mut slots: Vec<_> = (0..2_000)
            .map(|slot| (SlotHash(hash(slot)), Some(U256(hash(slot + 5_000).0))))
            .collect();
        slots.sort_by_key(|(slot, _)| *slot);
        let block = db
            .commit_flat_v2(FlatBlockUpdate {
                parent: genesis,
                block_number: 1,
                block_hash: H256([2; 32]),
                accounts,
                storage: vec![(AccountHash(hash(7)), slots)],
                wiped_storages: vec![],
            })
            .unwrap()
            .visible
            .block;
        db.checkpoint_through(block.hash).unwrap();
        (db, block)
    }

    /// Everything stored in a closed file.
    fn stored(path: &std::path::Path) -> Vec<Entry> {
        let store = PosixFileStore::open_read_only(path).unwrap();
        let db = Database::open_read_only(Arc::new(store), Config::default()).unwrap();
        let fixture = Fixture {
            _tmp: tempfile::tempdir().unwrap(),
            db,
            store: Arc::new(PosixFileStore::open_read_only(path).unwrap()),
            root: Default::default(),
        };
        fixture.entries()
    }

    /// Flip a bit in the last byte of `needle` wherever it is in the file, with valid checksums.
    fn tamper(path: &std::path::Path, needle: &[u8; 32]) {
        let mut file = std::fs::read(path).unwrap();
        for page in file.as_chunks_mut::<{ ethrexdb::PAGE_SIZE }>().0 {
            let found: Vec<_> = page
                .windows(32)
                .enumerate()
                .filter(|(_, bytes)| bytes == needle)
                .map(|(at, _)| at)
                .collect();
            for at in &found {
                page[at + 31] ^= 1;
            }
            if !found.is_empty() {
                let crc = ethrexdb::page::page_crc32c(page, 8);
                page[8..12].copy_from_slice(&crc.to_le_bytes());
            }
        }
        std::fs::write(path, file).unwrap();
    }

    /// EthrexDB's recomputation of the root reads accounts and slots only. So it finds a wrong one,
    /// although its anchor is untouched. For the same reason it cannot find a wrong anchor, which
    /// then makes a later block wrong. The comparison here finds both.
    #[test]
    fn a_right_root_says_nothing_about_stored_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let good = tmp.path().join("good.dat");
        let (db, block) = on_disk(&good);
        drop(db);
        let entries = stored(&good);
        let open = |path: &std::path::Path| {
            let store = Arc::new(PosixFileStore::open_read_only(path).unwrap());
            let db = Database::open_read_only(store.clone(), Config::default()).unwrap();
            (db, store)
        };
        let checks = |path: &std::path::Path| {
            let (db, store) = open(path);
            let root = db.verify_inline_merkle_v2().map(|root| root.0);
            let audit = audit_merkle(&db, store.as_ref(), ethrex_common::H256(block.state_root.0));
            (root, audit.map(drop))
        };
        let (root, audit) = checks(&good);
        assert_eq!(root.unwrap(), block.state_root.0);
        audit.unwrap();

        // A copy in which exactly one stored entry differs, and that has the wanted tag.
        let changed = |name: &str, tag: KeyTag, needles: Vec<[u8; 32]>| {
            let path = tmp.path().join(name);
            for needle in needles {
                std::fs::copy(&good, &path).unwrap();
                tamper(&path, &needle);
                let after = stored(&path);
                assert_eq!(after.len(), entries.len());
                let differ: Vec<_> = (0..entries.len())
                    .filter(|index| entries[*index] != after[*index])
                    .collect();
                if let [index] = differ[..]
                    && entries[index].0.tag == tag
                {
                    return (path, entries[index].0);
                }
            }
            panic!("nothing to change for {name}");
        };

        let values = (0..50).map(|slot| hash(slot + 5_000).0).collect();
        let (leaf, _) = changed("leaf.dat", KeyTag::FlatStorage, values);
        let (root, audit) = checks(&leaf);
        let err = root.unwrap_err().to_string();
        assert!(err.contains("storage root mismatch"), "{err}");
        assert!(audit.is_err());

        for (name, tag) in [
            ("storage.dat", KeyTag::StorageMerkleAnchor),
            ("state.dat", KeyTag::StateMerkleAnchor),
        ] {
            let hashes = entries
                .iter()
                .filter(|(key, _)| key.tag == tag)
                .filter_map(|(_, value)| {
                    let summary = if tag == KeyTag::StateMerkleAnchor {
                        SubtreeSummary::decode_for_format(value, true).unwrap()
                    } else {
                        SubtreeSummary::decode_storage_for_format(value, true)
                            .unwrap()
                            .1
                    };
                    // A hash of a child, or its own if it summarizes its keys directly.
                    let own = [summary.clone()];
                    let children = summary.inline_children().map(|c| c.to_summary_array());
                    let children = children.as_ref().map_or(&own[..], |c| &c[..]);
                    children.iter().find_map(|child| match child {
                        SubtreeSummary::BranchAt {
                            branch_ref: MptChildRef::Hash(hash),
                            ..
                        } => Some(hash.0),
                        _ => None,
                    })
                })
                .take(50)
                .collect();
            let (anchor, key) = changed(name, tag, hashes);
            let (root, audit) = checks(&anchor);
            assert_eq!(
                root.unwrap(),
                block.state_root.0,
                "the root does not notice {key:?}"
            );
            assert!(audit.is_err(), "{key:?}");

            // The next block that changes something beside it gets a wrong root from it.
            let next = |path: &std::path::Path| {
                let store = Arc::new(PosixFileStore::open(path).unwrap());
                let config = Config::default().async_checkpoint(false);
                let db = Database::open(store, config).unwrap();
                let roots: Vec<_> = (0..2_000u64)
                    .scan(block, |parent, step| {
                        let account = AccountHash(hash(step));
                        let state = AccountState {
                            nonce: 2,
                            balance: U256::from_u64(6),
                            storage_root: EMPTY_TRIE_HASH,
                            code_hash: EMPTY_KECCAK_HASH,
                        };
                        let slot = (SlotHash(hash(step)), Some(U256::from_u64(1)));
                        let done = db
                            .commit_flat_v2(FlatBlockUpdate {
                                parent: *parent,
                                block_number: parent.number + 1,
                                block_hash: hash(1_000_000 + step),
                                accounts: vec![(account, Some(state))],
                                storage: vec![(AccountHash(hash(7)), vec![slot])],
                                wiped_storages: vec![],
                            })
                            .unwrap();
                        *parent = done.visible.block;
                        Some(done.state_root)
                    })
                    .collect();
                roots
            };
            let copy = tmp.path().join("copy.dat");
            std::fs::copy(&good, &copy).unwrap();
            let (right, wrong) = (next(&copy), next(&anchor));
            let first = right.iter().zip(&wrong).position(|(a, b)| a != b);
            println!(
                "a wrong {:?} makes block {first:?} after the snapshot wrong",
                key.tag
            );
            assert!(first.is_some(), "{key:?}");
        }
    }
}
