//! The witness's two databases (execution-specs `witness_state.py:build_node_db`,
//! `build_code_db`): every state entry and every code keyed by its keccak, each entry
//! left where it lies in the input. Duplicates, unreferenced entries, any order and empty
//! entries are accepted. The two are separate tables, as the spec's are: a trie reference
//! resolves only against state entries and a code hash only against codes.

use alloc::vec;
use alloc::vec::Vec;
use core::mem::MaybeUninit;

use crypto::{Crypto, KECCAK_EMPTY, KeccakState};
use primitives::chunks::{Presized, Store};
use primitives::hash_table::Entry;
use primitives::{B256, HashTable, TableKey};

/// A witness table's key: an entry's keccak, homed on its own first little-endian word with no
/// fold and no mix (`TableKey::home`). A keccak output is uniform already, and the table's worst
/// case comes from its probe cap and overflow, not from the mix, which a prover can grind as
/// easily as the raw word. Only the witness's node table uses it; every other `B256` table keeps
/// the mix, the code table included (a code's keccak is uniform too, but its table is small, and
/// a home that collides there costs every call into that code a probe).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct KeccakKey(pub B256);

impl TableKey for KeccakKey {
    #[inline(always)]
    fn fold(&self) -> u64 {
        first_word(&self.0.0)
    }

    #[inline(always)]
    fn home(&self) -> u64 {
        first_word(&self.0.0)
    }
}

/// The first little-endian word of a hash: its home in the witness tables and its presence
/// filter bits.
#[inline(always)]
pub(crate) fn first_word(hash: &[u8; 32]) -> u64 {
    let (word, _) = hash.split_first_chunk::<8>().unwrap_or((&[0; 8], &[]));
    u64::from_le_bytes(*word)
}

/// A witness table's key that is its entry's keccak and nothing else, so the hashing writes it
/// straight into the key's place in the table's entry ([`table`]).
///
/// # Safety
///
/// `Self` has `B256`'s layout and holds nothing but that hash.
unsafe trait HashKey: TableKey + Copy {}

// SAFETY: the hash itself.
unsafe impl HashKey for B256 {}

// SAFETY: `repr(transparent)` over its one `B256`.
unsafe impl HashKey for KeccakKey {}

/// `key`'s place, as the hash it is.
#[inline(always)]
fn hash_place<K: HashKey>(key: &mut MaybeUninit<K>) -> &mut MaybeUninit<B256> {
    // SAFETY: `K` has `B256`'s layout ([`HashKey`]), and uninitialized storage of one is valid
    // as `MaybeUninit` of the other.
    unsafe { &mut *key.as_mut_ptr().cast::<MaybeUninit<B256>>() }
}

/// `key`, once `hash` is its place ([`hash_place`]) written: `None` if it is not that place.
#[inline(always)]
fn hashed<K: HashKey>(key: &mut MaybeUninit<K>, hash: *const B256) -> Option<&mut K> {
    // SAFETY: a `B256` written at the key's own place is the whole key ([`HashKey`]).
    core::ptr::eq(hash, key.as_ptr().cast()).then(|| unsafe { key.assume_init_mut() })
}

/// The node table's slot: an entry's index, the hash compared in the entry (one more load a
/// probe, half the index of 8-byte slots); 8-byte slots with the `node-index-8` feature.
#[cfg(not(feature = "node-index-8"))]
pub type NodeSlot = u32;
#[cfg(feature = "node-index-8")]
pub type NodeSlot = u64;

/// Every node a real trie references by hash is this long or longer (a shorter one is inlined,
/// and a secured leaf's path alone takes 33 bytes), so without a bound shorter entries are left
/// to growth.
const PRESIZED_MIN_LEN: usize = 32;

/// The most entries each table is presized for: a bound from the block that duplicate entries
/// cannot raise. Duplicates are accepted (`build_node_db` keys them by hash), and a `VarList`
/// element runs from its offset to the next one (`ssz::decode`), so each copy carries its own
/// bytes: a presize from the entries counted alone would let copies of one entry reserve a slot
/// each. Past the bound the tables grow, and a copy adds no entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WitnessBounds {
    pub nodes: usize,
    pub codes: usize,
}

impl WitnessBounds {
    /// No bound but the entries counted.
    pub const NONE: Self = Self {
        nodes: usize::MAX,
        codes: usize::MAX,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeEntry<'a> {
    pub(crate) bytes: &'a [u8],
    /// What a reach found the entry's node to be, its checked summary
    /// ([`crate::node::Arena`]), 0 until a reach first checks it.
    pub(crate) summary: u64,
}

/// The node table's entries sit in one array sized from the witness's entries ([`Presized`]):
/// every reach reads a node's entry, and the array spares each read the chunk's address.
type NodeTable<'a> =
    HashTable<KeccakKey, NodeEntry<'a>, NodeSlot, Presized<Entry<KeccakKey, NodeEntry<'a>>>>;
type CodeTable<'a> = HashTable<B256, &'a [u8]>;

pub struct WitnessIndex<'a> {
    nodes: NodeTable<'a>,
    codes: CodeTable<'a>,
    kept: KeptStates,
    /// The distinct state entries as long as a branch: the memos the arena presizes
    /// ([`WitnessIndex::branch_sized`]).
    branch_sized: usize,
}

