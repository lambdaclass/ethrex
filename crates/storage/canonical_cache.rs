//! What the forkchoice writes to the database, kept in memory: the canonical hashes of
//! recent heights, the safe and finalized block numbers, and the head of the last
//! forkchoice update this process committed.
//!
//! The database stays the source of truth. Every write to the canonical table is reported
//! here after it commits ([`CanonicalChainCache::committed`]), so an entry kept here is the
//! table's entry. A hash read from the table on a miss is kept only if no write committed
//! since the read began ([`CanonicalChainCache::epoch`], [`CanonicalChainCache::fill`]): a
//! read that saw the table before a write must not put back what the write replaced.

use std::{
    ops::RangeInclusive,
    sync::{
        Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use ethrex_common::types::{BlockHash, BlockNumber};

/// Heights whose canonical hashes are kept: the table holds a height at its number modulo
/// this, so it keeps the last this many heights asked for or written.
pub(crate) const CANONICAL_HASH_SLOTS: usize = 4096;

/// A slot holding no height.
const EMPTY_SLOT: BlockNumber = BlockNumber::MAX;

/// A safe or finalized block number not read from the database yet.
const NUMBER_UNKNOWN: u64 = u64::MAX;
/// A safe or finalized block number the database holds none of.
const NUMBER_NONE: u64 = u64::MAX - 1;

/// See the module docs.
#[derive(Debug)]
pub(crate) struct CanonicalChainCache {
    /// `(number, hash)` for the heights kept, a height in slot `number % CANONICAL_HASH_SLOTS`.
    hashes: Box<[RwLock<(BlockNumber, BlockHash)>]>,
    /// Advanced twice per write (`2k -> 2k+1` before mutating slots, `2k+1 -> 2k+2` after all
    /// slot updates complete), forming a seqlock so readers never observe a new even epoch
    /// together with pre-update slot entries.
    epoch: AtomicU64,
    /// Serializes `committed` / `invalidate` seqlock transitions so concurrent writers cannot
    /// interleave odd/even epoch increments.
    update_lock: Mutex<()>,
    /// The head written by the last forkchoice update this process committed, with the
    /// epoch that commit advanced to. Stale once the epoch moves past it.
    committed_head: Mutex<Option<(BlockNumber, BlockHash, u64)>>,
    /// The safe block number, `NUMBER_UNKNOWN` until read or written.
    safe: AtomicU64,
    /// The finalized block number, `NUMBER_UNKNOWN` until read or written.
    finalized: AtomicU64,
}

impl Default for CanonicalChainCache {
    fn default() -> Self {
        Self {
            hashes: (0..CANONICAL_HASH_SLOTS)
                .map(|_| RwLock::new((EMPTY_SLOT, BlockHash::zero())))
                .collect(),
            epoch: AtomicU64::new(0),
            update_lock: Mutex::new(()),
            committed_head: Mutex::new(None),
            safe: AtomicU64::new(NUMBER_UNKNOWN),
            finalized: AtomicU64::new(NUMBER_UNKNOWN),
        }
    }
}

/// A forkchoice pointer kept in memory: `None` until read from the database or written,
/// `Some(None)` when the database holds none.
pub(crate) type KnownNumber = Option<Option<BlockNumber>>;

impl CanonicalChainCache {
    fn slot(&self, number: BlockNumber) -> &RwLock<(BlockNumber, BlockHash)> {
        &self.hashes[(number % CANONICAL_HASH_SLOTS as u64) as usize]
    }

    /// The canonical hash of `number`, if kept and not torn by a concurrent cache update.
    pub(crate) fn get(&self, number: BlockNumber) -> Option<BlockHash> {
        let before = self.epoch.load(Ordering::Acquire);
        if !before.is_multiple_of(2) {
            return None;
        }
        let value = {
            let slot = self
                .slot(number)
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (slot.0 == number).then_some(slot.1)
        };
        if self.epoch.load(Ordering::Acquire) != before {
            return None;
        }
        value
    }

    /// The epoch to take before reading the canonical table on a miss, to hand to
    /// [`Self::fill`] with what the read found.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Returns a settled (even) canonical epoch, spinning briefly only while a concurrent
    /// [`Self::committed`] or [`Self::invalidate`] is updating the in-memory hash slots.
    pub(crate) fn settled_epoch(&self) -> u64 {
        loop {
            let epoch = self.epoch.load(Ordering::SeqCst);
            if epoch.is_multiple_of(2) {
                return epoch;
            }
            std::hint::spin_loop();
        }
    }

    /// Keeps `hash`, read from the canonical table as `number`'s after `epoch` was taken,
    /// unless a write to the table committed (or was in progress) since: the read may have seen
    /// the table before that write, whose own entries are put here after it.
    pub(crate) fn fill(&self, epoch: u64, number: BlockNumber, hash: BlockHash) {
        if !epoch.is_multiple_of(2) {
            return;
        }
        let mut slot = self
            .slot(number)
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Checked under the slot's lock: a write that advances the epoch after this check
        // puts its entry in this slot after this one.
        if self.epoch.load(Ordering::SeqCst) == epoch {
            *slot = (number, hash);
        }
    }

    /// Begins a canonical table commit by acquiring `update_lock` and advancing `epoch` to an
    /// odd value BEFORE the database write transaction commits. This ensures concurrent readers
    /// never observe the committed database state alongside stale cached hashes or an old even
    /// epoch. Call [`CanonicalCommitGuard::finish`] after `txn.commit()` succeeds; dropping the
    /// guard without calling `finish` invalidates the cache and restores an even epoch.
    pub(crate) fn begin_commit(&self) -> CanonicalCommitGuard<'_> {
        let lock = self
            .update_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        CanonicalCommitGuard {
            cache: self,
            _lock: lock,
            finished: false,
        }
    }

    /// Records a write to the canonical table that just committed: `inserted` are the
    /// `(number, hash)` pairs it wrote and `removed` the heights it deleted. Returns the
    /// settled even epoch it advanced to.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn committed(
        &self,
        inserted: impl IntoIterator<Item = (BlockNumber, BlockHash)>,
        removed: RangeInclusive<BlockNumber>,
    ) -> u64 {
        self.begin_commit().finish(inserted, removed)
    }

    /// Forgets the heights `numbers` after a write to the canonical table that may or may
    /// not have committed, so they are read from the table again.
    pub(crate) fn invalidate(&self, numbers: impl IntoIterator<Item = BlockNumber>) {
        let _guard = self
            .update_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        for number in numbers {
            self.remove(number..=number);
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn remove(&self, numbers: RangeInclusive<BlockNumber>) {
        if numbers.is_empty() {
            return;
        }
        let span = numbers.end().saturating_sub(*numbers.start());
        if span >= CANONICAL_HASH_SLOTS as u64 - 1 {
            // Every slot may hold one of them.
            for slot in self.hashes.iter() {
                let mut slot = slot
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if numbers.contains(&slot.0) {
                    *slot = (EMPTY_SLOT, BlockHash::zero());
                }
            }
            return;
        }
        for number in numbers {
            let mut slot = self
                .slot(number)
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.0 == number {
                *slot = (EMPTY_SLOT, BlockHash::zero());
            }
        }
    }

    /// Records the head a forkchoice update wrote, once its commit advanced the epoch to
    /// `epoch`.
    pub(crate) fn set_committed_head(&self, number: BlockNumber, hash: BlockHash, epoch: u64) {
        *self
            .committed_head
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((number, hash, epoch));
    }

    /// Whether `(number, hash)` is the head the last forkchoice update this process
    /// committed wrote, with no write to the canonical table since.
    pub(crate) fn is_committed_head(&self, number: BlockNumber, hash: BlockHash) -> bool {
        let committed = *self
            .committed_head
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        committed.is_some_and(|(committed_number, committed_hash, epoch)| {
            committed_number == number && committed_hash == hash && self.epoch() == epoch
        })
    }

    /// The head number the last forkchoice update this process committed wrote, while no
    /// write to the canonical table followed it. The stored latest block number is then
    /// that number: every write of it also writes the canonical table, or forgets what is
    /// kept here (see [`Self::invalidate`]).
    pub(crate) fn committed_head_number(&self) -> Option<BlockNumber> {
        let committed = *self
            .committed_head
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        committed.and_then(|(number, _, epoch)| (self.epoch() == epoch).then_some(number))
    }

    /// Forgets the committed head and the safe and finalized numbers, as a store that has
    /// not read or written them yet holds them.
    #[cfg(test)]
    pub(crate) fn forget_forkchoice(&self) {
        let _guard = self
            .update_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.safe.store(NUMBER_UNKNOWN, Ordering::SeqCst);
        self.finalized.store(NUMBER_UNKNOWN, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// The safe block number, if known.
    pub(crate) fn safe(&self) -> KnownNumber {
        decode_number(self.safe.load(Ordering::SeqCst))
    }

    /// The finalized block number, if known.
    pub(crate) fn finalized(&self) -> KnownNumber {
        decode_number(self.finalized.load(Ordering::SeqCst))
    }

    /// Keeps `safe`, read from the database, unless a write set the number first.
    pub(crate) fn fill_safe(&self, safe: Option<BlockNumber>) {
        fill_number(&self.safe, safe);
    }

    /// Keeps `finalized`, read from the database, unless a write set the number first.
    pub(crate) fn fill_finalized(&self, finalized: Option<BlockNumber>) {
        fill_number(&self.finalized, finalized);
    }

    /// Records the safe and finalized numbers a forkchoice update just committed; `None`
    /// leaves a number as it was, as the update leaves it in the database.
    pub(crate) fn set_forkchoice_numbers(
        &self,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) {
        if let Some(safe) = safe {
            self.safe.store(encode_number(Some(safe)), Ordering::SeqCst);
        }
        if let Some(finalized) = finalized {
            self.finalized
                .store(encode_number(Some(finalized)), Ordering::SeqCst);
        }
    }
}

/// A read from the database is kept only over `NUMBER_UNKNOWN`: a write that committed
/// after the read began stored its number first, and must not be undone.
fn fill_number(cell: &AtomicU64, number: Option<BlockNumber>) {
    let _ = cell.compare_exchange(
        NUMBER_UNKNOWN,
        encode_number(number),
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
}

fn encode_number(number: Option<BlockNumber>) -> u64 {
    match number {
        // Numbers this high are not block numbers; they are kept as unknown.
        Some(number) if number >= NUMBER_NONE => NUMBER_UNKNOWN,
        Some(number) => number,
        None => NUMBER_NONE,
    }
}

fn decode_number(raw: u64) -> KnownNumber {
    match raw {
        NUMBER_UNKNOWN => None,
        NUMBER_NONE => Some(None),
        number => Some(Some(number)),
    }
}

/// RAII seqlock guard holding [`CanonicalChainCache::update_lock`] with an odd epoch across a
/// canonical database write transaction so readers never observe committed DB rows alongside
/// pre-update cached hashes or an old even epoch.
pub(crate) struct CanonicalCommitGuard<'a> {
    cache: &'a CanonicalChainCache,
    _lock: std::sync::MutexGuard<'a, ()>,
    finished: bool,
}

impl CanonicalCommitGuard<'_> {
    pub(crate) fn finish(
        self,
        inserted: impl IntoIterator<Item = (BlockNumber, BlockHash)>,
        removed: RangeInclusive<BlockNumber>,
    ) -> u64 {
        self.finish_with_labels(inserted, removed, None, None)
    }

    /// Updates cached canonical hashes AND any newly written `safe` / `finalized` labels while
    /// `epoch` is still odd, then advances `epoch` to the next settled even value.
    pub(crate) fn finish_with_labels(
        mut self,
        inserted: impl IntoIterator<Item = (BlockNumber, BlockHash)>,
        removed: RangeInclusive<BlockNumber>,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> u64 {
        self.cache.remove(removed);
        for (number, hash) in inserted {
            *self
                .cache
                .slot(number)
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = (number, hash);
        }
        self.cache.set_forkchoice_numbers(safe, finalized);
        self.finished = true;
        self.cache
            .epoch
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }

    pub(crate) fn abort_invalidating(mut self, numbers: impl IntoIterator<Item = BlockNumber>) {
        for number in numbers {
            self.cache.remove(number..=number);
        }
        self.finished = true;
        self.cache.epoch.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for CanonicalCommitGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            for slot in self.cache.hashes.iter() {
                *slot
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    (EMPTY_SLOT, BlockHash::zero());
            }
            self.cache.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> BlockHash {
        BlockHash::repeat_byte(byte)
    }

    /// No heights, for a commit that deletes none.
    fn no_heights() -> RangeInclusive<BlockNumber> {
        RangeInclusive::new(1, 0)
    }

    /// A hash read on a miss SHALL be kept while no write commits, and SHALL NOT be kept
    /// when a write committed after the read began.
    #[test]
    fn a_read_is_kept_only_if_no_write_committed_since_it_began() {
        let cache = CanonicalChainCache::default();
        let epoch = cache.epoch();
        cache.fill(epoch, 7, hash(1));
        assert_eq!(cache.get(7), Some(hash(1)));

        let stale = cache.epoch();
        cache.committed([(7, hash(2))], no_heights());
        cache.fill(stale, 7, hash(1));
        assert_eq!(cache.get(7), Some(hash(2)));

        let stale = cache.epoch();
        cache.committed([], 7..=7);
        cache.fill(stale, 7, hash(1));
        assert_eq!(cache.get(7), None);
    }

    /// A commit SHALL replace the heights it writes and forget the heights it deletes,
    /// leaving the others, and two heights sharing a slot SHALL never be confused.
    #[test]
    fn a_commit_replaces_written_heights_and_forgets_deleted_ones() {
        let cache = CanonicalChainCache::default();
        cache.committed(
            (1..=10).map(|number| (number, hash(number as u8))),
            no_heights(),
        );
        cache.committed([(5, hash(0x55))], 6..=10);
        assert_eq!(cache.get(4), Some(hash(4)));
        assert_eq!(cache.get(5), Some(hash(0x55)));
        for number in 6..=10 {
            assert_eq!(cache.get(number), None);
        }

        let aliased = 5 + CANONICAL_HASH_SLOTS as u64;
        assert_eq!(cache.get(aliased), None);
        cache.committed([(aliased, hash(0xaa))], no_heights());
        assert_eq!(cache.get(aliased), Some(hash(0xaa)));
        assert_eq!(cache.get(5), None);
    }

    /// Deleting a span longer than the table SHALL forget every height in it.
    #[test]
    fn a_long_deletion_forgets_every_height_in_it() {
        let cache = CanonicalChainCache::default();
        let numbers = [3, 4096, 9000, 20_000];
        cache.committed(numbers.map(|number| (number, hash(1))), no_heights());
        cache.committed([], 4..=10_000);
        assert_eq!(cache.get(3), Some(hash(1)));
        assert_eq!(cache.get(4096), None);
        assert_eq!(cache.get(9000), None);
        assert_eq!(cache.get(20_000), Some(hash(1)));
    }

    /// The committed head SHALL be recognized until any write to the canonical table
    /// commits after it.
    #[test]
    fn the_committed_head_is_stale_after_any_later_write() {
        let cache = CanonicalChainCache::default();
        assert!(!cache.is_committed_head(9, hash(9)));
        assert_eq!(cache.committed_head_number(), None);
        let epoch = cache.committed([(9, hash(9))], no_heights());
        cache.set_committed_head(9, hash(9), epoch);
        assert!(cache.is_committed_head(9, hash(9)));
        assert!(!cache.is_committed_head(9, hash(8)));
        assert_eq!(cache.committed_head_number(), Some(9));
        cache.invalidate([3]);
        assert!(!cache.is_committed_head(9, hash(9)));
        assert_eq!(cache.committed_head_number(), None);
    }

    /// A safe or finalized number read from the database SHALL NOT replace one a write
    /// stored first, and a write SHALL replace either.
    #[test]
    fn a_written_number_wins_over_a_read_one() {
        let cache = CanonicalChainCache::default();
        assert_eq!(cache.safe(), None);
        cache.fill_safe(None);
        assert_eq!(cache.safe(), Some(None));
        cache.set_forkchoice_numbers(Some(4), None);
        cache.fill_safe(Some(2));
        assert_eq!(cache.safe(), Some(Some(4)));
        assert_eq!(cache.finalized(), None);

        cache.set_forkchoice_numbers(None, Some(3));
        cache.fill_finalized(Some(1));
        assert_eq!(cache.finalized(), Some(Some(3)));
        assert_eq!(cache.safe(), Some(Some(4)));
    }
}
