//! Open-addressing hash table whose worst case does not depend on how the keys were chosen,
//! kept as an index over dense entries.
//!
//! Keys are prover-chosen (storage slots, addresses, witness hashes), and a fixed public mix
//! can be ground until every key lands in one probe cluster. So the bound comes from the
//! structure: a key is folded to 64 bits and mixed only to pick its home slot (a key that is
//! already a keccak output may take its own first word instead, [`TableKey::home`]); equality is
//! always on the full key; linear probing stops after `MAX_PROBES` slots, and a key that
//! finds neither itself nor a free slot in that window lives in an ordered overflow map.
//! Every operation costs at most `MAX_PROBES` probes plus one O(log n) overflow operation,
//! and the overflow is only consulted when the window is full and the map is non-empty. The
//! overflow is an AVL tree in reused chunks (`crate::avl`): a table emptied for each
//! transaction keeps its overflow's memory, which ZisK's never-freeing allocator would
//! otherwise spend again each time.
//!
//! The entries sit densely in [`Chunks`], in the order they were added, and never move: a slot
//! holds an entry's index ([`Slot`]), and so does an overflow node. ZisK's allocator never
//! frees, so a table that doubles leaves its old slot array behind; with the entries out of the
//! slots that is the slot's width for each dead slot, never an entry. Growth empties the
//! overflow in its own memory and places every entry again, so no doubling keeps a copy of an
//! overflowed entry either.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::marker::PhantomData;
use core::mem::MaybeUninit;

use crate::avl::Avl;
use crate::chunks::{Chunks, Store};
use crate::fixed_bytes::{Address, B256};

/// Slots examined before a key falls through to the overflow map.
pub const MAX_PROBES: usize = 32;

pub(crate) const MIN_SLOTS: usize = 8;

/// A slot stores its entry's index plus one, so the last index has no slot.
const MAX_ENTRIES: usize = u32::MAX as usize;

/// A fixed-size key.
pub trait TableKey: Ord {
    /// Folds the key to 64 bits. It only picks the home slot, so collisions cost probes but
    /// never correctness.
    fn fold(&self) -> u64;

    /// The 64 bits that pick the key's home slot (and, in a `u64` slot, the half a probe
    /// compares first): the fold, mixed. A key whose bits are already uniform, such as a keccak
    /// output, may return them unmixed; the worst case does not depend on the mix (the module's
    /// bound), which a prover can grind as easily as the raw bits.
    #[inline]
    fn home(&self) -> u64 {
        mix(self.fold())
    }
}

impl TableKey for B256 {
    fn fold(&self) -> u64 {
        let (words, _) = self.0.as_chunks::<8>();
        words
            .iter()
            .fold(0, |folded, word| folded ^ u64::from_le_bytes(*word))
    }
}

impl TableKey for Address {
    /// The two words and the 4-byte tail, read as one narrow load rather than byte by byte.
    fn fold(&self) -> u64 {
        let (words, tail) = self.0.as_chunks::<8>();
        let last = tail
            .first_chunk::<4>()
            .map_or(0, |bytes| u64::from(u32::from_le_bytes(*bytes)));
        words
            .iter()
            .fold(last, |folded, word| folded ^ u64::from_le_bytes(*word))
    }
}

/// The odd multiplier of [`mix`]: 2^64 over the golden ratio.
pub(crate) const MIX_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// A fixed bijection on 64 bits: a fold's bits shifted down by 29 and XORed in, one multiply
/// by an odd constant, then a half rotation, so the home slot (the low bits) comes from the
/// product's high half and the half a `u64` slot compares first from its low half. A multiply
/// carries bits only upward, so the first step brings a fold's high bits (a big-endian integer's
/// low bytes) down where the product's high half sees them. Four operations where a full
/// finalizer (splitmix64's) takes eight: the table's worst case does not depend on the mix (the
/// module's bound), only its common case, which sequential slots, small addresses and keccak
/// keys keep at about 1.5 probes at load 1/2.
#[inline(always)]
fn mix(fold: u64) -> u64 {
    (fold ^ (fold >> 29))
        .wrapping_mul(MIX_MULTIPLIER)
        .rotate_left(32)
}

/// Puts `value` in the spare. Out of line and cold: no input reaches it, and inline it would
/// cost every lookup that inlines it the registers of an allocation.
#[cold]
#[inline(never)]
fn fill_spare<V>(spare: &mut Option<Box<V>>, value: V) -> &mut V {
    spare.insert(Box::new(value))
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for u32 {}
    impl Sealed for u64 {}
}

/// What a slot holds: an entry's index plus one, 0 when vacant.
///
/// `u64`, the default, also keeps the high half of the key's mix, which a probe compares before
/// it loads the entry, so a probe past another key costs no load. `u32` keeps the index alone,
/// half the slot, and a probe loads every entry it passes to compare its key.
pub trait Slot: Copy + sealed::Sealed {
    #[doc(hidden)]
    const VACANT: Self;
    /// The slot of entry `index` (less than `u32::MAX`), whose key mixed to `mixed`.
    #[doc(hidden)]
    fn of(index: u32, mixed: u64) -> Self;
    #[doc(hidden)]
    fn entry(self) -> Option<u32>;
    /// Whether the slot can hold a key that mixed to `mixed`.
    #[doc(hidden)]
    fn may_hold(self, mixed: u64) -> bool;
}

impl Slot for u64 {
    const VACANT: Self = 0;

    #[inline]
    fn of(index: u32, mixed: u64) -> Self {
        (mixed & !0xffff_ffff) | u64::from(index.wrapping_add(1))
    }

    #[inline]
    fn entry(self) -> Option<u32> {
        (self as u32).checked_sub(1)
    }

    #[inline]
    fn may_hold(self, mixed: u64) -> bool {
        (self ^ mixed) >> 32 == 0
    }
}

impl Slot for u32 {
    const VACANT: Self = 0;

    #[inline]
    fn of(index: u32, _: u64) -> Self {
        index.wrapping_add(1)
    }

    #[inline]
    fn entry(self) -> Option<u32> {
        self.checked_sub(1)
    }

    #[inline]
    fn may_hold(self, _: u64) -> bool {
        true
    }
}

/// The key first, so an entry aligns its key as it aligns the entry: a hash in an entry of
/// 8-aligned fields is 8-aligned. Public only as the item of a table's [`Store`].
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Entry<K, V> {
    key: K,
    value: V,
}

#[derive(Clone, Copy)]
enum Probe {
    /// The entry holding the key, and its slot.
    Found {
        slot: usize,
        entry: u32,
    },
    Vacant(usize),
    /// The window holds `MAX_PROBES` other keys: the key is in the overflow map or absent.
    Full,
}

/// `E` holds the dense entries: [`Chunks`], which spend only what the entries take, or a store
/// sized up front for a table whose entries are counted before it is filled
/// ([`crate::chunks::Presized`]).
pub struct HashTable<K, V, S: Slot = u64, E: Store<Entry<K, V>> = Chunks<Entry<K, V>>> {
    entries: E,
    /// A power-of-two number of slots, at most half of them used unless the table is fixed.
    slots: Vec<S>,
    in_slots: usize,
    /// Only entries whose key's whole probe window was occupied when they were placed. Slots
    /// are emptied only all together, and growth places every entry again, so a vacant slot in
    /// a key's window proves the key is not here.
    overflow: Avl,
    /// The table never grows: a key whose window is full goes to the overflow, however many
    /// keys its slots hold.
    fixed: bool,
    /// Holds a value the table cannot take: past `u32::MAX - 1` entries, which need hundreds of
    /// gigabytes, so the heap runs out first and no input gets here. Boxed, so a table is the
    /// same size whatever its value: tables sit inside the EVM's `State`, whose hot fields must
    /// stay within a RISC-V load's 2047-byte offset.
    spare: Option<Box<V>>,
    /// The key type, which only `E`'s items name.
    keys: PhantomData<K>,
    #[cfg(test)]
    cost: tests::Cost,
}