/// A full branch's encoding is 532 bytes: `f9 02 11`, 16 references of 33 bytes and the empty
/// value. The index keeps the sponge states of entries of this length.
pub(crate) const FULL_BRANCH_LEN: usize = 532;

/// The states kept for each such entry: one after each of its three whole 136-byte blocks.
const KEPT_PER_ENTRY: usize = FULL_BRANCH_LEN / 136;

/// The shortest branch with no inline child in a secured trie: two references and 14 empty
/// slots, no value, a two-byte list header (`f8 51`). An extension is at most 68 bytes (a
/// 33-byte path and a reference) and a storage leaf at most 70; an account leaf can be longer.
const MIN_BRANCH_LEN: usize = 83;

/// The most entries whose states are kept: 13,500 times 600 bytes is 7.72 MiB, and with the slot
/// map's at most 256 KiB ([`KEPT_MAP_MAX`]) the kept states stay under 8 MiB an input. Past it,
/// full branches are hashed as every other entry.
const KEPT_ENTRIES_MAX: usize = 13_500;

/// The entry indexes the slot map covers: a witness of more entries keeps no full branch past
/// them. The cap is several times the entry count of a typical mainnet block's witness.
const KEPT_MAP_MAX: usize = 1 << 16;

/// The sponge states the index kept for full branches, for the post-state root to resume a
/// re-encoded branch from the state its unchanged leading blocks left
/// ([`WitnessIndex::keccak256_edited`]). Allocated at the first kept entry, zeroed: a fresh
/// zeroed allocation costs no fill on ZisK.
struct KeptStates {
    /// Each kept entry's states, in the order kept.
    states: Vec<[KeccakState; KEPT_PER_ENTRY]>,
    /// How many of `states` hold a kept entry's.
    used: usize,
    /// For each entry index below its length: 1 + its slot in `states`, or 0 for none.
    map: Vec<u32>,
    /// The entries the table counted, which bound both allocations.
    counted: usize,
    /// The slots of duplicates the table dropped, in order, which [`KeptStates::close_up`]
    /// closes once every entry is placed.
    freed: Vec<u32>,
}

impl KeptStates {
    fn new(counted: usize) -> Self {
        Self {
            states: Vec::new(),
            used: 0,
            map: Vec::new(),
            counted,
            freed: Vec::new(),
        }
    }

    /// Room, at the first full branch, entry `index`, for the entries from it on as far as the
    /// budget goes, so a witness without full branches allocates nothing. Both are zeroed
    /// allocations, which cost no fill on ZisK.
    #[cold]
    #[inline(never)]
    fn allocate(&mut self, index: usize) {
        let after = self.counted.saturating_sub(index).max(1);
        self.states = vec![[[0; 25]; KEPT_PER_ENTRY]; after.min(KEPT_ENTRIES_MAX)];
        self.map = vec![0; self.counted.min(KEPT_MAP_MAX)];
    }

