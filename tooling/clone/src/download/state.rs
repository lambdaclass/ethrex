//! Stream the accounts and slots of an untrusted state file into the bulk loader, which computes
//! every root from them.
use ethrex_common::{H256, U256, types::AccountState};
use ethrex_storage::{
    api::{BulkAccountIter, BulkSlotIter, ShardedFlatStateSlotOpener, ShardedFlatStateSource},
    error::StoreError,
};
use ethrexdb::{
    AccountHash, At, Database, DbKey, H256 as DbHash, PageStore, S3FifoPageCache, SlotHash,
    codec::{FlatAccountRow, FlatStorageRow},
    key::KeyTag,
    page::PageRef,
    tree::{scan_accounts_in_range, scan_range_leaf_views_bounded_with_jump},
};
use rayon::prelude::*;
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
};

/// Accounts are read by the first two bytes of their hash. Mainnet has about 5,000 in each such
/// range. More than this are read in several steps.
const ACCOUNTS_PER_BATCH: usize = if cfg!(test) { 2 } else { 1 << 16 };
/// Slots are read in ranges of at most this many leaf pages.
const MAX_LEAVES: usize = 64;
/// Mainnet has about two million distinct contracts.
const MAX_CODES: usize = 1 << 25;

fn bad(what: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(format!("snapshot state: {what}"))
}

pub(crate) struct ArchiveState {
    store: Arc<dyn PageStore>,
    cache: S3FifoPageCache,
    root: PageRef,
    next_id: u64,
    shards: Vec<(u8, u8)>,
    codes: Mutex<HashSet<H256>>,
}

impl ArchiveState {
    /// `db` must have passed the allocator audit, so that every page has one owner.
    pub(super) fn new(db: &Database, store: Arc<dyn PageStore>) -> Result<Self, StoreError> {
        let snapshot = db.begin_read(At::Head).map_err(bad)?;
        let (_, _, root, _, next_id, overlays, _) = snapshot.ring_snapshot_info();
        if !overlays.is_empty() {
            return Err(bad("unexpected in-memory blocks"));
        }
        Ok(Self {
            store,
            cache: S3FifoPageCache::new(256 * 1024 * 1024),
            root,
            next_id,
            shards: (0..=255).map(|byte| (byte, byte)).collect(),
            codes: Mutex::default(),
        })
    }

    /// Code hashes of the accounts handed out so far.
    pub(super) fn into_codes(self) -> HashSet<H256> {
        self.codes
            .into_inner()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// Code hashes of all accounts in the state file `db`, read in parallel.
    pub(crate) fn all_codes(
        db: &Database,
        store: Arc<dyn PageStore>,
    ) -> Result<HashSet<H256>, StoreError> {
        let state = Self::new(db, store)?;
        (0..=u16::MAX).into_par_iter().try_for_each(|range| {
            let mut low = H256::zero();
            low.0[..2].copy_from_slice(&range.to_be_bytes());
            let mut next = Some(low);
            while let Some(low) = next {
                next = state.accounts(low)?.1;
            }
            Ok::<_, StoreError>(())
        })?;
        Ok(state.into_codes())
    }

    /// Accounts from `low` up to the end of its two-byte range, and where to continue if there
    /// are more than fit into one batch. Anyone can create accounts with similar hashes, so a
    /// crowded range is no sign of a bad snapshot.
    #[allow(clippy::type_complexity)]
    fn accounts(&self, low: H256) -> Result<(Vec<(H256, AccountState)>, Option<H256>), StoreError> {
        let mut high = [0xff; 32];
        high[..2].copy_from_slice(&low.0[..2]);
        let key = |hash: [u8; 32]| DbKey::flat_account(AccountHash(DbHash(hash)));
        let mut accounts: Vec<(H256, AccountState)> = Vec::new();
        let (mut failure, mut next) = (None, None);
        scan_accounts_in_range(
            self.root,
            self.next_id,
            key(low.0),
            key(high),
            self.store.as_ref(),
            &self.cache,
            None,
            |key, value| {
                if failure.is_some() || next.is_some() {
                    return;
                }
                let row = FlatAccountRow::decode_for_format(value, true);
                let (Some(hash), Ok((row, _))) = (key.path.prefix_h256(), row) else {
                    failure = Some(bad("undecodable account"));
                    return;
                };
                let hash = H256(hash.0);
                if accounts
                    .last()
                    .map_or(hash < low, |(last, _)| hash <= *last)
                {
                    failure = Some(bad("accounts are repeated or out of order"));
                } else if accounts.len() == ACCOUNTS_PER_BATCH {
                    next = Some(hash);
                } else {
                    accounts.push((
                        hash,
                        AccountState {
                            nonce: row.account.nonce,
                            balance: U256::from_big_endian(&row.account.balance.0),
                            storage_root: H256(row.account.storage_root.0),
                            code_hash: H256(row.account.code_hash.0),
                        },
                    ));
                }
            },
        )
        .map_err(bad)?;
        if let Some(failure) = failure {
            return Err(failure);
        }
        let mut codes = self.codes.lock().map_err(|_| StoreError::LockError)?;
        codes.extend(accounts.iter().map(|(_, account)| account.code_hash));
        if codes.len() > MAX_CODES {
            return Err(bad("too many distinct contracts"));
        }
        Ok((accounts, next))
    }
}

/// All accounts whose hash starts with one of `ranges`, in order.
struct Accounts<'a> {
    state: &'a ArchiveState,
    ranges: std::ops::RangeInclusive<u16>,
    next: Option<H256>,
    ready: std::vec::IntoIter<(H256, AccountState)>,
}