/// A table whose entries [`HashTable::appending`] appended and no slot holds yet: a lookup
/// could not find them, so the table is only reachable through [`Appended::place`].
pub struct Appended<K, V, S: Slot, E: Store<Entry<K, V>>>(HashTable<K, V, S, E>);

impl<K: TableKey + Copy, V: Copy, S: Slot, E: Store<Entry<K, V>>> Appended<K, V, S, E> {
    /// Places the appended entries in order, as `insert_if_absent` would have placed them: an
    /// entry whose key an earlier one holds is dropped and every later one moves down to fill
    /// its index. `moved(position, index, value)` is told each entry that does not end at its
    /// position: the index it moved to, or `None` when dropped. The slots are sized for every
    /// appended entry first, so the placement never grows them.
    #[inline(never)]
    pub fn place(self, mut moved: impl FnMut(u32, Option<u32>, &V)) -> HashTable<K, V, S, E> {
        let Self(mut table) = self;
        let appended = table.entries.len();
        let wanted = appended
            .saturating_mul(2)
            .checked_next_power_of_two()
            .unwrap_or(1 << (usize::BITS - 1))
            .max(MIN_SLOTS);
        if table.slots.len() < wanted {
            table.slots = vec![S::VACANT; wanted];
        }
        let end = u32::try_from(appended).unwrap_or(u32::MAX);
        // The fast loop, in a function of its own so that its few values stay in registers.
        let (start, in_slots) = place_fast(&table.entries, &mut table.slots, end);
        table.in_slots += in_slots;
        // The rest, from the first entry the fast loop left: the table's parts as locals, the
        // overflow's calls taking only the parts they read.
        let HashTable {
            entries,
            slots,
            in_slots,
            overflow,
            ..
        } = &mut table;
        let mask = slots.len().wrapping_sub(1);
        let window = MAX_PROBES.min(slots.len());
        let mut placed = start;
        for position in start..end {
            let Some(entry) = entries.get(position) else {
                break;
            };
            // `walk`'s probe, over the entries placed so far, which alone the slots and the
            // overflow hold.
            let mixed = entry.key.home();
            let mut at = mixed as usize & mask;
            let mut vacant = None;
            let mut held = false;
            for _ in 0..window {
                let Some(slot) = slots.get(at) else {
                    break;
                };
                match slot.entry() {
                    None => {
                        vacant = Some(at);
                        break;
                    }
                    Some(index) if slot.may_hold(mixed) => {
                        if entries
                            .get(index)
                            .is_some_and(|other| other.key == entry.key)
                        {
                            held = true;
                            break;
                        }
                    }
                    Some(_) => {}
                }
                at = (at + 1) & mask;
            }
            // A full window: the key is in the overflow, or absent.
            if !held && vacant.is_none() && !overflow.is_empty() {
                held = overflow
                    .find(|index| match entries.get(index) {
                        Some(other) => entry.key.cmp(&other.key),
                        None => Ordering::Less,
                    })
                    .is_some();
            }
            if held {
                moved(position, None, &entry.value);
                continue;
            }
            if placed != position {
                let entry = *entry;
                let Some(to) = entries.get_mut(placed) else {
                    break;
                };
                *to = entry;
                moved(position, Some(placed), &entry.value);
            }
            match vacant {
                Some(at) => {
                    if let Some(slot) = slots.get_mut(at) {
                        *slot = S::of(placed, mixed);
                        *in_slots += 1;
                    }
                }
                // `overflow_insert`'s, over the parts.
                None => {
                    if let Some(key) = entries.get(placed).map(|entry| &entry.key) {
                        overflow.insert(placed, |index| match entries.get(index) {
                            Some(other) => key.cmp(&other.key),
                            None => Ordering::Less,
                        });
                    }
                }
            }
            placed += 1;
        }
        if (placed as usize) < appended {
            table.entries.truncate(placed as usize);
        }
        table
    }
}

/// [`Appended::place`]'s fast loop: the entries from the first up to the first duplicate or
/// full window, each placed in a vacant slot of its window at its own index. It reads the
/// entries, writes the slots and makes no call. The entries placed, and the slots it filled.
#[inline(never)]
fn place_fast<K: TableKey, V, S: Slot, E: Store<Entry<K, V>>>(
    entries: &E,
    slots: &mut [S],
    end: u32,
) -> (u32, usize) {
    let mask = slots.len().wrapping_sub(1);
    let window = MAX_PROBES.min(slots.len());
    let mut placed = 0u32;
    'fast: while placed < end {
        let Some(entry) = entries.get(placed) else {
            break;
        };
        let mixed = entry.key.home();
        let mut at = mixed as usize & mask;
        let mut probes = 0;
        let vacant = loop {
            let Some(slot) = slots.get(at) else {
                break 'fast;
            };
            match slot.entry() {
                None => break at,
                Some(index) => {
                    if slot.may_hold(mixed)
                        && entries
                            .get(index)
                            .is_some_and(|other| other.key == entry.key)
                    {
                        break 'fast;
                    }
                }
            }
            probes += 1;
            if probes == window {
                break 'fast;
            }
            at = (at + 1) & mask;
        };
        let Some(slot) = slots.get_mut(vacant) else {
            break;
        };
        *slot = S::of(placed, mixed);
        placed += 1;
    }
    (placed, placed as usize)
}

/// Values are plain data: a value is copied into the spare when the dense entries cannot take
/// it, which a value that moved into them would not allow.
impl<K: TableKey, V: Copy, S: Slot, E: Store<Entry<K, V>>> HashTable<K, V, S, E> {
    /// A table that holds `entries` keys at load at most 1/2 without growing.
    pub fn with_capacity(entries: usize) -> Self {
        Self::sized(entries, false)
    }

    /// The slots of [`HashTable::with_capacity`], never grown: past `entries` keys a key takes a
    /// vacant slot in its window or goes to the overflow, so a table emptied for each
    /// transaction holds the same slots whatever a transaction stores.
    pub fn fixed(entries: usize) -> Self {
        Self::sized(entries, true)
    }

    /// A table of `items` as [`HashTable::insert_if_absent`] would make it inserting them in
    /// turn into a table of `capacity`, in two loops: [`Appended::place`] places what this one
    /// appends. Each loop then keeps its own state in registers, where one loop that makes an
    /// item (hashing a witness entry, say) and places it keeps both in memory across the
    /// making's calls.
    #[inline(never)]
    pub fn appending(capacity: usize, items: impl Iterator<Item = (K, V)>) -> Appended<K, V, S, E> {
        // The store alone, a local, while the items are made.
        let mut store = E::with_capacity(capacity);
        for (key, value) in items {
            // Past `u32::MAX - 1` entries, which the heap cannot reach, an item is dropped as
            // `insert_if_absent` drops it.
            if store.push_with(|| Entry { key, value }).is_none() {
                break;
            }
        }
        Appended(Self::with_store(store, capacity, false))
    }