    /// The hash of `entry`, a full branch at `position` in the witness list, written to `out`
    /// ([`Crypto::keccak256_keeping_entry`]), with its states written to the next free slot while
    /// there is one and the map covers `position`, and the slot given to that position. The
    /// position is the entry's index in the table unless an earlier entry was a duplicate:
    /// [`KeptStates::moved`] then moves the slot with the entry, or takes it from a duplicate,
    /// whose states no entry reads. In line: the hashing itself is out of line.
    #[inline(always)]
    fn keep<'o, C: Crypto>(
        &mut self,
        entry: &[u8],
        position: usize,
        crypto: &C,
        out: &'o mut MaybeUninit<B256>,
    ) -> &'o mut B256 {
        if self.states.is_empty() {
            self.allocate(position);
        }
        if position >= self.map.len() {
            self.cover(position);
        }
        match self.states.get_mut(self.used) {
            Some(states) if position < self.map.len() => {
                let (hash, count) = crypto.keccak256_keeping_entry(entry, states, out);
                if count == KEPT_PER_ENTRY
                    && let Some(slot) = self.map.get_mut(position)
                {
                    self.used += 1;
                    *slot = self.used as u32;
                }
                hash
            }
            _ => crypto.keccak256_entry(entry, out),
        }
    }

    /// Room in the map for `position`, up to [`KEPT_MAP_MAX`]: a list whose entries the table did
    /// not all count (short ones, without a bound) has positions past the count.
    #[cold]
    #[inline(never)]
    fn cover(&mut self, position: usize) {
        if position < KEPT_MAP_MAX {
            let len = (position + 1).max(2 * self.map.len()).min(KEPT_MAP_MAX);
            self.map.resize(len, 0);
        }
    }

    /// Takes back the slot [`KeptStates::keep`] gave entry `index` last, a duplicate the table
    /// did not take.
    #[inline(always)]
    fn unkeep(&mut self, index: usize) {
        if let Some(slot) = self.map.get_mut(index)
            && *slot != 0
            && *slot as usize == self.used
        {
            *slot = 0;
            self.used -= 1;
        }
    }

    /// The entry at `position` moved to index `index`, or was a duplicate the table dropped
    /// (`None`): its slot goes with it, or is freed.
    #[cold]
    #[inline(never)]
    fn moved(&mut self, position: u32, index: Option<u32>) {
        let Some(slot) = self.map.get_mut(position as usize).map(core::mem::take) else {
            return;
        };
        match index {
            Some(index) => {
                if let Some(to) = self.map.get_mut(index as usize) {
                    *to = slot;
                }
            }
            None => {
                if let Some(freed) = slot.checked_sub(1) {
                    self.freed.push(freed);
                }
            }
        }
    }

    /// Closes up the slots of dropped duplicates, so that the slots in use are the first
    /// `used`, in the order their entries went in, as if no duplicate had taken one.
    #[cold]
    #[inline(never)]
    fn close_up(&mut self) {
        let Some(&first) = self.freed.first() else {
            return;
        };
        // The freed slots ascend: slots are taken, and freed, in the entries' order.
        let mut write = first as usize;
        for read in first as usize..self.used {
            if self.freed.binary_search(&(read as u32)).is_ok() {
                continue;
            }
            self.states.copy_within(read..read + 1, write);
            write += 1;
        }
        for slot in &mut self.map {
            if let Some(at) = slot.checked_sub(1) {
                let below = self.freed.partition_point(|&freed| freed < at);
                *slot -= below as u32;
            }
        }
        self.used = write;
        self.freed.clear();
    }

    /// The states kept for entry `index`, if any.
    #[inline(always)]
    fn of(&self, index: u32) -> Option<&[KeccakState; KEPT_PER_ENTRY]> {
        let slot = self.map.get(index as usize)?.checked_sub(1)?;
        self.states.get(slot as usize)
    }
}

impl<'a> WitnessIndex<'a> {
    /// Hashes every non-empty entry once; an empty entry is keyed by `keccak("")` without
    /// hashing.
    pub fn build<S, K, C>(state: S, codes: K, crypto: &C) -> Self
    where
        S: Iterator<Item = &'a [u8]> + Clone,
        K: Iterator<Item = &'a [u8]> + Clone,
        C: Crypto,
    {
        Self::build_within(state, codes, WitnessBounds::NONE, crypto)
    }

    /// [`WitnessIndex::build`] with each table presized for at most `bounds`' entries.
    pub fn build_within<S, K, C>(state: S, codes: K, bounds: WitnessBounds, crypto: &C) -> Self
    where
        S: Iterator<Item = &'a [u8]> + Clone,
        K: Iterator<Item = &'a [u8]> + Clone,
        C: Crypto,
    {
        crypto::profile_scope!(WitnessIndex);
        let mut kept = KeptStates::new(0);
        let mut branch_sized = 0;
        let nodes = table(
            state,
            bounds.nodes,
            crypto,
            KeccakKey,
            |bytes| NodeEntry { bytes, summary: 0 },
            |node| node.bytes.len() >= MIN_BRANCH_LEN,
            Some(&mut kept),
            Some(&mut branch_sized),
        );
        Self {
            nodes,
            codes: table(
                codes,
                bounds.codes,
                crypto,
                |hash| hash,
                |bytes| bytes,
                |_| false,
                None,
                None,
            ),
            kept,
            branch_sized,
        }
    }

    /// The index of no entry: what a decoded node keeps without a tie to the witness.
    pub(crate) fn empty() -> Self {
        Self {
            nodes: NodeTable::with_capacity(0),
            codes: CodeTable::with_capacity(0),
            kept: KeptStates::new(0),
            branch_sized: 0,
        }
    }

    /// The keccak of `data`, a re-encoding of state entry `index`: resumed from the sponge state
    /// the index kept after the leading blocks `data` still shares with the entry, which
    /// `keccak256_resumed` compares itself; hashed whole when the index kept none for it. Only a
    /// full branch's length is looked up, out of line, so every other node costs one compare.
    #[inline(always)]
    pub(crate) fn keccak256_edited<C: Crypto>(&self, index: u32, data: &[u8], crypto: &C) -> B256 {
        if data.len() == FULL_BRANCH_LEN {
            self.keccak256_kept(index, data, crypto)
        } else {
            crypto.keccak256(data)
        }
    }

    /// The keccak of a re-encoding of state entry `index`, whose bytes are `original`, with its
    /// first `blocks` whole 136-byte blocks the entry's own and `rest` the bytes after them:
    /// resumed from the state the index kept after those blocks, with no compare
    /// ([`Crypto::keccak256_resumed_after`]), or hashed in two parts when it kept none.
    #[inline(never)]
    pub(crate) fn keccak256_edited_after<C: Crypto>(
        &self,
        index: u32,
        original: &[u8],
        blocks: usize,
        rest: &[u8],
        crypto: &C,
    ) -> B256 {
        let kept = self.kept.of(index).map_or(&[][..], |kept| &kept[..]);
        crypto.keccak256_resumed_after(original, blocks, rest, kept)
    }