impl Iterator for Accounts<'_> {
    type Item = Result<(H256, AccountState), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(account) = self.ready.next() {
                return Some(Ok(account));
            }
            let low = match self.next.take() {
                Some(low) => low,
                None => {
                    let mut low = H256::zero();
                    low.0[..2].copy_from_slice(&self.ranges.next()?.to_be_bytes());
                    low
                }
            };
            match self.state.accounts(low) {
                Ok((accounts, next)) => {
                    self.ready = accounts.into_iter();
                    self.next = next;
                }
                Err(err) => {
                    self.ranges.by_ref().for_each(drop);
                    return Some(Err(err));
                }
            }
        }
    }
}

impl ShardedFlatStateSource for ArchiveState {
    fn shard_ranges(&self) -> &[(u8, u8)] {
        &self.shards
    }

    fn open_shard<'a>(
        &'a self,
        _shard: usize,
        low: u8,
        high: u8,
    ) -> Result<
        (
            BulkAccountIter<'a>,
            Box<dyn ShardedFlatStateSlotOpener<'a> + 'a>,
        ),
        StoreError,
    > {
        let accounts = Accounts {
            state: self,
            ranges: u16::from_be_bytes([low, 0])..=u16::from_be_bytes([high, 0xff]),
            next: None,
            ready: Vec::new().into_iter(),
        };
        Ok((Box::new(accounts), Box::new(SlotOpener(self))))
    }
}

struct SlotOpener<'a>(&'a ArchiveState);

impl<'a> ShardedFlatStateSlotOpener<'a> for SlotOpener<'a> {
    fn open_slots(&mut self, account: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        Ok(Box::new(Slots {
            state: self.0,
            account: AccountHash(DbHash(account.0)),
            order: Order::default(),
            next: Some(0),
            width: u64::MAX,
            ready: VecDeque::new(),
        }))
    }
}

/// What the rows of one contract have shown so far. The file's own order is not trusted.
#[derive(Clone, Copy, Default)]
struct Order {
    /// The account's current storage generation. Rows of others belong to a destroyed contract.
    generation: Option<u64>,
    /// The last slot seen, handed out or not.
    last: Option<H256>,
}

impl Order {
    fn account(&mut self, is_own: bool, row: &FlatAccountRow) -> Result<(), StoreError> {
        if !is_own || self.generation.is_some() {
            return Err(bad("an account is repeated or out of order"));
        }
        self.generation = Some(row.storage_generation);
        Ok(())
    }

    /// The slot, if it belongs to the current generation.
    fn slot(
        &mut self,
        hash: Option<DbHash>,
        row: &FlatStorageRow,
    ) -> Result<Option<(H256, U256)>, StoreError> {
        let hash = H256(hash.ok_or_else(|| bad("undecodable slot"))?.0);
        let generation = self
            .generation
            .ok_or_else(|| bad("slots before their account"))?;
        if self.last.is_some_and(|last| hash <= last) {
            return Err(bad("slots are repeated or out of order"));
        }
        self.last = Some(hash);
        if row.storage_generation != generation {
            return Ok(None);
        }
        let value = U256::from_big_endian(&row.value.0);
        if value.is_zero() {
            return Err(bad("a slot holds zero"));
        }
        Ok(Some((hash, value)))
    }
}

/// Slots of one contract in order. Ranges are over the first eight bytes of the slot hash.
struct Slots<'a> {
    state: &'a ArchiveState,
    account: AccountHash,
    order: Order,
    next: Option<u64>,
    width: u64,
    ready: VecDeque<(H256, U256)>,
}