    /// [`HashTable::appending`] with each item written in place in its entry, which saves the
    /// copies an item made out of line takes on its way in: `fill` writes the next item's key
    /// and value into the slots it is given and returns them as written, or `None` once there is
    /// none. An item whose returned key or value is not its slot's ends the items, as `None`
    /// does.
    #[inline(never)]
    pub fn appending_in_place(
        capacity: usize,
        mut fill: impl for<'e> FnMut(
            &'e mut MaybeUninit<K>,
            &'e mut MaybeUninit<V>,
        ) -> Option<(&'e mut K, &'e mut V)>,
    ) -> Appended<K, V, S, E> {
        let mut store = E::with_capacity(capacity);
        // Past `u32::MAX - 1` entries, which the heap cannot reach, the items stop as
        // `insert_if_absent` drops them.
        while store
            .push_in_place(|slot| {
                let entry = slot.as_mut_ptr();
                // SAFETY: `entry` points to the slot's storage for one `Entry`. Its fields'
                // storage, uninitialized, is valid as `MaybeUninit` of their types, and the two
                // do not overlap.
                let (key, value) = unsafe {
                    (
                        &mut *(&raw mut (*entry).key).cast::<MaybeUninit<K>>(),
                        &mut *(&raw mut (*entry).value).cast::<MaybeUninit<V>>(),
                    )
                };
                let (key, value) = fill(key, value)?;
                let (key, value): (*const K, *const V) = (key, value);
                // SAFETY: as above, the fields' places, not read.
                let whole = unsafe {
                    core::ptr::eq(key, &raw const (*entry).key)
                        && core::ptr::eq(value, &raw const (*entry).value)
                };
                // SAFETY: both fields are written (`fill` returned each as its own slot, which
                // safe code gets only by writing it), so the whole entry is.
                whole.then(|| unsafe { slot.assume_init_mut() })
            })
            .is_some()
        {}
        Appended(Self::with_store(store, capacity, false))
    }

    fn sized(entries: usize, fixed: bool) -> Self {
        Self::with_store(E::with_capacity(entries), entries, fixed)
    }

    /// A table over `store`, its slots for `entries` keys, none placed.
    fn with_store(store: E, entries: usize, fixed: bool) -> Self {
        let slots = entries
            .saturating_mul(2)
            .checked_next_power_of_two()
            .unwrap_or(1 << (usize::BITS - 1))
            .max(MIN_SLOTS);
        Self {
            entries: store,
            slots: vec![S::VACANT; slots],
            in_slots: 0,
            overflow: Avl::new(),
            fixed,
            spare: None,
            keys: PhantomData,
            #[cfg(test)]
            cost: tests::Cost::default(),
        }
    }

    /// The keys the table holds without growing.
    pub fn capacity(&self) -> usize {
        self.slots.len() / 2
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Empties the table, keeping its memory. With few entries for its slots, at the cost of
    /// finding them, newest first: every slot an entry's probe passed over when it was placed
    /// holds an entry placed before it, so the probe finds it again. Otherwise slot by slot.
    pub fn clear(&mut self) {
        if self.entries.len().saturating_mul(4) <= self.slots.len() {
            for index in (0..self.entries.len()).rev() {
                let Some(entry) = u32::try_from(index).ok().and_then(|i| self.entries.get(i))
                else {
                    continue;
                };
                if let Probe::Found { slot, .. } = self.probe(&entry.key, entry.key.home())
                    && let Some(slot) = self.slots.get_mut(slot)
                {
                    *slot = S::VACANT;
                }
            }
        } else {
            self.slots.fill(S::VACANT);
        }
        self.in_slots = 0;
        self.entries.clear();
        self.overflow.clear();
        self.spare = None;
    }

    /// The index of `key`'s entry. Entries are numbered from 0 in the order they were added and
    /// keep their number until the table is emptied.
    #[inline]
    pub fn find(&self, key: &K) -> Option<u32> {
        self.find_entry(key).map(|(index, _)| index)
    }

    /// [`HashTable::find`] and the value it found.
    #[inline]
    pub fn find_entry(&self, key: &K) -> Option<(u32, &V)> {
        match self.walk(key, key.home()) {
            (Probe::Found { entry, .. }, Some(held)) => Some((entry, &held.value)),
            (Probe::Full, _) => self
                .overflow_entry(key)
                .map(|(index, held)| (index, &held.value)),
            _ => None,
        }
    }

    /// [`HashTable::find_entry`] of a key given by its [`TableKey::home`] and a test of the
    /// stored keys, `is_key`, which must be true of the key's entry and of no other: a key that
    /// lies elsewhere (a hash read where it lies in the input) is compared there, neither copied
    /// nor folded. `key` builds the key itself, only for the overflow.
    #[inline]
    pub fn find_entry_in_place(
        &self,
        home: u64,
        is_key: impl Fn(&K) -> bool,
        key: impl FnOnce() -> K,
    ) -> Option<(u32, &V)> {
        let mask = self.slots.len().wrapping_sub(1);
        let mut at = home as usize & mask;
        for _ in 0..MAX_PROBES.min(self.slots.len()) {
            #[cfg(test)]
            self.cost.probe();
            let Some(slot) = self.slots.get(at) else {
                break;
            };
            match slot.entry() {
                None => return None,
                Some(entry) if slot.may_hold(home) => {
                    if let Some(held) = self.entries.get(entry)
                        && is_key(&held.key)
                    {
                        return Some((entry, &held.value));
                    }
                }
                Some(_) => {}
            }
            at = (at + 1) & mask;
        }
        self.overflow_entry(&key())
            .map(|(index, held)| (index, &held.value))
    }

    /// [`HashTable::get`] that looks first at entry `hint` ([`HashTable::find`]): any hint is
    /// safe, a stale one costs only the probe.
    #[inline]
    pub fn get_hinted(&self, hint: usize, key: &K) -> Option<&V> {
        if let Ok(index) = u32::try_from(hint)
            && let Some(held) = self.entries.get(index)
            && held.key == *key
        {
            return Some(&held.value);
        }
        self.get(key)
    }

    /// [`HashTable::get_hinted`] that leaves in `*hint` the entry a probe found the key in, so
    /// a caller that asks for the same key again skips the probe; a key not found leaves the
    /// hint as it was. Any hint is safe, as for [`Self::get_or_insert_with_hint`].
    #[inline]
    pub fn get_with_hint(&self, hint: &mut usize, key: &K) -> Option<&V> {
        if let Ok(index) = u32::try_from(*hint)
            && let Some(held) = self.entries.get(index)
            && held.key == *key
        {
            return Some(&held.value);
        }
        self.get_past_hint(hint, key)
    }

    /// [`Self::get_with_hint`] for a key its hint does not hold. Out of line, so a lookup its
    /// hint answers saves no registers for the probe.
    #[inline(never)]
    fn get_past_hint(&self, hint: &mut usize, key: &K) -> Option<&V> {
        let (index, value) = self.find_entry(key)?;
        *hint = index as usize;
        Some(value)
    }

    /// The keys and values, entry by entry in [`HashTable::find`]'s numbering.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|entry| (&entry.key, &entry.value))
    }

    /// The key and value of entry `index` ([`HashTable::find`]).
    #[inline]
    pub fn entry(&self, index: u32) -> Option<(&K, &V)> {
        self.entries
            .get(index)
            .map(|entry| (&entry.key, &entry.value))
    }

    /// The value of entry `index` ([`HashTable::find`]).
    #[inline]
    pub fn value_mut(&mut self, index: u32) -> Option<&mut V> {
        self.entries.get_mut(index).map(|entry| &mut entry.value)
    }

    #[inline]
    pub fn get(&self, key: &K) -> Option<&V> {
        self.find_entry(key).map(|(_, value)| value)
    }

    #[inline]
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let index = self.find(key)?;
        self.value_mut(index)
    }

    #[inline]
    pub fn contains_key(&self, key: &K) -> bool {
        self.find(key).is_some()
    }

    /// Inserts or replaces; returns the previous value.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let mixed = key.home();
        let probe = self.probe(&key, mixed);
        let found = match probe {
            Probe::Found { entry, .. } => Some(entry),
            Probe::Vacant(_) => None,
            Probe::Full => self.overflow_find(&key),
        };
        if let Some(index) = found {
            return self
                .value_mut(index)
                .map(|held| core::mem::replace(held, value));
        }
        self.add(probe, key, mixed, value);
        None
    }

    /// The value under `key`, made by `make` and inserted when absent, and whether it was
    /// inserted: one probe for a key that is present, where `get_mut` then `insert` would take
    /// two.
    #[inline]
    pub fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> (&mut V, bool) {
        let mixed = key.home();
        let probe = self.probe(&key, mixed);
        if let Probe::Found { entry, .. } = probe {
            return (self.value_or(entry, make), false);
        }
        self.get_or_insert_past_slots(None, probe, key, mixed, make)
    }

    /// [`Self::get_or_insert_with`] for a table being filled with keys that are mostly new, such
    /// as the witness tables: a key whose probe finds a vacant slot is added in line, where
    /// `get_or_insert_with` calls out of line for every new key and saves its registers there.
    /// Whether the key was added.
    #[inline]
    pub fn insert_if_absent(&mut self, key: K, make: impl FnOnce() -> V) -> bool {
        let mixed = key.home();
        match self.probe(&key, mixed) {
            Probe::Found { .. } => false,
            probe @ Probe::Vacant(_) => self.add(probe, key, mixed, make()).is_some(),
            probe @ Probe::Full => {
                self.get_or_insert_past_slots(None, probe, key, mixed, make)
                    .1
            }
        }
    }

    /// [`Self::get_or_insert_with`] that looks first at entry `*hint`, and leaves there the
    /// entry the key was found or placed in, or `usize::MAX` for a value the table could not
    /// take: a caller that asks for the same key again skips the probe. Any hint is safe:
    /// entries never move, so an entry that holds `key` holds its value whatever the table did
    /// since the hint was taken, and a stale hint costs only the probe.
    #[inline]
    pub fn get_or_insert_with_hint(
        &mut self,
        hint: &mut usize,
        key: K,
        make: impl FnOnce() -> V,
    ) -> (&mut V, bool) {
        if let Ok(index) = u32::try_from(*hint)
            && self
                .entries
                .get(index)
                .is_some_and(|entry| entry.key == key)
        {
            return (self.value_or(index, make), false);
        }
        self.get_or_insert_past_hint(hint, key, make)
    }

    /// [`Self::get_or_insert_with_hint`] for a key its hint does not hold. Out of line, so a
    /// lookup its hint answers saves no registers for the probe.
    #[inline(never)]
    fn get_or_insert_past_hint(
        &mut self,
        hint: &mut usize,
        key: K,
        make: impl FnOnce() -> V,
    ) -> (&mut V, bool) {
        let mixed = key.home();
        let probe = self.probe(&key, mixed);
        if let Probe::Found { entry, .. } = probe {
            *hint = entry as usize;
            return (self.value_or(entry, make), false);
        }
        self.get_or_insert_past_slots(Some(hint), probe, key, mixed, make)
    }

    /// [`Self::get_or_insert_with`] for a key its probe did not find in the slots, leaving in
    /// `hint` the entry the key was found or placed in, or `usize::MAX` for the spare. Out of
    /// line, so a lookup that finds its key in the slots saves only the registers the probe
    /// needs.
    #[inline(never)]
    fn get_or_insert_past_slots(
        &mut self,
        hint: Option<&mut usize>,
        probe: Probe,
        key: K,
        mixed: u64,
        make: impl FnOnce() -> V,
    ) -> (&mut V, bool) {
        if let Probe::Full = probe
            && let Some(index) = self.overflow_find(&key)
        {
            if let Some(hint) = hint {
                *hint = index as usize;
            }
            return (self.value_or(index, make), false);
        }
        let value = make();
        match self.add(probe, key, mixed, value) {
            Some(index) => {
                if let Some(hint) = hint {
                    *hint = index as usize;
                }
                (self.value_or(index, || value), true)
            }
            None => {
                if let Some(hint) = hint {
                    *hint = usize::MAX;
                }
                (fill_spare(&mut self.spare, value), true)
            }
        }
    }

    /// Entry `index`'s value ([`HashTable::find`]), or for an index without an entry the spare
    /// made by `make`, where [`Self::get_or_insert_with_hint`] puts a value the table cannot
    /// take.
    #[inline]
    pub fn value_or(&mut self, index: u32, make: impl FnOnce() -> V) -> &mut V {
        let Self { entries, spare, .. } = self;
        match entries.get_mut(index) {
            Some(entry) => &mut entry.value,
            None => fill_spare(spare, make()),
        }
    }

    /// Adds `key`, which its probe `probe` did not find, with `value`, and returns its entry;
    /// `None` past `u32::MAX - 1` entries.
    fn add(&mut self, probe: Probe, key: K, mixed: u64, value: V) -> Option<u32> {
        if self.entries.len() >= MAX_ENTRIES {
            return None;
        }
        let index = self.entries.push_with(|| Entry { key, value })?;
        match probe {
            Probe::Vacant(slot) => {
                if !self.fixed && (self.in_slots + 1).saturating_mul(2) > self.slots.len() {
                    // Growth places every entry, this one included.
                    self.grow();
                } else if let Some(held) = self.slots.get_mut(slot) {
                    *held = S::of(index, mixed);
                    self.in_slots += 1;
                }
            }
            // A found key is never added.
            Probe::Full | Probe::Found { .. } => self.overflow_insert(index),
        }
        Some(index)
    }

    #[inline]
    fn probe(&self, key: &K, mixed: u64) -> Probe {
        self.walk(key, mixed).0
    }

    /// The probe of `key`, and the entry it found: a caller that only reads takes the entry
    /// from here instead of looking its index up again.
    #[inline]
    fn walk(&self, key: &K, mixed: u64) -> (Probe, Option<&Entry<K, V>>) {
        let mask = self.slots.len().wrapping_sub(1);
        let mut at = mixed as usize & mask;
        for _ in 0..MAX_PROBES.min(self.slots.len()) {
            #[cfg(test)]
            self.cost.probe();
            let Some(slot) = self.slots.get(at) else {
                break;
            };
            match slot.entry() {
                None => return (Probe::Vacant(at), None),
                Some(entry) if slot.may_hold(mixed) => {
                    if let Some(held) = self.entries.get(entry)
                        && held.key == *key
                    {
                        return (Probe::Found { slot: at, entry }, Some(held));
                    }
                }
                Some(_) => {}
            }
            at = (at + 1) & mask;
        }
        (Probe::Full, None)
    }

    /// The overflow's entry of `key`.
    #[inline(never)]
    fn overflow_entry(&self, key: &K) -> Option<(u32, &Entry<K, V>)> {
        let index = self.overflow_find(key)?;
        Some((index, self.entries.get(index)?))
    }

    #[inline(never)]
    fn overflow_find(&self, key: &K) -> Option<u32> {
        if self.overflow.is_empty() {
            return None;
        }
        #[cfg(test)]
        self.cost.overflow_operation();
        let entries = &self.entries;
        self.overflow.find(|entry| match entries.get(entry) {
            Some(held) => key.cmp(&held.key),
            None => Ordering::Less,
        })
    }

    /// Puts entry `index`, absent from the overflow, in it.
    fn overflow_insert(&mut self, index: u32) {
        let Self {
            entries, overflow, ..
        } = self;
        let Some(key) = entries.get(index).map(|entry| &entry.key) else {
            return;
        };
        overflow.insert(index, |entry| match entries.get(entry) {
            Some(held) => key.cmp(&held.key),
            None => Ordering::Less,
        });
    }

    /// Doubles the slots until the entries in them are at most half of them, and places every
    /// entry again, the overflow's included: a key's window changes with the size, and the
    /// overflow invariant must hold for the new windows. Out of line and cold: inlined into
    /// `add`, its loop made every insert save registers for it, while a table grows at only a
    /// doubling of its keys.
    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let mut slots = self.slots.len();
        loop {
            slots = slots.saturating_mul(2).max(MIN_SLOTS);
            self.slots = vec![S::VACANT; slots];
            self.place_all();
            if self.in_slots.saturating_mul(2) <= slots || slots >= 1 << (usize::BITS - 2) {
                return;
            }
        }
    }

    /// Places every entry, in the order they were added, into empty slots and overflow.
    fn place_all(&mut self) {
        self.in_slots = 0;
        self.overflow.clear();
        let mask = self.slots.len().wrapping_sub(1);
        for index in 0..u32::try_from(self.entries.len()).unwrap_or(u32::MAX) {
            let Some(entry) = self.entries.get(index) else {
                break;
            };
            let mixed = entry.key.home();
            // The keys are distinct, so the first vacant slot of the window is the entry's.
            let mut at = mixed as usize & mask;
            let mut placed = false;
            for _ in 0..MAX_PROBES.min(self.slots.len()) {
                if let Some(slot) = self.slots.get_mut(at)
                    && slot.entry().is_none()
                {
                    *slot = S::of(index, mixed);
                    self.in_slots += 1;
                    placed = true;
                    break;
                }
                at = (at + 1) & mask;
            }
            if !placed {
                self.overflow_insert(index);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::U256;
    use crate::testing::unmix;
    use core::cell::Cell;

    /// Work counters for the bound tests.
    #[derive(Default)]
    pub(super) struct Cost {
        probes: Cell<usize>,
        overflow_operations: Cell<usize>,
    }

    impl Cost {
        pub(super) fn probe(&self) {
            self.probes.set(self.probes.get() + 1);
        }

        pub(super) fn overflow_operation(&self) {
            self.overflow_operations
                .set(self.overflow_operations.get() + 1);
        }

        /// (probes, overflow operations) since the last call.
        fn take(&self) -> (usize, usize) {
            (self.probes.take(), self.overflow_operations.take())
        }
    }

    /// A seeded stream for the tests: splitmix64, with its own finalizer (the table's mix is
    /// lighter).
    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn key_with_fold(fold: u64, salt: u64) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&fold.to_le_bytes());
        bytes[8..16].copy_from_slice(&salt.to_le_bytes());
        bytes[16..24].copy_from_slice(&salt.to_le_bytes());
        B256(bytes)
    }

    fn natural_keys(range: core::ops::Range<u64>) -> Vec<B256> {
        range
            .map(|slot| B256(U256::from_u64(slot).to_be_bytes()))
            .collect()
    }

    fn vacant<S: Slot>(table: &HashTable<B256, usize, S>) -> bool {
        table.slots.iter().all(|slot| slot.entry().is_none())
    }

    #[test]
    fn hash_table_unmix_inverts_the_mix() {
        let mut state = 1;
        for _ in 0..1000 {
            let value = splitmix64(&mut state);
            assert_eq!(mix(unmix(value)), value);
            assert_eq!(unmix(mix(value)), value);
        }
    }

    #[test]
    fn hash_table_keys_colliding_under_the_mix_cost_at_most_the_probe_cap() {
        // Distinct folds whose mixed values agree on the low 32 bits: every key has the same
        // home slot at every table size up to 2^32.
        const KEYS: u64 = 5000;
        let keys: Vec<B256> = (0..KEYS)
            .map(|i| key_with_fold(unmix((i << 32) | 0x1234_5678), 0))
            .collect();
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(KEYS as usize);
        let slots = table.slots.len();
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.insert(*key, i), None);
            let (probes, overflow) = table.cost.take();
            assert!(probes <= MAX_PROBES, "insert {i}: {probes} probes");
            assert!(overflow <= 1, "insert {i}: {overflow} overflow operations");
        }
        assert_eq!(
            table.slots.len(),
            slots,
            "colliding keys must not trigger growth"
        );
        assert_eq!(table.in_slots, MAX_PROBES);
        assert_eq!(table.overflow.len(), KEYS as usize - MAX_PROBES);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.get(key), Some(&i));
            let (probes, overflow) = table.cost.take();
            assert!(
                probes <= MAX_PROBES && overflow <= 1,
                "get {i}: {probes} probes, {overflow} overflow"
            );
            *table.get_mut(key).unwrap() += 1;
            let (probes, overflow) = table.cost.take();
            assert!(
                probes <= MAX_PROBES && overflow <= 1,
                "get_mut {i}: {probes} probes, {overflow} overflow"
            );
        }
        let absent = key_with_fold(unmix((KEYS << 32) | 0x1234_5678), 0);
        assert_eq!(table.get(&absent), None);
        assert_eq!(table.cost.take(), (MAX_PROBES, 1));
        assert_eq!(table.insert(keys[4321], 0), Some(4322));
        assert_eq!(table.cost.take(), (MAX_PROBES, 1));
        assert_eq!(table.len(), KEYS as usize);
    }

    /// A key homed on its first word, as a keccak key is.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct FirstWord(B256);

    impl TableKey for FirstWord {
        fn fold(&self) -> u64 {
            u64::from_le_bytes(*self.0.0.first_chunk::<8>().unwrap())
        }

        fn home(&self) -> u64 {
            self.fold()
        }
    }

    /// `find_entry_in_place` answers as `find_entry` does, for keys in the slots, in the
    /// overflow and absent, on both slot widths and both homes, and builds the key only when the
    /// window is full.
    fn in_place_matches<K: TableKey + Copy, S: Slot>(keys: &[K], absent: &[K]) {
        let mut table: HashTable<K, usize, S> = HashTable::with_capacity(keys.len());
        for (i, key) in keys.iter().enumerate() {
            table.insert(*key, i);
        }
        table.cost.take();
        for key in keys.iter().chain(absent) {
            let built = Cell::new(false);
            let found = table.find_entry_in_place(
                key.home(),
                |held| held == key,
                || {
                    built.set(true);
                    *key
                },
            );
            assert_eq!(found, table.find_entry(key));
            let (probes, overflow) = table.cost.take();
            assert!(probes <= 2 * MAX_PROBES && overflow <= 2);
            let in_slots = found.is_some_and(|(index, _)| {
                table.slots.iter().any(|slot| slot.entry() == Some(index))
            });
            if in_slots {
                assert!(!built.get(), "a key in the slots built its key");
            }
        }
    }

    #[test]
    fn hash_table_find_entry_in_place_finds_what_find_entry_finds() {
        let colliding: Vec<B256> = (0..100u64)
            .map(|i| key_with_fold(unmix((i << 32) | 0x1234_5678), 0))
            .collect();
        let mut keys = natural_keys(0..400);
        keys.extend(&colliding);
        let absent = natural_keys(1_000..1_064);
        in_place_matches::<B256, u32>(&keys, &absent);
        in_place_matches::<B256, u64>(&keys, &absent);
        // Homed on the first word: 100 keys of one first word fill a window and overflow.
        let first: Vec<FirstWord> = (0..400u64)
            .map(|i| FirstWord(key_with_fold(i, 7)))
            .chain((0..100u64).map(|salt| FirstWord(key_with_fold(0x5eed, salt + 1))))
            .collect();
        let missing: Vec<FirstWord> = (0..64u64)
            .map(|i| FirstWord(key_with_fold(0x5eed, 1_000 + i)))
            .collect();
        in_place_matches::<FirstWord, u32>(&first, &missing);
        in_place_matches::<FirstWord, u64>(&first, &missing);
    }

    #[test]
    fn hash_table_insert_if_absent_keeps_the_first_value_through_growth_and_overflow() {
        // Keys colliding under the mix fill one window and go on into the overflow; natural
        // keys grow a small table. Each key inserted twice keeps its first value.
        let colliding: Vec<B256> = (0..100u64)
            .map(|i| key_with_fold(unmix((i << 32) | 0x1234_5678), 0))
            .collect();
        let natural = natural_keys(0..500);
        for (keys, capacity) in [(&colliding, 200), (&natural, 4)] {
            let mut table: HashTable<B256, usize> = HashTable::with_capacity(capacity);
            for (i, key) in keys.iter().enumerate() {
                assert!(table.insert_if_absent(*key, || i), "first insert of {i}");
            }
            for (i, key) in keys.iter().enumerate() {
                assert!(
                    !table.insert_if_absent(*key, || usize::MAX),
                    "second insert of {i}"
                );
                assert_eq!(table.get(key), Some(&i));
            }
            assert_eq!(table.len(), keys.len());
        }
    }

    #[test]
    fn hash_table_keys_with_equal_folds_keep_their_own_values() {
        // XOR folding makes equal folds free: (f, s, s, 0) folds to f for every s.
        let keys: Vec<B256> = (0..200)
            .map(|salt| key_with_fold(0xdead_beef, salt))
            .collect();
        assert!(keys.iter().all(|key| key.fold() == 0xdead_beef));
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(16);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.insert(*key, i), None);
        }
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.get(key), Some(&i));
        }
        assert!(!table.overflow.is_empty());

        let mut first = [0u8; 20];
        first[0] = 1;
        first[8] = 1;
        let mut second = [0u8; 20];
        second[1] = 1;
        second[9] = 1;
        let (first, second) = (Address(first), Address(second));
        let mut third = [0u8; 20];
        third[16] = 7;
        third[0] = 7;
        let third = Address(third);
        assert_eq!(first.fold(), 0);
        assert_eq!(second.fold(), 0);
        assert_eq!(third.fold(), 0);
        let mut addresses: HashTable<Address, &str> = HashTable::with_capacity(4);
        addresses.insert(first, "first");
        addresses.insert(second, "second");
        addresses.insert(third, "third");
        assert_eq!(addresses.get(&first), Some(&"first"));
        assert_eq!(addresses.get(&second), Some(&"second"));
        assert_eq!(addresses.get(&third), Some(&"third"));
        assert_eq!(addresses.get(&Address::ZERO), None);
    }

    fn average_probes_at_half_load<K: TableKey + Copy>(keys: &[K]) -> (f64, f64) {
        let mut table: HashTable<K, usize> = HashTable::with_capacity(keys.len());
        let slots = table.slots.len();
        assert_eq!(
            slots,
            keys.len() * 2,
            "the key count must fill the table to exactly 1/2"
        );
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.insert(*key, i), None);
        }
        let (insert_probes, insert_overflow) = table.cost.take();
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.get(key), Some(&i));
        }
        let (get_probes, get_overflow) = table.cost.take();
        assert_eq!(table.slots.len(), slots, "no growth at load 1/2");
        assert_eq!((insert_overflow, get_overflow), (0, 0));
        assert!(table.overflow.is_empty());
        let n = keys.len() as f64;
        (insert_probes as f64 / n, get_probes as f64 / n)
    }

    #[test]
    fn hash_table_sequential_slots_average_at_most_two_probes_at_half_load() {
        let keys = natural_keys(0..4096);
        let (insert, get) = average_probes_at_half_load(&keys);
        assert!(insert <= 2.0, "insert averages {insert} probes");
        assert!(get <= 2.0, "get averages {get} probes");
    }

    #[test]
    fn hash_table_random_addresses_average_at_most_two_probes_at_half_load() {
        let mut state = 7;
        let keys: Vec<Address> = (0..4096)
            .map(|_| {
                let mut bytes = [0u8; 20];
                for chunk in bytes.chunks_mut(8) {
                    let word = splitmix64(&mut state).to_le_bytes();
                    chunk.copy_from_slice(&word[..chunk.len()]);
                }
                Address(bytes)
            })
            .collect();
        let (insert, get) = average_probes_at_half_load(&keys);
        assert!(insert <= 2.0, "insert averages {insert} probes");
        assert!(get <= 2.0, "get averages {get} probes");
    }

    #[test]
    fn hash_table_growth_keeps_every_entry_and_the_overflow_invariant() {
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(1);
        let colliding: Vec<B256> = (0..100)
            .map(|i| key_with_fold(unmix((i << 32) | 0x42), 1))
            .collect();
        for (i, key) in colliding.iter().enumerate() {
            table.insert(*key, i);
        }
        let natural = natural_keys(0..3000);
        for (i, key) in natural.iter().enumerate() {
            assert_eq!(table.insert(*key, 1000 + i), None);
        }
        assert!(table.slots.len() >= 6000);
        assert_eq!(table.len(), colliding.len() + natural.len());
        for (i, key) in colliding.iter().enumerate() {
            assert_eq!(table.get(key), Some(&i));
        }
        for (i, key) in natural.iter().enumerate() {
            assert_eq!(table.get(key), Some(&(1000 + i)));
        }
        assert!(table.in_slots * 2 <= table.slots.len());
    }

    #[test]
    fn hash_table_get_or_insert_finds_or_places_with_the_probe_bound() {
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(2);
        let key = B256([9; 32]);
        let (value, inserted) = table.get_or_insert_with(key, || 1usize);
        assert!(inserted);
        *value += 10;
        assert_eq!(table.get_or_insert_with(key, || 5), (&mut 11, false));
        assert_eq!(table.len(), 1);
        // Growth while placing keeps every key reachable at load at most 1/2.
        let natural = natural_keys(0..1000);
        for (i, key) in natural.iter().enumerate() {
            assert!(table.get_or_insert_with(*key, || i).1);
            assert!(table.in_slots * 2 <= table.slots.len());
        }
        for (i, key) in natural.iter().enumerate() {
            assert_eq!(table.get(key), Some(&i));
        }
        // Keys colliding under the mix fall into the overflow and are found there again.
        const KEYS: u64 = 100;
        let colliding: Vec<B256> = (0..KEYS)
            .map(|i| key_with_fold(unmix((i << 32) | 0x77), 3))
            .collect();
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(KEYS as usize);
        table.cost.take();
        for (i, key) in colliding.iter().enumerate() {
            assert_eq!(table.get_or_insert_with(*key, || i), (&mut { i }, true));
            let (probes, overflow) = table.cost.take();
            assert!(probes <= MAX_PROBES && overflow <= 1, "insert {i}");
        }
        for (i, key) in colliding.iter().enumerate() {
            assert_eq!(table.get_or_insert_with(*key, || 0), (&mut { i }, false));
            let (probes, overflow) = table.cost.take();
            assert!(probes <= MAX_PROBES && overflow <= 1, "find {i}");
        }
        assert_eq!(table.overflow.len(), KEYS as usize - MAX_PROBES);
    }

    #[test]
    fn hash_table_a_read_through_a_hint_leaves_the_found_entry_in_it() {
        let natural = natural_keys(0..300);
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(2);
        for (i, key) in natural.iter().enumerate() {
            table.insert(*key, i);
        }
        let entries = table.len();
        for stale in [0, 1, entries - 1, entries, usize::MAX] {
            for (i, key) in natural.iter().enumerate().step_by(7) {
                let mut hint = stale;
                assert_eq!(
                    table.get_with_hint(&mut hint, key),
                    Some(&i),
                    "hint {stale}"
                );
                assert_eq!(hint, i, "hint {stale}, key {i}");
                table.cost.take();
                assert_eq!(table.get_with_hint(&mut hint, key), Some(&i));
                assert_eq!(table.cost.take(), (0, 0), "key {i}");
            }
        }
        // An absent key leaves the hint for the key it held.
        let absent = natural_keys(300..301)[0];
        let mut hint = 5;
        assert_eq!(table.get_with_hint(&mut hint, &absent), None);
        assert_eq!(hint, 5);
        assert_eq!(table.get_with_hint(&mut hint, &natural[5]), Some(&5));
    }

    #[test]
    fn hash_table_a_hint_finds_its_key_without_a_probe_and_no_other() {
        let natural = natural_keys(0..300);
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(2);
        let mut hint = 0;
        // Placed through the hint, growing on the way.
        for (i, key) in natural.iter().enumerate() {
            let (value, inserted) = table.get_or_insert_with_hint(&mut hint, *key, || i);
            assert_eq!((*value, inserted), (i, true));
            assert_eq!(hint, i, "a new key's hint is its entry");
        }
        // Found once by the probe, then again through the hint alone.
        for (i, key) in natural.iter().enumerate() {
            let mut hint = (i + 1) % natural.len();
            assert_eq!(
                table.get_or_insert_with_hint(&mut hint, *key, || 0),
                (&mut { i }, false)
            );
            table.cost.take();
            assert_eq!(
                table.get_or_insert_with_hint(&mut hint, *key, || 0),
                (&mut { i }, false)
            );
            assert_eq!(table.cost.take(), (0, 0), "key {i}");
        }
        // A hint that holds another key, or no entry at all, finds the asked key's own value.
        let entries = table.len();
        for stale in [0, 1, entries - 1, entries, usize::MAX] {
            for (i, key) in natural.iter().enumerate().step_by(7) {
                let mut hint = stale;
                assert_eq!(
                    table.get_or_insert_with_hint(&mut hint, *key, || 0),
                    (&mut { i }, false),
                    "hint {stale}, key {i}"
                );
            }
        }
        // Entries never move: a hint taken before the table grew still finds its key alone.
        let mut small: HashTable<B256, usize> = HashTable::with_capacity(2);
        let mut hint = 0;
        small.get_or_insert_with_hint(&mut hint, natural[0], || 0usize);
        let before = hint;
        for (i, key) in natural.iter().enumerate().skip(1) {
            small.insert(*key, i);
        }
        assert!(small.slots.len() > 8);
        small.cost.take();
        let mut old = before;
        assert_eq!(
            small.get_or_insert_with_hint(&mut old, natural[0], || 9),
            (&mut 0, false)
        );
        assert_eq!(small.cost.take(), (0, 0));
        for (i, key) in natural.iter().enumerate().skip(1) {
            let mut old = before;
            assert_eq!(
                small.get_or_insert_with_hint(&mut old, *key, || 0),
                (&mut { i }, false)
            );
        }
        // Keys in the overflow are found past a hint too, and through it.
        const KEYS: u64 = 100;
        let colliding: Vec<B256> = (0..KEYS)
            .map(|i| key_with_fold(unmix((i << 32) | 0x77), 3))
            .collect();
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(KEYS as usize);
        let mut hint = 0;
        for (i, key) in colliding.iter().enumerate() {
            assert_eq!(
                table.get_or_insert_with_hint(&mut hint, *key, || i),
                (&mut { i }, true)
            );
        }
        for (i, key) in colliding.iter().enumerate().rev() {
            assert_eq!(
                table.get_or_insert_with_hint(&mut hint, *key, || 0),
                (&mut { i }, false)
            );
        }
        assert_eq!(table.overflow.len(), KEYS as usize - MAX_PROBES);
        // A hint into an emptied table finds nothing there.
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(400);
        let mut hint = 0;
        for (i, key) in natural.iter().enumerate() {
            table.get_or_insert_with_hint(&mut hint, *key, || i);
        }
        table.get_or_insert_with_hint(&mut hint, natural[299], || 0);
        assert_eq!(table.entry(hint as u32), Some((&natural[299], &299)));
        table.clear();
        assert_eq!(
            table.get_or_insert_with_hint(&mut hint, natural[299], || 5),
            (&mut 5, true)
        );
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn hash_table_clear_empties_at_the_cost_of_its_keys() {
        // Natural keys and keys colliding under the mix, some of them in the overflow.
        let mut keys = natural_keys(0..300);
        keys.extend((0..60u64).map(|i| key_with_fold(unmix((i << 32) | 0x99), 5)));
        // Few keys for the slots: cleared key by key.
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(4 * keys.len());
        assert!(table.capacity() >= keys.len());
        for round in 0..3 {
            for (i, key) in keys.iter().enumerate() {
                assert!(table.get_or_insert_with(*key, || i + round).1);
            }
            assert!(!table.overflow.is_empty());
            table.cost.take();
            table.clear();
            let (probes, overflow) = table.cost.take();
            assert!(probes <= keys.len() * MAX_PROBES, "{probes} probes");
            assert!(probes > 0, "cleared key by key");
            assert_eq!(overflow, 0);
            assert!(table.is_empty());
            assert!(vacant(&table), "round {round}");
            assert!(keys.iter().all(|key| table.get(key).is_none()));
        }
        // A table that grew, its slots mostly used, is reset slot by slot.
        let mut grown: HashTable<B256, usize> = HashTable::with_capacity(2);
        for (i, key) in keys.iter().enumerate() {
            grown.insert(*key, i);
        }
        grown.cost.take();
        grown.clear();
        assert_eq!(grown.cost.take(), (0, 0));
        assert!(grown.is_empty() && vacant(&grown));
        assert_eq!(grown.get_or_insert_with(keys[0], || 7), (&mut 7, true));
        assert_eq!(grown.find(&keys[0]), Some(0));
    }

    #[test]
    fn hash_table_insert_replaces_and_reports_the_old_value() {
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(4);
        let key = B256([9; 32]);
        assert!(table.is_empty());
        assert_eq!(table.insert(key, 1), None);
        assert_eq!(table.insert(key, 2), Some(1));
        assert_eq!(table.get(&key), Some(&2));
        assert!(table.contains_key(&key));
        assert!(!table.contains_key(&B256::ZERO));
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn hash_table_entries_keep_their_order_and_index_through_growth() {
        let keys = natural_keys(0..1000);
        let mut table: HashTable<B256, usize, u32> = HashTable::with_capacity(0);
        for (i, key) in keys.iter().enumerate() {
            table.insert(*key, i);
        }
        assert!(table.slots.len() >= 2000);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(table.find(key), Some(i as u32));
            assert_eq!(table.entry(i as u32), Some((key, &i)));
        }
        *table.value_mut(7).unwrap() = 70;
        assert_eq!(table.get(&keys[7]), Some(&70));
        assert_eq!(table.entry(1000), None);
        assert_eq!(table.value_mut(1000), None);
    }

    #[test]
    fn hash_table_iterates_its_entries_in_index_order() {
        let keys = natural_keys(0..300);
        let mut table: HashTable<B256, usize> = HashTable::with_capacity(4);
        for (i, key) in keys.iter().enumerate() {
            table.insert(*key, i);
        }
        table.insert(keys[5], 500);
        let entries: Vec<_> = table.iter().map(|(key, value)| (*key, *value)).collect();
        assert_eq!(entries.len(), 300);
        for (i, (key, value)) in entries.iter().enumerate() {
            assert_eq!(table.entry(i as u32), Some((key, value)));
            assert_eq!(*value, if i == 5 { 500 } else { i });
        }
        assert_eq!(HashTable::<B256, usize>::with_capacity(0).iter().count(), 0);
    }

    /// Appending items and placing them gives the table inserting them in turn gives: the same
    /// entries at the same indexes, the same lookups, with duplicates dropped and every later
    /// item moved down, reported to the caller; colliding keys in the overflow, a presized store
    /// and more items than the capacity included.
    #[test]
    fn hash_table_appended_then_placed_items_answer_as_inserted_ones() {
        type Flat = HashTable<B256, usize, u32, crate::chunks::Presized<Entry<B256, usize>>>;
        let mut keys = natural_keys(0..300);
        keys.extend((0..60).map(|salt| key_with_fold(0x5eed, salt)));
        // Copies of earlier keys, between and after the others.
        let mut items: Vec<(B256, usize)> = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            items.push((*key, i));
            if i % 5 == 0 {
                items.push((keys[i / 2], 10_000 + i));
            }
        }
        items.extend(keys.iter().take(40).map(|key| (*key, 20_000)));
        for capacity in [0usize, 8, items.len(), 4 * items.len()] {
            let mut inserted: Flat = HashTable::with_capacity(capacity);
            let mut fate = Vec::new();
            for (key, value) in &items {
                let len = inserted.len() as u32;
                fate.push(inserted.insert_if_absent(*key, || *value).then_some(len));
            }
            let mut reported = vec![Some(u32::MAX); items.len()];
            let placed: Flat = HashTable::appending(capacity, items.iter().copied()).place(
                |position, index, value| {
                    assert_eq!(*value, items[position as usize].1);
                    reported[position as usize] = index;
                },
            );
            for (position, fate) in fate.iter().enumerate() {
                let expected = match fate {
                    Some(index) if *index == position as u32 => Some(u32::MAX),
                    other => *other,
                };
                assert_eq!(
                    reported[position], expected,
                    "capacity {capacity} item {position}"
                );
            }
            assert_eq!(placed.len(), inserted.len());
            assert!(placed.iter().eq(inserted.iter()), "capacity {capacity}");
            for key in &keys {
                assert_eq!(placed.find_entry(key), inserted.find_entry(key));
            }
            assert!(placed.get(&key_with_fold(0x5eed, 999)).is_none());
            // At most half the slots hold an entry: the placement sized them.
            assert!(placed.in_slots * 2 <= placed.slots.len());
        }
    }

    /// A table whose entries sit in a presized store answers every operation as one in chunks,
    /// with keys past its room, colliding keys in the overflow, growth and a clear.
    #[test]
    fn hash_table_with_a_presized_store_answers_as_one_with_chunks() {
        type Flat = HashTable<B256, usize, u32, crate::chunks::Presized<Entry<B256, usize>>>;
        for room in [0usize, 5, 64] {
            let mut chunked: HashTable<B256, usize, u32> = HashTable::with_capacity(room);
            let mut flat: Flat = HashTable::with_capacity(room);
            let mut keys = natural_keys(0..400);
            // Keys sharing a home, so some go to the overflow.
            keys.extend((0..40).map(|salt| key_with_fold(0x5eed, salt)));
            for round in 0..2 {
                for (i, key) in keys.iter().enumerate() {
                    let value = 1000 * round + i;
                    assert_eq!(
                        chunked.insert(*key, value),
                        flat.insert(*key, value),
                        "room {room}"
                    );
                    if i % 7 == 0 {
                        assert_eq!(
                            chunked.insert_if_absent(*key, || 1),
                            flat.insert_if_absent(*key, || 1)
                        );
                    }
                }
                assert_eq!(chunked.len(), flat.len());
                for (i, key) in keys.iter().enumerate() {
                    assert_eq!(
                        chunked.find_entry(key),
                        flat.find_entry(key),
                        "room {room} key {i}"
                    );
                    let home = key.home();
                    assert_eq!(
                        chunked.find_entry_in_place(home, |held| held == key, || *key),
                        flat.find_entry_in_place(home, |held| held == key, || *key)
                    );
                    if let (Some(a), Some(b)) =
                        (chunked.value_mut(i as u32), flat.value_mut(i as u32))
                    {
                        *a += 3;
                        *b += 3;
                    }
                }
                for i in 0..chunked.len() as u32 + 2 {
                    assert_eq!(chunked.entry(i), flat.entry(i));
                }
                assert!(chunked.iter().eq(flat.iter()));
                chunked.clear();
                flat.clear();
                assert!(flat.is_empty() && flat.get(&keys[0]).is_none());
            }
        }
    }

    #[test]
    fn hash_table_slots_hold_the_entry_and_the_wide_ones_part_of_the_mix() {
        let mixed = 0xabcd_ef01_2345_6789;
        let wide = <u64 as Slot>::of(41, mixed);
        assert_eq!(wide.entry(), Some(41));
        assert!(wide.may_hold(mixed));
        assert!(
            wide.may_hold(mixed ^ 0xffff),
            "the low half picks the home slot"
        );
        assert!(!wide.may_hold(mixed ^ (1 << 40)));
        let narrow = <u32 as Slot>::of(41, mixed);
        assert_eq!(narrow.entry(), Some(41));
        assert!(narrow.may_hold(0));
        assert_eq!(<u64 as Slot>::VACANT.entry(), None);
        assert_eq!(<u32 as Slot>::VACANT.entry(), None);
        assert_eq!(
            <u32 as Slot>::of(u32::MAX - 1, 0).entry(),
            Some(u32::MAX - 1)
        );
    }

    #[test]
    fn hash_table_a_fixed_table_never_grows_and_keeps_every_key() {
        let keys = natural_keys(0..1000);
        let mut table: HashTable<B256, usize> = HashTable::fixed(16);
        assert_eq!(table.capacity(), 16);
        for round in 0..2 {
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(table.insert(*key, i + round), None);
            }
            assert_eq!(table.slots.len(), 32, "never grown");
            assert_eq!(table.in_slots, 32, "every slot taken before the overflow");
            assert_eq!(table.overflow.len(), keys.len() - 32);
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(table.get(key), Some(&(i + round)));
            }
            assert!(
                natural_keys(1000..1100)
                    .iter()
                    .all(|key| table.get(key).is_none())
            );
            table.clear();
            assert!(table.is_empty() && vacant(&table));
            assert!(keys.iter().all(|key| table.get(key).is_none()));
        }
    }

    /// A table grown from its smallest size to 2^18 slots leaves, beyond what one presized for
    /// the same keys holds, only its old slot arrays: the slot's width a dead slot.
    fn grown_out_slots_cost_their_width<S: Slot>() {
        const SLOTS: usize = 1 << 18;
        let absent = natural_keys(1 << 40..(1 << 40) + 64);
        // Keys with homes of their own at every size, then the same after 1,000 keys of one
        // fold: one window holds 32 of those at every size and the overflow the rest, which
        // every growth empties and fills again.
        let spread = |i: u64| key_with_fold(unmix(i), 0);
        let natural: Vec<B256> = (0..(SLOTS / 2) as u64).map(spread).collect();
        let mut colliding: Vec<B256> = (0..1000)
            .map(|salt| key_with_fold(0x5eed, salt + 1))
            .collect();
        colliding.extend((0..(SLOTS / 2 - 1000) as u64).map(spread));
        for keys in [natural, colliding] {
            let leftover = crate::testing::grown_out_slots::<B256, [u64; 3], S>(
                &keys,
                |i| [i as u64; 3],
                &absent,
                SLOTS,
            );
            assert!(leftover.left <= leftover.bound, "{leftover:?}");
        }
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_with_8_byte_slots() {
        grown_out_slots_cost_their_width::<u64>();
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_with_4_byte_slots() {
        grown_out_slots_cost_their_width::<u32>();
    }
}