    #[inline(never)]
    fn keccak256_kept<C: Crypto>(&self, index: u32, data: &[u8], crypto: &C) -> B256 {
        match (self.kept.of(index), self.nodes.entry(index)) {
            (Some(kept), Some((_, entry))) => crypto.keccak256_resumed(data, entry.bytes, kept),
            _ => crypto.keccak256(data),
        }
    }

    /// The state entry whose keccak is `hash`.
    #[inline]
    pub fn node(&self, hash: &B256) -> Option<&'a [u8]> {
        self.node_in_place(&hash.0).map(|(_, entry)| entry.bytes)
    }

    /// The code whose keccak is `hash`.
    #[inline]
    pub fn code(&self, hash: &B256) -> Option<&'a [u8]> {
        self.codes.get(hash).copied()
    }

    /// Distinct state entries.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Distinct state entries at least as long as a branch with no inline child
    /// ([`MIN_BRANCH_LEN`]), each of which may be a branch the arena gives a memo at its check.
    pub(crate) fn branch_sized(&self) -> usize {
        self.branch_sized
    }

    /// Distinct codes.
    pub fn code_count(&self) -> usize {
        self.codes.len()
    }

    /// The entries the node and code tables hold without growing.
    pub fn capacities(&self) -> (usize, usize) {
        (self.nodes.capacity(), self.codes.capacity())
    }

    /// The state entry whose keccak is `hash`, and its index.
    #[inline]
    pub(crate) fn node_entry(&self, hash: &B256) -> Option<(u32, NodeEntry<'a>)> {
        self.node_in_place(&hash.0)
    }

    /// [`WitnessIndex::node_entry`] of a hash given where it lies, a reference in a node's
    /// encoding: compared in place, never copied into a key, unless the probe window is full.
    #[inline(always)]
    pub(crate) fn node_in_place(&self, hash: &[u8; 32]) -> Option<(u32, NodeEntry<'a>)> {
        self.node_homed(first_word(hash), hash)
    }

    /// [`WitnessIndex::node_in_place`] with the hash's first word already read.
    #[inline(always)]
    pub(crate) fn node_homed(&self, word: u64, hash: &[u8; 32]) -> Option<(u32, NodeEntry<'a>)> {
        let (index, entry) = self.nodes.find_entry_in_place(
            word,
            |key| key.0.0 == *hash,
            || KeccakKey(B256(*hash)),
        )?;
        Some((index, *entry))
    }

    /// The keccak of state entry `index`.
    #[inline]
    pub(crate) fn node_hash(&self, index: u32) -> Option<B256> {
        self.nodes.entry(index).map(|(key, _)| key.0)
    }

    /// [`WitnessIndex::node_hash`] where it lies.
    #[inline]
    pub(crate) fn node_hash_ref(&self, index: u32) -> Option<&B256> {
        self.nodes.entry(index).map(|(key, _)| &key.0)
    }

    /// State entry `index`'s bytes and summary.
    #[inline(always)]
    pub(crate) fn entry(&self, index: u32) -> Option<NodeEntry<'a>> {
        self.nodes.entry(index).map(|(_, entry)| *entry)
    }

    /// Records state entry `index`'s checked summary.
    #[inline(always)]
    pub(crate) fn set_summary(&mut self, index: u32, summary: u64) -> Option<()> {
        self.nodes.value_mut(index)?.summary = summary;
        Some(())
    }
}