impl Slots<'_> {
    fn fill(&mut self, start: u64) -> Result<(), StoreError> {
        let slot = |prefix: u64, fill: u8| {
            let mut hash = [fill; 32];
            hash[..8].copy_from_slice(&prefix.to_be_bytes());
            SlotHash(DbHash(hash))
        };
        loop {
            let end = start.saturating_add(self.width);
            // The account's own row sorts just before its slots and holds the generation.
            let low = if self.order.generation.is_none() {
                DbKey::flat_account(self.account)
            } else {
                DbKey::flat_storage(self.account, slot(start, 0))
            };
            let (mut order, mut failure) = (self.order, None);
            let ready = &mut self.ready;
            let complete = scan_range_leaf_views_bounded_with_jump(
                self.state.root,
                self.state.next_id,
                low,
                DbKey::flat_storage(self.account, slot(end, 0xff)),
                self.state.store.as_ref(),
                &self.state.cache,
                None,
                MAX_LEAVES,
                None,
                |leaf| {
                    let from = leaf.lower_bound(&low);
                    let to = leaf.upper_bound_from(
                        from,
                        &DbKey::flat_storage(self.account, slot(end, 0xff)),
                    );
                    for index in from..to {
                        let key = leaf.key_at(index);
                        leaf.with_value_at(index, |value| match key.tag {
                            KeyTag::FlatAccount => {
                                let row = FlatAccountRow::decode_for_format(value, true);
                                let checked = row
                                    .map_err(bad)
                                    .and_then(|(row, _)| order.account(key == low, &row));
                                failure = failure.take().or(checked.err());
                            }
                            KeyTag::FlatStorage => {
                                let row = FlatStorageRow::decode(value).map_err(bad);
                                match row.and_then(|row| order.slot(key.path.suffix_h256(), &row)) {
                                    Ok(slot) => ready.extend(slot),
                                    Err(err) => failure = failure.take().or(Some(err)),
                                }
                            }
                            // Merkle data. The loader computes its own.
                            _ => {}
                        });
                    }
                },
            )
            .map_err(bad)?;
            if let Some(failure) = failure {
                return Err(failure);
            }
            if complete {
                if order.generation.is_none() {
                    return Err(bad("slots requested for a missing account"));
                }
                self.order = order;
                self.next = end.checked_add(1);
                // It can have shrunk to a single prefix.
                self.width = self.width.max(1).saturating_mul(4);
                return Ok(());
            }
            self.ready.clear();
            if self.width == 0 {
                return Err(bad("too many slots in one range"));
            }
            self.width /= 16;
        }
    }
}

