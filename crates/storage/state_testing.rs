//! Databases for tests of the checks of a state file, and ways to damage them.
use crate::{leaf_page::seal, merkle_reference};
use anyhow::{Context, Result};
use ethrexdb::{
    AccountHash, AccountState, AlignedPage, BlockId, Config, Database, EMPTY_KECCAK_HASH,
    EMPTY_TRIE_HASH, FlatBlockUpdate, H256, PAGE_SIZE, PageId, PageRef, PosixFileStore, SlotHash,
    U256, keccak256,
    page::{FanOutPageView, KvPageView, PageKind, RootPage, page_kind_fast},
};
use std::{fs, path::Path, sync::Arc};

pub type Page = [u8; PAGE_SIZE];

/// Open a state file as a stopped database.
pub fn open(path: &Path) -> Result<Database> {
    let store = Arc::new(PosixFileStore::open_read_only(path)?);
    let config = Config::default()
        .cache_bytes(16 << 20)
        .async_checkpoint(false);
    Ok(Database::open_read_only(store, config)?)
}

pub fn hash(kind: &str, number: usize) -> H256 {
    keccak256(format!("{kind} {number}").as_bytes())
}

/// Contracts of all sizes, whose slots partly have the same hashes, and plain accounts.
pub fn database(path: &Path) -> Result<()> {
    database_of(path, 3_000, 20_000)
}

/// With so many accounts, and so many slots in the largest contract.
pub fn database_of(path: &Path, size: usize, most_slots: usize) -> Result<()> {
    let genesis = BlockId {
        number: 0,
        hash: H256([1; 32]),
        state_root: EMPTY_TRIE_HASH,
    };
    let config = Config::default()
        .cache_bytes(16 << 20)
        .async_checkpoint(false);
    let store = Arc::new(PosixFileStore::create_new(path)?);
    let db = Database::create_v6(store, config, genesis)?;
    let mut parent = genesis;
    for round in 1..=3 {
        let (mut accounts, mut storage) = (Vec::new(), Vec::new());
        for number in 0..size {
            let account = AccountHash(hash("account", number));
            let is_contract = number % 3 == 0;
            accounts.push((
                account,
                Some(AccountState {
                    nonce: (number * round) as u64,
                    balance: U256::from_u64((number as u64) << (number % 40)),
                    storage_root: EMPTY_TRIE_HASH,
                    code_hash: match is_contract {
                        true => hash("code", number % 7),
                        false => EMPTY_KECCAK_HASH,
                    },
                }),
            ));
            if is_contract {
                let slots = match number {
                    0 => most_slots,
                    _ if number % 30 == 0 => 400,
                    _ => number % 25,
                };
                let slots = (0..slots).map(|slot| {
                    let common = slot % 2 == 0;
                    let key = match common {
                        true => hash("common", slot),
                        false => hash("own", number * 100_000 + slot),
                    };
                    let mut value = [0; 32];
                    let len = 1 + (slot * 7 + number) % 32;
                    value[32 - len..].copy_from_slice(&hash("value", slot % 90 + round).0[..len]);
                    if slot % 5 == 0 {
                        value[20..].fill(0);
                    }
                    value[8] = 1;
                    (SlotHash(key), Some(U256(value)))
                });
                storage.push((account, slots.collect()));
            }
        }
        let update = FlatBlockUpdate {
            parent,
            block_number: round as u64,
            block_hash: hash("block", round),
            accounts,
            storage,
            // Later generations of the storage of some contracts.
            wiped_storages: match round {
                1 => vec![],
                _ => (0..size)
                    .step_by(33)
                    .map(|number| AccountHash(hash("account", number)))
                    .collect(),
            },
        };
        parent = db.commit_flat_v2(update)?.visible.block;
        db.checkpoint_through(parent.hash)?;
    }
    Ok(())
}

