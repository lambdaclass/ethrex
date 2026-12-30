use ethrex_common::Address;
use std::collections::{BTreeMap, btree_map::Entry};

/// A numbered message from an L2 peer, already authenticated.
pub trait SignedItem {
    fn number(&self) -> u64;
    /// The bytes it is accounted for, close to what the peer sent.
    fn size(&self) -> usize;
}

#[derive(Debug, Clone, Copy)]
pub struct QueueLimits {
    /// How far past the local head an item can be.
    pub lookahead: u64,
    pub items: usize,
    pub bytes: usize,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            lookahead: 1024,
            items: 512,
            bytes: 128 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Queued,
    /// Nothing is lost by dropping it: it is a duplicate, it is not after the local head, or it
    /// arrived out of order, in which case the peers sending items in order still have to get to
    /// it.
    Refused,
    /// It follows the last queued item, but doesn't fit. Peers send each item once per
    /// connection, so dropping it leaves a gap this connection won't fill.
    NoRoom,
}

#[derive(Debug)]
struct Queued<T> {
    item: T,
    signer: Address,
    size: usize,
}

/// Authenticated items waiting for the ones before them, within [`QueueLimits`].
///
/// Each one keeps the address that signed it, because the trusted sequencer can change while it
/// waits.
#[derive(Debug)]
pub struct SignedQueue<T> {
    entries: BTreeMap<u64, Queued<T>>,
    bytes: usize,
    limits: QueueLimits,
    times_cleared: u64,
}

impl<T: SignedItem> Default for SignedQueue<T> {
    fn default() -> Self {
        Self::new(QueueLimits::default())
    }
}

impl<T: SignedItem> SignedQueue<T> {
    pub fn new(limits: QueueLimits) -> Self {
        Self {
            entries: BTreeMap::new(),
            bytes: 0,
            limits,
            times_cleared: 0,
        }
    }

    /// Queues `item`, which must come after `head`. The lowest numbers are the ones that can be
    /// applied first, so they replace the highest ones when the queue is full.
    pub fn insert(&mut self, head: u64, item: T, signer: Address) -> Admission {
        let (number, size) = (item.number(), item.size());
        let Some(distance) = number.checked_sub(head).filter(|&distance| distance > 0) else {
            return Admission::Refused;
        };
        if self.entries.contains_key(&number) {
            return Admission::Refused;
        }
        if distance > self.limits.lookahead {
            return self.no_room_for(number);
        }
        while !self.entries.is_empty() && !self.fits(size) {
            if self.last_number() < Some(number) {
                return self.no_room_for(number);
            }
            self.pop_last();
        }
        self.bytes = self.bytes.saturating_add(size);
        self.entries.insert(number, Queued { item, signer, size });
        Admission::Queued
    }

    /// Puts back an item taken with [`Self::remove`], unless there is another one with its number.
    /// It already had room, so it doesn't take the one of another item.
    pub fn restore(&mut self, item: T, signer: Address) {
        let (number, size) = (item.number(), item.size());
        if let Entry::Vacant(entry) = self.entries.entry(number) {
            entry.insert(Queued { item, signer, size });
            self.bytes = self.bytes.saturating_add(size);
        }
    }

    pub fn get(&self, number: u64) -> Option<(&T, Address)> {
        self.entries
            .get(&number)
            .map(|entry| (&entry.item, entry.signer))
    }

    pub fn remove(&mut self, number: u64) -> Option<(T, Address)> {
        let entry = self.entries.remove(&number)?;
        self.bytes = self.bytes.saturating_sub(entry.size);
        Some((entry.item, entry.signer))
    }

    /// Drops the items that can't be applied any more: the ones up to `head`, and the ones not
    /// signed by `trusted`.
    pub fn drop_stale(&mut self, head: u64, trusted: Option<Address>) {
        let bytes = &mut self.bytes;
        self.entries.retain(|&number, entry| {
            let keep = number > head && Some(entry.signer) == trusted;
            if !keep {
                *bytes = bytes.saturating_sub(entry.size);
            }
            keep
        });
    }

    /// Drops every item, for a reason that isn't about them. They may be wanted later.
    pub fn clear(&mut self) {
        if !self.is_empty() {
            self.times_cleared = self.times_cleared.saturating_add(1);
        }
        self.entries.clear();
        self.bytes = 0;
    }