/// The table of `entries` by keccak, presized for its entries, at most `bound`. Under a bound
/// every entry counts, and their number is the iterator's when it knows it, as the input's lists
/// do, so the entries are not walked twice: the bound caps what copies of short entries reserve.
/// Without one, only entries of at least [`PRESIZED_MIN_LEN`] bytes count. Every entry is hashed
/// and appended first, then placed ([`HashTable::appending`]): a duplicate, whose bytes are the
/// same, is dropped there, after its states were kept.
#[allow(clippy::too_many_arguments)]
fn table<'a, I, K, V, S, E, C>(
    entries: I,
    bound: usize,
    crypto: &C,
    key: impl Fn(B256) -> K,
    value: impl Fn(&'a [u8]) -> V,
    counts: impl Fn(&V) -> bool,
    mut kept: Option<&mut KeptStates>,
    count: Option<&mut usize>,
) -> HashTable<K, V, S, E>
where
    I: Iterator<Item = &'a [u8]> + Clone,
    K: HashKey,
    V: Copy,
    S: primitives::Slot,
    E: Store<Entry<K, V>>,
    C: Crypto,
{
    let counted = match entries.size_hint() {
        (low, Some(high)) if low == high && bound != usize::MAX => low,
        _ => entries
            .clone()
            .filter(|entry| entry.len() >= PRESIZED_MIN_LEN)
            .count(),
    };
    if let Some(kept) = kept.as_deref_mut() {
        *kept = KeptStates::new(counted);
    }
    // The list's length, when its iterator knows it.
    let listed = match entries.size_hint() {
        (low, Some(high)) if low == high => Some(low),
        _ => None,
    };
    // The distinct entries `counts` holds for.
    let mut sized = 0usize;
    let table = if listed.is_some_and(|listed| listed <= counted.min(bound)) {
        // Every entry fits the presize, which the table pays for anyway: all are hashed and
        // appended, then placed, so the two loops each keep their own state in registers.
        // Each entry's hash is written straight into its key's place in the table
        // ([`HashTable::appending_in_place`]), by an entry flavour of the hashing that keeps no
        // memo: a witness entry is hashed once.
        let mut items = entries.enumerate();
        let appended = HashTable::appending_in_place(counted, |key_slot, value_slot| {
            let (position, entry) = items.next()?;
            let full = entry.len() == FULL_BRANCH_LEN;
            let place = hash_place(key_slot);
            // A full branch's states are kept for the post-state root, while there is room.
            let hash: *const B256 = match kept.as_deref_mut() {
                Some(kept) if full => kept.keep(entry, position, crypto, place),
                _ if entry.is_empty() => place.write(KECCAK_EMPTY),
                _ => crypto.keccak256_entry(entry, place),
            };
            let key = hashed(key_slot, hash)?;
            let written = value_slot.write(value(entry));
            sized += usize::from(counts(written));
            Some((key, written))
        });
        let table = appended.place(|position, index, value| {
            if index.is_none() && counts(value) {
                sized -= 1;
            }
            if let Some(kept) = kept.as_deref_mut() {
                kept.moved(position, index);
            }
        });
        if let Some(kept) = kept.as_deref_mut() {
            kept.close_up();
        }
        table
    } else {
        // More entries than the presize, which only copies or short entries bring: one at a
        // time, so a copy takes no entry and gives its states' slot back.
        let mut table = HashTable::with_capacity(counted.min(bound));
        for entry in entries {
            let full = entry.len() == FULL_BRANCH_LEN;
            let index = table.len();
            let mut out = MaybeUninit::uninit();
            let hash = match kept.as_deref_mut() {
                Some(kept) if full => *kept.keep(entry, index, crypto, &mut out),
                _ if entry.is_empty() => KECCAK_EMPTY,
                _ => crypto.keccak256(entry),
            };
            if table.insert_if_absent(key(hash), || value(entry)) {
                sized += usize::from(counts(&value(entry)));
            } else if full && let Some(kept) = kept.as_deref_mut() {
                kept.unkeep(index);
            }
        }
        table
    };
    if let Some(count) = count {
        *count = sized;
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;

    /// A full branch whose 16 references are hashes of `seed` and the slot.
    fn full_branch(seed: u8) -> Vec<u8> {
        let mut branch = vec![0xf9, 0x02, 0x11];
        for slot in 0..16u8 {
            branch.push(0xa0);
            branch.extend_from_slice(&HostCrypto.keccak256(&[seed, slot]).0);
        }
        branch.push(0x80);
        assert_eq!(branch.len(), FULL_BRANCH_LEN);
        branch
    }

    /// The states `HostCrypto` keeps for `entry`.
    fn states_of_host(entry: &[u8]) -> [KeccakState; KEPT_PER_ENTRY] {
        let mut kept = [[0; 25]; KEPT_PER_ENTRY];
        let (_, count) = HostCrypto.keccak256_keeping(entry, &mut kept);
        assert_eq!(count, KEPT_PER_ENTRY);
        kept
    }

    #[test]
    fn the_index_keeps_each_full_branch_once_and_a_duplicate_takes_no_slot() {
        let (first, second, third) = (full_branch(1), full_branch(2), full_branch(3));
        let short = vec![0xc2, 0x80, 0x80];
        let state: Vec<&[u8]> = vec![&first, &short, &first, &second, &first, &third];
        let index = WitnessIndex::build(state.iter().copied(), [].iter().copied(), &HostCrypto);
        assert_eq!(index.node_count(), 4);
        for entry in [&first, &second, &third] {
            let (at, _) = index.node_entry(&HostCrypto.keccak256(entry)).unwrap();
            assert_eq!(
                index.kept.of(at),
                Some(&states_of_host(entry)),
                "entry {at}"
            );
        }
        let (short_at, _) = index.node_entry(&HostCrypto.keccak256(&short)).unwrap();
        assert_eq!(index.kept.of(short_at), None);
        assert_eq!(index.kept.used, 3);
    }

    /// The same on the appending path, every entry a full branch: a duplicate's states are
    /// dropped and the slots closed up, each later entry moving its slot down with it.
    #[test]
    fn appended_full_branches_keep_their_states_past_a_duplicate() {
        let (first, second, third) = (full_branch(1), full_branch(2), full_branch(3));
        let state: Vec<&[u8]> = vec![&first, &first, &second, &first, &third, &second];
        let index = WitnessIndex::build(state.iter().copied(), [].iter().copied(), &HostCrypto);
        assert_eq!(index.node_count(), 3);
        assert_eq!(index.branch_sized(), 3);
        for (entry, expected) in [(&first, 0), (&second, 1), (&third, 2)] {
            let (at, _) = index.node_entry(&HostCrypto.keccak256(entry)).unwrap();
            assert_eq!(at, expected);
            assert_eq!(
                index.kept.of(at),
                Some(&states_of_host(entry)),
                "entry {at}"
            );
        }
        assert_eq!(index.kept.used, 3);
        assert!(index.kept.freed.is_empty());
    }

    #[test]
    fn an_edited_full_branch_hashes_as_its_bytes_whatever_slot_changed() {
        let branches: Vec<Vec<u8>> = (0..4).map(full_branch).collect();
        let index = WitnessIndex::build(
            branches.iter().map(Vec::as_slice),
            [].iter().copied(),
            &HostCrypto,
        );
        for branch in &branches {
            let (at, _) = index.node_entry(&HostCrypto.keccak256(branch)).unwrap();
            assert!(index.kept.of(at).is_some());
            assert_eq!(
                index.keccak256_edited(at, branch, &HostCrypto),
                HostCrypto.keccak256(branch)
            );
            for slot in 0..16 {
                for first in [true, false] {
                    let mut edited = branch.clone();
                    let byte = 3 + 33 * slot + if first { 1 } else { 32 };
                    edited[byte] ^= 0xff;
                    assert_eq!(
                        index.keccak256_edited(at, &edited, &HostCrypto),
                        HostCrypto.keccak256(&edited),
                        "entry {at}, slot {slot}"
                    );
                }
            }
            // Another length, and an entry the index kept nothing for.
            let shorter = &branch[..FULL_BRANCH_LEN - 33];
            assert_eq!(
                index.keccak256_edited(at, shorter, &HostCrypto),
                HostCrypto.keccak256(shorter)
            );
            assert_eq!(
                index.keccak256_edited(u32::MAX, branch, &HostCrypto),
                HostCrypto.keccak256(branch)
            );
        }
    }

    #[test]
    fn past_the_budget_full_branches_are_hashed_and_keep_nothing() {
        let branches: Vec<Vec<u8>> = (0..KEPT_ENTRIES_MAX + 2)
            .map(|i| {
                let mut branch = full_branch(0);
                branch[4..12].copy_from_slice(&(i as u64).to_le_bytes());
                branch
            })
            .collect();
        let index = WitnessIndex::build(
            branches.iter().map(Vec::as_slice),
            [].iter().copied(),
            &HostCrypto,
        );
        assert_eq!(index.node_count(), branches.len());
        assert_eq!(index.kept.used, KEPT_ENTRIES_MAX);
        for (i, branch) in branches.iter().enumerate() {
            let (at, _) = index.node_entry(&HostCrypto.keccak256(branch)).unwrap();
            assert_eq!(
                index.kept.of(at).is_some(),
                i < KEPT_ENTRIES_MAX,
                "branch {i}"
            );
        }
    }

    fn build<'a>(state: &'a [&'a [u8]], codes: &'a [&'a [u8]]) -> WitnessIndex<'a> {
        WitnessIndex::build(state.iter().copied(), codes.iter().copied(), &HostCrypto)
    }

    #[test]
    fn entries_are_keyed_by_their_keccak_and_duplicates_collapse() {
        let state: [&[u8]; 4] = [b"node_aaa", b"node_bbb", b"node_aaa", b""];
        let codes: [&[u8]; 2] = [&[0x60, 0x00, 0x56], &[0x60, 0x00, 0x56]];
        let index = build(&state, &codes);
        assert_eq!(index.node_count(), 3);
        assert_eq!(index.code_count(), 1);
        let hash = HostCrypto.keccak256(b"node_aaa");
        assert_eq!(index.node(&hash), Some(&b"node_aaa"[..]));
        assert_eq!(index.node(&KECCAK_EMPTY), Some(&b""[..]));
        let code_hash = HostCrypto.keccak256(&[0x60, 0x00, 0x56]);
        assert_eq!(index.code(&code_hash), Some(&[0x60, 0x00, 0x56][..]));
        // Two databases: neither answers for the other's entries.
        assert_eq!(index.code(&hash), None);
        assert_eq!(index.node(&code_hash), None);
        assert_eq!(
            index.node_entry(&hash).map(|(_, entry)| entry.summary),
            Some(0)
        );
    }

    /// Keys sharing their first word, the node table's home, are told apart by the rest of the
    /// hash, in the probe window and in the overflow; the code table finds the same hashes.
    #[test]
    fn a_lookup_compares_the_whole_hash_not_its_first_word() {
        let key = |salt: u8| {
            let mut bytes = [salt; 32];
            bytes[..8].copy_from_slice(&0x5eed_u64.to_le_bytes());
            KeccakKey(B256(bytes))
        };
        let entries: Vec<Vec<u8>> = (0..60u8).map(|i| vec![i; 40]).collect();
        let mut nodes = NodeTable::with_capacity(8);
        let mut codes = CodeTable::with_capacity(8);
        for (i, entry) in entries.iter().enumerate() {
            let held = NodeEntry {
                bytes: entry,
                summary: 0,
            };
            nodes.insert(key(i as u8 + 1), held);
            codes.insert(key(i as u8 + 1).0, &entry[..]);
        }
        let index = WitnessIndex {
            nodes,
            codes,
            kept: KeptStates::new(0),
            branch_sized: 0,
        };
        for (i, entry) in entries.iter().enumerate() {
            let hash = key(i as u8 + 1).0;
            assert_eq!(index.node(&hash), Some(&entry[..]), "node {i}");
            assert_eq!(
                index.node_in_place(&hash.0).map(|(at, _)| at),
                Some(i as u32)
            );
            assert_eq!(index.code(&hash), Some(&entry[..]), "code {i}");
        }
        for salt in [0, 61, 200] {
            let absent = key(salt).0;
            assert_eq!(index.node(&absent), None);
            assert_eq!(index.code(&absent), None);
        }
    }

    /// A node's summary takes 8 bytes, so the node table's dense entries stay 24 bytes (56 with
    /// their key).
    #[test]
    fn the_summary_keeps_the_node_entrys_size() {
        assert_eq!(size_of::<NodeEntry<'_>>(), 24);
        assert_eq!(size_of::<(B256, NodeEntry<'_>)>(), 56);
        assert_eq!(size_of::<(KeccakKey, NodeEntry<'_>)>(), 56);
    }

    #[test]
    fn an_empty_witness_has_empty_databases() {
        let index = build(&[], &[]);
        assert_eq!(index.node_count(), 0);
        assert_eq!(index.code_count(), 0);
        assert_eq!(index.node(&KECCAK_EMPTY), None);
    }

    /// 40-byte entries, distinct by their first eight bytes.
    fn entries(range: core::ops::Range<u64>) -> Vec<Vec<u8>> {
        range
            .map(|i| {
                let mut entry = vec![0xee; 40];
                entry[..8].copy_from_slice(&i.to_le_bytes());
                entry
            })
            .collect()
    }

    /// The keys a table presized for `entries` entries holds.
    fn capacity_for(entries: usize) -> usize {
        HashTable::<KeccakKey, ()>::with_capacity(entries).capacity()
    }

    /// The index of `table`'s entries (nodes, or codes when `codes`), `copies` of them in all,
    /// each repeated in turn, within `bounds`.
    fn index_of<'a>(
        table: &'a [Vec<u8>],
        copies: usize,
        codes: bool,
        bounds: WitnessBounds,
    ) -> WitnessIndex<'a> {
        let entries: Vec<&[u8]> = table
            .iter()
            .cycle()
            .take(copies)
            .map(Vec::as_slice)
            .collect();
        let none: Vec<&[u8]> = Vec::new();
        let (state, code) = if codes {
            (&none, &entries)
        } else {
            (&entries, &none)
        };
        WitnessIndex::build_within(
            state.iter().copied(),
            code.iter().copied(),
            bounds,
            &HostCrypto,
        )
    }

    /// Duplicates up to the bound and past it leave the table presized at the bound; distinct
    /// entries past it grow the table; every entry resolves either way.
    fn presize_stays_at_the_bound(codes: bool) {
        let table_of = |index: &WitnessIndex<'_>| {
            let (nodes, code) = index.capacities();
            if codes { code } else { nodes }
        };
        let bound = 100;
        let bounds = if codes {
            WitnessBounds {
                nodes: 0,
                codes: bound,
            }
        } else {
            WitnessBounds {
                nodes: bound,
                codes: 0,
            }
        };
        let resolves = |index: &WitnessIndex<'_>, entries: &[Vec<u8>]| {
            entries.iter().all(|entry| {
                let hash = HostCrypto.keccak256(entry);
                let found = if codes {
                    index.code(&hash)
                } else {
                    index.node(&hash)
                };
                found == Some(&entry[..])
            })
        };
        let distinct = entries(0..40);
        for copies in [bound, 10 * bound] {
            let index = index_of(&distinct, copies, codes, bounds);
            assert_eq!(table_of(&index), capacity_for(bound), "{copies} entries");
            let count = if codes {
                index.code_count()
            } else {
                index.node_count()
            };
            assert_eq!(count, distinct.len());
            assert!(resolves(&index, &distinct));
        }
        let many = entries(0..300);
        let index = index_of(&many, many.len(), codes, bounds);
        assert!(table_of(&index) >= many.len());
        assert!(resolves(&index, &many));
        // Without a bound the entries counted size the table, copies included.
        let index = index_of(&distinct, 10 * bound, codes, WitnessBounds::NONE);
        assert_eq!(table_of(&index), capacity_for(10 * bound));
    }

    #[test]
    fn under_a_bound_every_entry_of_a_counted_list_presizes_the_table() {
        // 20 distinct entries under 32 bytes and 20 of 40 bytes.
        let mut state: Vec<Vec<u8>> = (0..20u8).map(|i| vec![0x01, i]).collect();
        state.extend(entries(0..20));
        let bounds = WitnessBounds {
            nodes: 100,
            codes: 0,
        };
        let build = |bounds| {
            WitnessIndex::build_within(
                state.iter().map(Vec::as_slice),
                [].iter().copied(),
                bounds,
                &HostCrypto,
            )
        };
        // An iterator that knows its length presizes for every entry under a bound, and for the
        // long ones without one; one that does not is counted, long ones only.
        let unknown = WitnessIndex::build_within(
            state.iter().map(Vec::as_slice).filter(|_| true),
            [].iter().copied(),
            bounds,
            &HostCrypto,
        );
        let cases = [
            (build(bounds), capacity_for(40)),
            (build(WitnessBounds::NONE), capacity_for(20)),
            (unknown, capacity_for(20)),
        ];
        for (index, capacity) in cases {
            assert!(index.capacities().0 >= capacity);
            assert_eq!(index.node_count(), state.len());
            for entry in &state {
                assert_eq!(index.node(&HostCrypto.keccak256(entry)), Some(&entry[..]));
            }
        }
        assert_eq!(build(bounds).capacities().0, capacity_for(40));
    }

    #[test]
    fn witness_presize_of_the_node_table_stays_at_its_bound_with_duplicates() {
        presize_stays_at_the_bound(false);
    }

    #[test]
    fn witness_presize_of_the_code_table_stays_at_its_bound_with_duplicates() {
        presize_stays_at_the_bound(true);
    }

    const SLOTS: usize = 1 << 18;

    /// Hashes with home slots of their own at every size (a keccak key's home is its first
    /// word), then the same after 1,000 hashes of one first word, which one probe window holds
    /// 32 of at every size and the overflow the rest: each ends a table at 2^18 slots.
    fn grown_keys() -> [Vec<KeccakKey>; 2] {
        let with_first_word = |first: u64, salt: u64| {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&first.to_le_bytes());
            bytes[8..16].copy_from_slice(&salt.to_le_bytes());
            bytes[16..24].copy_from_slice(&salt.to_le_bytes());
            KeccakKey(B256(bytes))
        };
        let spread = |i: u64| with_first_word(i, 0);
        let natural: Vec<KeccakKey> = (0..(SLOTS / 2) as u64).map(spread).collect();
        let mut colliding: Vec<KeccakKey> = (1..=1000u64)
            .map(|salt| with_first_word(0x5eed, salt))
            .collect();
        colliding.extend((0..(SLOTS / 2 - 1000) as u64).map(spread));
        [natural, colliding]
    }

    fn absent_keys() -> Vec<KeccakKey> {
        (0..64u64)
            .map(|i| KeccakKey(B256([i as u8 + 1; 32])))
            .collect()
    }

    /// [`grown_keys`] for the code table, keyed on a mixed `B256`: hashes with home slots of
    /// their own at every size, then the same after 1,000 hashes of one fold.
    fn grown_code_keys() -> [Vec<B256>; 2] {
        let with_fold = |fold: u64, salt: u64| {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&fold.to_le_bytes());
            bytes[8..16].copy_from_slice(&salt.to_le_bytes());
            bytes[16..24].copy_from_slice(&salt.to_le_bytes());
            B256(bytes)
        };
        let spread = |i: u64| with_fold(primitives::testing::unmix(i), 0);
        let natural: Vec<B256> = (0..(SLOTS / 2) as u64).map(spread).collect();
        let mut colliding: Vec<B256> = (1..=1000u64).map(|salt| with_fold(0x5eed, salt)).collect();
        colliding.extend((0..(SLOTS / 2 - 1000) as u64).map(spread));
        [natural, colliding]
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_in_the_witness_node_table() {
        assert_eq!(
            size_of::<NodeSlot>(),
            if cfg!(feature = "node-index-8") { 8 } else { 4 }
        );
        for keys in grown_keys() {
            let leftover = primitives::testing::grown_out_slots::<KeccakKey, NodeEntry<'_>, NodeSlot>(
                &keys,
                |i| NodeEntry {
                    bytes: &[],
                    summary: i as u64 | 3,
                },
                &absent_keys(),
                SLOTS,
            );
            assert!(leftover.left <= leftover.bound, "{leftover:?}");
        }
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_in_the_witness_code_table() {
        let bytes = vec![0u8; SLOTS];
        let absent: Vec<B256> = absent_keys().iter().map(|key| key.0).collect();
        for keys in grown_code_keys() {
            let leftover = primitives::testing::grown_out_slots::<B256, &[u8], u64>(
                &keys,
                |i| &bytes[i..],
                &absent,
                SLOTS,
            );
            assert!(leftover.left <= leftover.bound, "{leftover:?}");
        }
    }
}