/// Plain accounts, half of them close together, so that there are anchors far down in the account trie.
pub fn many_accounts(count: u64) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.dat");
    let genesis = BlockId {
        number: 0,
        hash: H256([1; 32]),
        state_root: EMPTY_TRIE_HASH,
    };
    let store = Arc::new(PosixFileStore::create_new(&path)?);
    let config = Config::default()
        .cache_bytes(64 << 20)
        .async_checkpoint(false);
    let db = Database::create_v6(store, config, genesis)?;
    let mut accounts: Vec<_> = (0..count)
        .map(|number| {
            let state = AccountState {
                nonce: number,
                balance: U256::from_u64(number * 1_000_003),
                storage_root: EMPTY_TRIE_HASH,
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

pub fn page(bytes: &mut [u8], id: PageId) -> &mut Page {
    &mut bytes.as_chunks_mut::<PAGE_SIZE>().0[id as usize]
}

/// The newest root page and its number.
pub fn root(bytes: &[u8]) -> Result<(u64, RootPage, u16)> {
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

pub fn change_root(bytes: &mut [u8], change: impl FnOnce(&mut RootPage)) -> Result<()> {
    let (slot, mut root, major) = root(bytes)?;
    change(&mut root);
    *page(bytes, slot) = root.encode_with_major(major)?.0;
    Ok(())
}

/// Pages of the state's tree on this level.
pub fn on_level(bytes: &[u8], wanted: u8) -> Result<Vec<PageRef>> {
    let (_, newest, _) = root(bytes)?;
    below(bytes, newest.physical_root, wanted)
}

pub fn below(bytes: &[u8], root: PageRef, wanted: u8) -> Result<Vec<PageRef>> {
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

pub fn random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 8) as usize
}

/// The checks that the walk in [`crate::state_walk`] took the place of: an older version of the comparison of
/// all hashes, and the engine's audit of the pages.
pub fn old_checks_accept(bytes: &[u8]) -> Result<bool> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.dat");
    fs::write(&path, bytes)?;
    let Ok(db) = open(&path) else {
        return Ok(false);
    };
    let pages = PosixFileStore::open_read_only(&path)?;
    Ok(merkle_reference::check(&db, &pages).is_ok() && db.audit_allocator().is_ok())
}

/// Two databases with their pages in use: one with contracts and leftovers, and one with many anchors in the account
/// trie.
pub struct Damage {
    databases: Vec<(Vec<u8>, Vec<PageRef>)>,
    seed: u64,
    round: usize,
}

impl Damage {
    pub fn new(seed: u64) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.dat");
        database_of(&path, 240, 600)?;
        let mut databases = Vec::new();
        for good in [fs::read(path)?, many_accounts(4_000)?] {
            let (_, newest, _) = root(&good)?;
            let mut used = Vec::new();
            for level in 0..=2 {
                used.extend(on_level(&good, level)?);
                used.extend(below(&good, newest.merkle_root, level)?);
            }
            databases.push((good, used));
        }
        Ok(Self {
            databases,
            seed,
            round: 0,
        })
    }

    pub fn intact(&self) -> impl Iterator<Item = &[u8]> {
        self.databases.iter().map(|(good, _)| good.as_slice())
    }

    /// One of them with random changes to one or two pages, whose checksums are right again.
    pub fn damaged(&mut self) -> Result<Vec<u8>> {
        let (good, used) = &self.databases[self.round / 2 % 2];
        let mut bytes = good.clone();
        let mut random = || random(&mut self.seed);
        for _ in 0..1 + self.round % 2 {
            let id = used[random() % used.len()].id;
            let other = used[random() % used.len()].id;
            let source = good.as_chunks::<PAGE_SIZE>().0[other as usize];
            let target = page(&mut bytes, id);
            let at = random() % PAGE_SIZE;
            match random() % 5 {
                0 => target[at] ^= 1 << (random() % 8),
                1 => target[at] = random() as u8,
                // The start has the directory, the prefix and the tags.
                2 => target[at % 200] = random() as u8,
                3 => {
                    let len = (random() % 64).min(PAGE_SIZE - at);
                    let from = random() % (PAGE_SIZE - len);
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
        self.round += 1;
        Ok(bytes)
    }
}

/// A database whose contracts grow, shrink, are destroyed and come back, with anchors that appear, move from one
/// tree to the other, and go.
pub struct Life {
    pub db: Arc<Database>,
    parent: BlockId,
    seed: u64,
    /// The numbers of the slots of each contract.
    contracts: Vec<std::collections::BTreeSet<usize>>,
    /// Plain accounts close together.
    accounts: std::collections::BTreeSet<usize>,
}

impl Life {
    const CONTRACTS: usize = 12;

    pub fn new(path: &Path, seed: u64) -> Result<Self> {
        let genesis = BlockId {
            number: 0,
            hash: H256([1; 32]),
            state_root: EMPTY_TRIE_HASH,
        };
        let store = Arc::new(PosixFileStore::create_new(path)?);
        let config = Config::default()
            .cache_bytes(16 << 20)
            .async_checkpoint(false);
        Ok(Self {
            db: Arc::new(Database::create_v6(store, config, genesis)?),
            parent: genesis,
            seed,
            contracts: vec![Default::default(); Self::CONTRACTS],
            accounts: Default::default(),
        })
    }

    fn contract(number: usize) -> AccountHash {
        AccountHash(hash("contract", number))
    }

    fn account(number: usize) -> AccountHash {
        let mut hash = hash("account", number);
        hash.0[0] = 0x77;
        hash.0[1] &= 0x0f;
        AccountHash(hash)
    }

    /// One more block, which changes a few contracts and accounts. Then everything is on disk, or only sometimes.
    pub fn live(&mut self, always_on_disk: bool) -> Result<()> {
        let number = self.parent.number + 1;
        let (mut accounts, mut storage, mut wiped) = (Vec::new(), Vec::new(), Vec::new());
        let state = AccountState {
            nonce: number,
            balance: U256::from_u64(number),
            storage_root: EMPTY_TRIE_HASH,
            code_hash: hash("code", 1),
        };
        let mut seed = self.seed;
        let mut random = || random(&mut seed);
        let first = random() % Self::CONTRACTS;
        for index in [first, (first + 1 + random() % 5) % Self::CONTRACTS] {
            let (key, slots) = (Self::contract(index), &mut self.contracts[index]);
            let mut changes = std::collections::BTreeMap::new();
            // Sizes on both sides of every limit for anchors.
            let size = [0, 1, 7, 15, 40, 150, 400, 1_500, 4_000][random() % 9];
            let action = random() % 5;
            if action == 0 && !slots.is_empty() {
                // Destroyed, and perhaps there again in the same block.
                wiped.push(key);
                slots.clear();
            }
            if action == 0 && random() % 2 == 0 {
                accounts.push((key, None));
                continue;
            }
            while slots.len() < size {
                let slot = random() % 100_000;
                slots.insert(slot);
                changes.insert(SlotHash(hash("slot", slot)), Some(slot));
            }
            while action > 2 && slots.len() > size {
                let nth = random() % slots.len();
                let slot = *slots.iter().nth(nth).context("no slot")?;
                slots.remove(&slot);
                changes.insert(SlotHash(hash("slot", slot)), None);
            }
            accounts.push((key, Some(state)));
            let value = |slot| U256::from_u64(slot as u64 * number + 1);
            let changes = changes.into_iter();
            storage.push((
                key,
                changes.map(|(key, slot)| (key, slot.map(value))).collect(),
            ));
        }
        // The accounts come and go as well, up to a few thousand below a few nibbles.
        let target = [0, 3, 30, 300, 3_000][random() % 5];
        for _ in 0..random() % 700 {
            let account = random() % 6_000;
            let key = Self::account(account);
            if self.accounts.len() < target && self.accounts.insert(account) {
                accounts.push((key, Some(state)));
            } else if self.accounts.len() > target && self.accounts.remove(&account) {
                accounts.push((key, None));
            }
        }
        let on_disk = always_on_disk || random() % 3 == 0;
        self.seed = seed;
        // The last change of an account counts.
        accounts.reverse();
        accounts.sort_by_key(|(key, _)| *key);
        accounts.dedup_by_key(|(key, _)| *key);
        storage.sort_by_key(|(key, _): &(AccountHash, Vec<_>)| *key);
        wiped.sort();
        let update = FlatBlockUpdate {
            parent: self.parent,
            block_number: number,
            block_hash: hash("block", number as usize),
            accounts,
            storage,
            wiped_storages: wiped,
        };
        self.parent = self.db.commit_flat_v2(update)?.visible.block;
        if on_disk {
            self.db.checkpoint_through(self.parent.hash)?;
        }
        Ok(())
    }
}