    /// How many times [`Self::clear`] has dropped any item. Peers don't send them again on the
    /// connections that were open by then.
    pub fn times_cleared(&self) -> u64 {
        self.times_cleared
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn fits(&self, size: usize) -> bool {
        self.entries.len() < self.limits.items
            && self.bytes.saturating_add(size) <= self.limits.bytes
    }

    fn last_number(&self) -> Option<u64> {
        self.entries.last_key_value().map(|(&number, _)| number)
    }

    fn pop_last(&mut self) {
        if let Some((_, entry)) = self.entries.pop_last() {
            self.bytes = self.bytes.saturating_sub(entry.size);
        }
    }

    fn no_room_for(&self, number: u64) -> Admission {
        let follows_the_last_one = self
            .last_number()
            .is_some_and(|last| last.checked_add(1) == Some(number));
        if follows_the_last_one {
            Admission::NoRoom
        } else {
            Admission::Refused
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: QueueLimits = QueueLimits {
        lookahead: 10,
        items: 4,
        bytes: 100,
    };
    const HEAD: u64 = 5;

    #[derive(Debug, PartialEq)]
    struct Item(u64, usize);

    impl SignedItem for Item {
        fn number(&self) -> u64 {
            self.0
        }
        fn size(&self) -> usize {
            self.1
        }
    }

    fn signer(byte: u8) -> Address {
        Address::repeat_byte(byte)
    }

    fn insert(queue: &mut SignedQueue<Item>, number: u64, size: usize) -> Admission {
        queue.insert(HEAD, Item(number, size), signer(1))
    }

    fn numbers(queue: &SignedQueue<Item>) -> Vec<u64> {
        queue.entries.keys().copied().collect()
    }

    #[test]
    fn items_past_the_lookahead_are_refused() {
        let mut queue = SignedQueue::new(LIMITS);
        assert_eq!(insert(&mut queue, HEAD + 11, 1), Admission::Refused);
        assert_eq!(insert(&mut queue, u64::MAX, 1), Admission::Refused);
        assert!(queue.is_empty());
        assert_eq!(insert(&mut queue, HEAD + 10, 1), Admission::Queued);
        // Right after the last queued one, so its sender won't send it again.
        assert_eq!(insert(&mut queue, HEAD + 11, 1), Admission::NoRoom);
    }

    #[test]
    fn items_up_to_the_head_and_duplicates_are_refused() {
        let mut queue = SignedQueue::new(LIMITS);
        assert_eq!(insert(&mut queue, 0, 1), Admission::Refused);
        assert_eq!(insert(&mut queue, HEAD, 1), Admission::Refused);
        assert_eq!(insert(&mut queue, HEAD + 1, 1), Admission::Queued);
        assert_eq!(insert(&mut queue, HEAD + 1, 1), Admission::Refused);
        assert_eq!(queue.bytes, 1);
    }

    #[test]
    fn the_number_of_items_is_bounded() {
        let mut queue = SignedQueue::new(LIMITS);
        for number in 6..=9 {
            assert_eq!(insert(&mut queue, number, 1), Admission::Queued);
        }
        assert_eq!(insert(&mut queue, 10, 1), Admission::NoRoom);
        assert_eq!(insert(&mut queue, 12, 1), Admission::Refused);
        assert_eq!(numbers(&queue), [6, 7, 8, 9]);

        queue.remove(6).unwrap();
        assert_eq!(insert(&mut queue, 10, 1), Admission::Queued);
    }

    #[test]
    fn the_size_of_the_items_is_bounded() {
        let mut queue = SignedQueue::new(LIMITS);
        assert_eq!(insert(&mut queue, 6, 60), Admission::Queued);
        assert_eq!(insert(&mut queue, 7, 41), Admission::NoRoom);
        assert_eq!(insert(&mut queue, 7, 40), Admission::Queued);
        assert_eq!(queue.bytes, 100);
        assert_eq!(insert(&mut queue, 8, 1), Admission::NoRoom);
        assert_eq!(numbers(&queue), [6, 7]);
    }

    #[test]
    fn lower_items_replace_higher_ones() {
        let mut queue = SignedQueue::new(LIMITS);
        for number in [8, 9, 14, 15] {
            assert_eq!(insert(&mut queue, number, 25), Admission::Queued);
        }
        assert_eq!(insert(&mut queue, 7, 25), Admission::Queued);
        assert_eq!(numbers(&queue), [7, 8, 9, 14]);
        // Larger than the whole queue, but it is the one that unblocks the rest.
        assert_eq!(insert(&mut queue, 6, 1000), Admission::Queued);
        assert_eq!(numbers(&queue), [6]);
        queue.remove(6).unwrap();
        assert_eq!(queue.bytes, 0);
    }

    #[test]
    fn a_restored_item_does_not_replace_any() {
        let mut queue = SignedQueue::new(LIMITS);
        for number in 6..=9 {
            assert_eq!(insert(&mut queue, number, 25), Admission::Queued);
        }
        let (item, by) = queue.remove(6).unwrap();
        assert_eq!(insert(&mut queue, 10, 25), Admission::Queued);
        queue.restore(item, by);
        assert_eq!(numbers(&queue), [6, 7, 8, 9, 10]);
        assert_eq!(queue.bytes, 125);

        let (item, by) = queue.remove(6).unwrap();
        let other = signer(2);
        assert_eq!(queue.insert(HEAD, Item(6, 1), other), Admission::Queued);
        queue.restore(item, by);
        assert_eq!(queue.get(6), Some((&Item(6, 1), other)));
        assert_eq!(queue.bytes, 76, "without items 6 and 10 of 25 bytes");
    }

    #[test]
    fn stale_items_are_dropped() {
        let mut queue = SignedQueue::new(LIMITS);
        for (number, by) in [(6, 1), (7, 1), (8, 2), (9, 1)] {
            queue.insert(HEAD, Item(number, 10), signer(by));
        }
        queue.drop_stale(6, Some(signer(1)));
        assert_eq!(numbers(&queue), [7, 9]);
        assert_eq!(queue.bytes, 20);

        queue.drop_stale(6, None);
        assert!(queue.is_empty());
        assert_eq!(queue.bytes, 0);
    }

    #[test]
    fn it_is_known_whether_items_were_dropped_by_clearing_the_queue() {
        let mut queue = SignedQueue::new(LIMITS);
        queue.clear();
        assert_eq!(queue.times_cleared(), 0, "it was empty");
        for times in 1..=2 {
            assert_eq!(insert(&mut queue, 6, 10), Admission::Queued);
            assert_eq!(insert(&mut queue, 7, 10), Admission::Queued);
            queue.clear();
            assert!(queue.is_empty());
            assert_eq!(queue.bytes, 0);
            assert_eq!(queue.times_cleared(), times);
        }
        queue.clear();
        assert_eq!(queue.times_cleared(), 2);
    }
}