impl Iterator for Slots<'_> {
    type Item = Result<(H256, U256), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(slot) = self.ready.pop_front() {
                return Some(Ok(slot));
            }
            let start = self.next?;
            if let Err(err) = self.fill(start) {
                self.next = None;
                return Some(Err(err));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::Genesis;
    use ethrex_storage::{EngineType, Store};
    use ethrexdb::{BulkConfig, Config, PosixFileStore};
    use std::path::Path;

    fn crowded(last: u8) -> H256 {
        let mut hash = H256::repeat_byte(0x40);
        hash.0[31] = last;
        hash
    }

    /// Accounts of several kinds, among them a contract whose slots fill many ranges.
    fn leaves() -> Vec<(H256, u64, u64)> {
        let hash = |byte| H256::repeat_byte(byte);
        vec![
            (hash(0x00), 1, 0),
            // More neighbours than one batch holds.
            (crowded(1), 5, 0),
            (crowded(2), 6, 3),
            (crowded(3), 7, 0),
            (crowded(4), 8, 0),
            (crowded(5), 9, 0),
            (hash(0x41), 2, 60_000),
            (hash(0x42), 3, 5),
            (hash(0xff), 4, 0),
        ]
    }

    /// Slot hashes with a dense cluster, so that range sizes have to adapt.
    fn slot(index: u64) -> H256 {
        let mut hash = [0; 32];
        let spread = if index < 30_000 {
            0x7000_0000_0000_0000 + index
        } else {
            index << 44
        };
        hash[..8].copy_from_slice(&spread.to_be_bytes());
        hash[31] = 1;
        H256(hash)
    }

    fn slots(count: u64) -> Vec<(H256, U256)> {
        let mut slots: Vec<_> = (0..count).map(|n| (slot(n), U256::from(n + 1))).collect();
        slots.sort_unstable();
        slots
    }

    fn build(path: &Path) -> anyhow::Result<H256> {
        let accounts = leaves().into_iter().map(|(hash, nonce, _)| {
            Ok::<_, ethrexdb::BulkError>((
                AccountHash(DbHash(hash.0)),
                ethrexdb::AccountState {
                    nonce,
                    balance: ethrexdb::U256::ZERO,
                    storage_root: ethrexdb::EMPTY_TRIE_HASH,
                    // Any distinct value.
                    code_hash: DbHash(hash.0),
                },
            ))
        });
        let (_db, _, root) = ethrexdb::EthrexStateStore::bulk_load_v6_streaming_bounded_path(
            path,
            Config::default(),
            7,
            DbHash([7; 32]),
            None,
            BulkConfig::default(),
            accounts,
            |account| {
                let count = leaves()
                    .into_iter()
                    .find(|(hash, ..)| hash.0 == account.0.0);
                let slots = slots(count.map_or(0, |(_, _, count)| count));
                Ok(slots.into_iter().map(|(hash, value)| {
                    Ok((
                        SlotHash(DbHash(hash.0)),
                        ethrexdb::U256(value.to_big_endian()),
                    ))
                }))
            },
        )?;
        Ok(H256(root.0))
    }

    fn archive(path: &Path) -> anyhow::Result<ArchiveState> {
        let db = crate::open(path)?;
        db.audit_allocator()?;
        let file = Arc::new(PosixFileStore::open_read_only(path)?);
        Ok(ArchiveState::new(&db, file)?)
    }

    /// Hands out the archive's accounts, with their true storage roots, but one wrong slot.
    struct OneWrongSlot(ArchiveState);
    struct WrongOpener<'a>(SlotOpener<'a>);

    impl ShardedFlatStateSource for OneWrongSlot {
        fn shard_ranges(&self) -> &[(u8, u8)] {
            self.0.shard_ranges()
        }

        fn open_shard<'a>(
            &'a self,
            shard: usize,
            low: u8,
            high: u8,
        ) -> Result<
            (
                BulkAccountIter<'a>,
                Box<dyn ShardedFlatStateSlotOpener<'a> + 'a>,
            ),
            StoreError,
        > {
            let (accounts, _) = self.0.open_shard(shard, low, high)?;
            Ok((accounts, Box::new(WrongOpener(SlotOpener(&self.0)))))
        }
    }

    impl<'a> ShardedFlatStateSlotOpener<'a> for WrongOpener<'a> {
        fn open_slots(&mut self, account: H256) -> Result<BulkSlotIter<'a>, StoreError> {
            let slots = self.0.open_slots(account)?;
            Ok(Box::new(slots.map(|item| {
                item.map(|(hash, value)| {
                    let wrong = hash == slot(45_000);
                    (hash, if wrong { value + 1 } else { value })
                })
            })))
        }
    }

    async fn load(source: &dyn ShardedFlatStateSource, root: H256) -> Result<H256, StoreError> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut store = Store::new(tmp.path(), EngineType::EthrexDbPureRust)?;
        store.add_initial_state(Genesis::default()).await?;
        let hash = H256::repeat_byte(7);
        let result = store.bulk_load_inline_merkle_v2_sharded_staged_pivot(
            7,
            hash,
            Some(root),
            true,
            source,
        );
        store.shutdown().await?;
        result
    }

    #[test]
    fn rows_have_to_be_canonical() {
        let hash = |byte| Some(DbHash([byte; 32]));
        let row = |storage_generation, value| FlatStorageRow {
            storage_generation,
            value: ethrexdb::U256([value; 32]),
        };
        let started = || Order {
            generation: Some(5),
            last: None,
        };
        let mut order = started();
        assert!(order.slot(hash(1), &row(5, 1)).unwrap().is_some());
        // Left by a destroyed contract, where nothing is said about the value.
        assert!(order.slot(hash(2), &row(4, 0)).unwrap().is_none());
        assert!(order.slot(hash(3), &row(5, 1)).unwrap().is_some());
        for (last, next, value, reason) in [
            (2, 2, 1, "out of order"),
            (2, 1, 1, "out of order"),
            (2, 3, 0, "holds zero"),
        ] {
            let mut order = started();
            order.slot(hash(last), &row(5, 1)).unwrap();
            let err = order.slot(hash(next), &row(5, value)).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
        let err = Order::default().slot(hash(1), &row(5, 1)).unwrap_err();
        assert!(err.to_string().contains("before their account"), "{err}");
        assert!(started().slot(None, &row(5, 1)).is_err());
        let account = FlatAccountRow {
            storage_generation: 5,
            account: ethrexdb::AccountState {
                nonce: 1,
                balance: ethrexdb::U256::ZERO,
                storage_root: ethrexdb::EMPTY_TRIE_HASH,
                code_hash: ethrexdb::EMPTY_KECCAK_HASH,
            },
        };
        assert!(Order::default().account(true, &account).is_ok());
        assert!(Order::default().account(false, &account).is_err());
        assert!(started().account(true, &account).is_err());
    }

    /// Only an attacker can put this many slots behind one 8-byte prefix. Ranges shrink to that
    /// prefix there, and have to grow again to ever reach the last slot.
    #[test]
    fn ranges_recover_from_a_single_prefix() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state.dat");
        let owner = AccountHash(DbHash([5; 32]));
        let mut hashes = Vec::new();
        for prefix in 0..16u64 {
            for index in 0..2_000u32 {
                let mut hash = [0; 32];
                hash[..8].copy_from_slice(&prefix.to_be_bytes());
                hash[28..].copy_from_slice(&index.to_be_bytes());
                hashes.push(H256(hash));
            }
        }
        hashes.push(H256([0xff; 32]));
        let account = ethrexdb::AccountState {
            nonce: 1,
            balance: ethrexdb::U256::ZERO,
            storage_root: ethrexdb::EMPTY_TRIE_HASH,
            code_hash: ethrexdb::EMPTY_KECCAK_HASH,
        };
        ethrexdb::EthrexStateStore::bulk_load_v6_streaming_bounded_path(
            &path,
            Config::default(),
            7,
            DbHash([7; 32]),
            None,
            BulkConfig::default(),
            [Ok::<_, ethrexdb::BulkError>((owner, account))],
            |_| {
                Ok(hashes
                    .iter()
                    .map(|hash| Ok((SlotHash(DbHash(hash.0)), ethrexdb::U256([1; 32])))))
            },
        )?;
        let state = archive(&path)?;
        let mut slots = Slots {
            state: &state,
            account: owner,
            order: Order::default(),
            next: Some(0),
            width: u64::MAX,
            ready: VecDeque::new(),
        };
        let mut found = Vec::new();
        let mut fills = 0;
        while let Some(start) = slots.next {
            fills += 1;
            assert!(
                fills < 1_000,
                "stuck at {start:#x} with width {}",
                slots.width
            );
            slots.fill(start)?;
            found.extend(slots.ready.drain(..).map(|(hash, _)| hash));
        }
        assert!(found == hashes);
        Ok(())
    }

    #[test]
    fn slots_come_back_complete_and_in_order() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state.dat");
        build(&path)?;
        let state = archive(&path)?;
        let mut found = Vec::new();
        for shard in 0..256 {
            let (low, high) = state.shard_ranges()[shard];
            let (accounts, mut opener) = state.open_shard(shard, low, high)?;
            for account in accounts {
                let (hash, account) = account?;
                // Contracts are read more than once.
                for _ in 0..2 {
                    let read = opener.open_slots(hash)?.collect::<Result<Vec<_>, _>>()?;
                    let expected = leaves()
                        .iter()
                        .find(|(h, ..)| *h == hash)
                        .map(|l| slots(l.2));
                    assert_eq!(Some(read), expected);
                }
                found.push((hash, account.nonce));
            }
        }
        let expected: Vec<_> = leaves()
            .iter()
            .map(|(hash, nonce, _)| (*hash, *nonce))
            .collect();
        assert_eq!(found, expected);
        assert!(
            SlotOpener(&state)
                .open_slots(H256::repeat_byte(9))?
                .next()
                .is_some_and(|s| s.is_err())
        );
        let codes: HashSet<_> = leaves().iter().map(|(hash, ..)| *hash).collect();
        assert_eq!(state.into_codes(), codes);
        let file = Arc::new(PosixFileStore::open_read_only(&path)?);
        assert_eq!(ArchiveState::all_codes(&crate::open(&path)?, file)?, codes);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_exact_leaves_give_the_trusted_root() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state.dat");
        let root = build(&path)?;
        assert_eq!(load(&archive(&path)?, root).await?, root);
        assert!(matches!(
            load(&archive(&path)?, H256::repeat_byte(1)).await,
            Err(StoreError::StateRootMismatch(_))
        ));
        // Correct storage roots in the account rows must not vouch for the slots.
        assert!(matches!(
            load(&OneWrongSlot(archive(&path)?), root).await,
            Err(StoreError::StateRootMismatch(_))
        ));
        Ok(())
    }
}
