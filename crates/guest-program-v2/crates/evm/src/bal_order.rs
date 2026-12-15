//! The orders of the block access list's lists (`_build_from_builder`: accounts by address,
//! slots by slot, changes by index), found without comparing or moving whole elements. Sorting
//! the elements themselves compares them with ZisK's DMA memcmp and moves them with its DMA
//! memcpy at every step; here every address is ranked once among the list's distinct addresses,
//! each list is grouped by rank with a stable counting sort, and within an address slots are
//! ordered on integer words: first on 32 bits taken where the group's slots begin to differ,
//! then, only where those bits tie, on the whole slot.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use primitives::chunks::Store;
use primitives::hash_table::Entry;
use primitives::{Address, B256, HashTable};

/// Groups this short are ordered by insertion; past it, by their windows, and so are runs of
/// equal windows, so that no run costs quadratic time.
const SMALL: usize = 12;

/// Groups this long are first split by the 8 bits where their keys begin to differ: keys in a
/// few large clusters then cost a linear pass per cluster rather than a sort each, and past
/// this length a pass over 256 buckets costs less per key than sorting the windows.
const RADIX: usize = 32;

/// The bytes of `address` as big-endian words, the last 4 bytes in the high half of the third:
/// ordering the words orders the addresses.
pub(crate) fn address_words(address: &Address) -> [u64; 3] {
    let (chunks, tail) = address.0.as_chunks::<8>();
    let mut words = [0; 3];
    for (word, chunk) in words.iter_mut().zip(chunks) {
        *word = u64::from_be_bytes(*chunk);
    }
    let mut last = [0u8; 8];
    for (out, byte) in last.iter_mut().zip(tail) {
        *out = *byte;
    }
    if let Some(word) = words.get_mut(2) {
        *word = u64::from_be_bytes(last);
    }
    words
}

/// The bytes of `key` as big-endian words: ordering the words orders the keys.
pub(crate) fn slot_words(key: &B256) -> [u64; 4] {
    let mut words = [0; 4];
    for (word, chunk) in words.iter_mut().zip(key.0.as_chunks::<8>().0) {
        *word = u64::from_be_bytes(*chunk);
    }
    words
}

/// Ids for the list's addresses: an account's entry in the state's account table, which the
/// accounts read are walked by, so they cost no lookup; an address without an entry, which a
/// slot of an account never loaded can have, an id past those. Each address the list holds is
/// marked used, and only used ones are ranked.
///
/// Ids, ranks, positions and counts are machine words throughout: ZisK prices an aligned 8-byte
/// access at 16 or 18 and a 4-byte one at 122 or 193.
pub(crate) struct AddressIds<'t, V, E: Store<Entry<Address, V>>> {
    accounts: &'t HashTable<Address, V, u64, E>,
    /// The last address asked for and its id: a run of one address costs one key comparison
    /// each and no probe.
    last: Option<(Address, usize)>,
    /// The entry the last address found in the table was in.
    hint: u32,
    others: HashTable<Address, ()>,
    other_hint: usize,
    /// 1 for an id the list holds.
    used: Vec<usize>,
}

impl<'t, V: Copy, E: Store<Entry<Address, V>>> AddressIds<'t, V, E> {
    pub(crate) fn new(accounts: &'t HashTable<Address, V, u64, E>) -> Self {
        Self {
            accounts,
            last: None,
            hint: u32::MAX,
            others: HashTable::with_capacity(0),
            other_hint: usize::MAX,
            used: vec![0; accounts.len()],
        }
    }

    /// Marks the account of entry `entry` as one of the list's.
    pub(crate) fn mark(&mut self, entry: usize) -> Option<()> {
        *self.used.get_mut(entry)? = 1;
        Some(())
    }

    /// The id of the account table's entry `entry`, the one [`AddressIds::id`] gives its
    /// address, marked used; `None` past the table.
    pub(crate) fn id_of_entry(&mut self, entry: u32) -> Option<usize> {
        let id = entry as usize;
        self.mark(id)?;
        Some(id)
    }

    /// The id of `address`, marked used; `None` for more addresses than ids.
    pub(crate) fn id(&mut self, address: &Address) -> Option<usize> {
        if let Some((last, id)) = &self.last
            && last == address
        {
            return Some(*id);
        }
        let id = self.lookup(address)?;
        self.mark(id)?;
        self.last = Some((*address, id));
        Some(id)
    }

    fn lookup(&mut self, address: &Address) -> Option<usize> {
        let found = match self.accounts.entry(self.hint) {
            Some((key, _)) if key == address => Some(self.hint),
            _ => self.accounts.find(address),
        };
        if let Some(entry) = found {
            self.hint = entry;
            return Some(entry as usize);
        }
        self.others
            .get_or_insert_with_hint(&mut self.other_hint, *address, || ());
        let id = self.accounts.len().checked_add(self.other_hint)?;
        if id == self.used.len() {
            self.used.push(0);
        }
        Some(id)
    }

    fn address(&self, id: usize) -> Option<&Address> {
        let table = |id: usize| u32::try_from(id).ok();
        match id.checked_sub(self.accounts.len()) {
            None => self.accounts.entry(table(id)?).map(|(key, _)| key),
            Some(other) => self.others.entry(table(other)?).map(|(key, _)| key),
        }
    }

    /// The used addresses in order, and the rank of each used id among them.
    pub(crate) fn ranks(&self, scratch: &mut Vec<u64>) -> Option<(Vec<Address>, Vec<usize>)> {
        let mut used = Vec::new();
        let mut keys = Vec::new();
        for (id, _) in self.used.iter().enumerate().filter(|(_, used)| **used != 0) {
            used.push(id);
            keys.push(address_words(self.address(id)?));
        }
        let mut order: Vec<usize> = (0..used.len()).collect();
        sort_indices(&keys, &mut order, scratch)?;
        let mut ranks = vec![usize::MAX; self.used.len()];
        let mut addresses = Vec::with_capacity(order.len());
        for (rank, position) in order.iter().enumerate() {
            let id = *used.get(*position)?;
            *ranks.get_mut(id)? = rank;
            addresses.push(*self.address(id)?);
        }
        Some((addresses, ranks))
    }
}

/// The positions `0..ranks.len()` grouped by rank, increasing within a rank, and where each
/// rank's group starts: rank `r` holds `positions[starts[r]..starts[r + 1]]`. `None` for a rank
/// at or past `groups`.
pub(crate) fn group_by_rank(ranks: &[usize], groups: usize) -> Option<(Vec<usize>, Vec<usize>)> {
    let mut starts = vec![0usize; groups.checked_add(1)?];
    for rank in ranks {
        *starts.get_mut(rank.checked_add(1)?)? += 1;
    }
    let mut total = 0usize;
    for start in starts.iter_mut() {
        total += *start;
        *start = total;
    }
    let mut next = starts.clone();
    let mut positions = vec![0usize; ranks.len()];
    for (position, rank) in ranks.iter().enumerate() {
        let at = next.get_mut(*rank)?;
        *positions.get_mut(*at)? = position;
        *at += 1;
    }
    Some((positions, starts))
}

/// Rank `rank`'s group of [`group_by_rank`]'s positions.
pub(crate) fn group_mut<'a>(
    positions: &'a mut [usize],
    starts: &[usize],
    rank: usize,
) -> Option<&'a mut [usize]> {
    let start = *starts.get(rank)?;
    let end = *starts.get(rank.checked_add(1)?)?;
    positions.get_mut(start..end)
}

/// Orders `group`, indices of `keys`, by key, equal keys by index. A group in increasing index
/// order comes out as a stable sort by key would leave it. `None` for an index past `keys` or
/// past `u32::MAX`.
pub(crate) fn sort_indices<const W: usize>(
    keys: &[[u64; W]],
    group: &mut [usize],
    scratch: &mut Vec<u64>,
) -> Option<()> {
    if group.len() <= SMALL {
        return insertion(keys, group);
    }
    let first = *keys.get(*group.first()?)?;
    let mut diff = [0u64; W];
    for index in group.iter() {
        let key = keys.get(*index)?;
        for (bits, (word, base)) in diff.iter_mut().zip(key.iter().zip(&first)) {
            *bits |= word ^ base;
        }
    }
    let Some(word) = diff.iter().position(|bits| *bits != 0) else {
        // All keys equal: the index order stands.
        return Some(());
    };
    let shift = diff.get(word)?.leading_zeros();
    if group.len() >= RADIX {
        return split(keys, group, scratch, word, shift);
    }
    scratch.clear();
    for index in group.iter() {
        let lead = window(keys.get(*index)?, word, shift);
        scratch.push((u64::from(lead) << 32) | u64::from(u32::try_from(*index).ok()?));
    }
    scratch.sort_unstable();
    for (out, value) in group.iter_mut().zip(scratch.iter()) {
        *out = (*value as u32) as usize;
    }
    // Runs of equal windows, each still in index order, ordered past their window: a short
    // run by insertion, a long one by its own window, which starts at least 32 bits later
    // since its keys share these 32, so at most `2 * W` levels deep.
    let mut runs = Vec::new();
    let mut start = 0;
    while start < group.len() {
        let lead = scratch.get(start)? >> 32;
        let end = scratch
            .get(start..)?
            .iter()
            .position(|value| value >> 32 != lead)
            .map_or(group.len(), |run| start + run);
        if end - start > 1 {
            runs.push((start, end));
        }
        start = end;
    }
    for (start, end) in runs {
        sort_indices(keys, group.get_mut(start..end)?, scratch)?;
    }
    Some(())
}

/// Orders `group`, whose keys agree before bit `shift` of word `word`, by their next 8 bits,
/// in index order within each of the 256 buckets, then each bucket by [`sort_indices`]: its
/// keys share those 8 bits too, so its own first difference lies past them.
fn split<const W: usize>(
    keys: &[[u64; W]],
    group: &mut [usize],
    scratch: &mut Vec<u64>,
    word: usize,
    shift: u32,
) -> Option<()> {
    let digit = |index: usize| -> Option<usize> {
        Some((window(keys.get(index)?, word, shift) >> 24) as usize)
    };
    let mut ends = [0usize; 256];
    for index in group.iter() {
        *ends.get_mut(digit(*index)?)? += 1;
    }
    let mut total = 0usize;
    for end in ends.iter_mut() {
        let count = *end;
        *end = total;
        total += count;
    }
    // `ends` holds each bucket's start; placing the group in order leaves it at the ends.
    scratch.clear();
    scratch.resize(group.len(), 0);
    for index in group.iter() {
        let at = ends.get_mut(digit(*index)?)?;
        *scratch.get_mut(*at)? = *index as u64;
        *at += 1;
    }
    for (out, index) in group.iter_mut().zip(scratch.iter()) {
        *out = *index as usize;
    }
    let mut start = 0;
    for end in ends {
        if end - start > 1 {
            sort_indices(keys, group.get_mut(start..end)?, scratch)?;
        }
        start = end;
    }
    Some(())
}

/// The 32 bits of `key` from bit `shift` of word `word` on, past the last word as zeros.
fn window<const W: usize>(key: &[u64; W], word: usize, shift: u32) -> u32 {
    let high = key.get(word).copied().unwrap_or(0);
    let low = key.get(word + 1).copied().unwrap_or(0);
    let bits = match shift {
        0 => high,
        _ => (high << shift) | (low >> (64 - shift)),
    };
    (bits >> 32) as u32
}

fn insertion<const W: usize>(keys: &[[u64; W]], run: &mut [usize]) -> Option<()> {
    if let Some(first) = run.first() {
        keys.get(*first)?;
    }
    for sorted in 1..run.len() {
        let current = *run.get(sorted)?;
        let key = keys.get(current)?;
        let mut at = sorted;
        while at > 0 {
            let previous = *run.get(at - 1)?;
            if (keys.get(previous)?, previous) <= (key, current) {
                break;
            }
            *run.get_mut(at)? = previous;
            at -= 1;
        }
        *run.get_mut(at)? = current;
    }
    Some(())
}

/// Whether `key` is among `changed`, sorted, from `*from` on; moves `*from` past every smaller
/// key, so that sorted keys asked in order walk `changed` once.
#[inline]
pub(crate) fn merge_contains(
    keys: &[[u64; 4]],
    changed: &[usize],
    from: &mut usize,
    key: &[u64; 4],
) -> bool {
    while let Some(index) = changed.get(*from) {
        match keys.get(*index).map(|other| other.cmp(key)) {
            Some(Ordering::Less) => *from += 1,
            Some(Ordering::Equal) => return true,
            _ => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// `group` ordered as a stable sort of its indices by key does.
    fn reference<const W: usize>(keys: &[[u64; W]], group: &[usize]) -> Vec<usize> {
        let mut sorted = group.to_vec();
        sorted.sort_by_key(|index| keys[*index]);
        sorted
    }

    fn check<const W: usize>(keys: &[[u64; W]], name: &str) {
        let mut scratch = Vec::new();
        let mut group: Vec<usize> = (0..keys.len()).collect();
        assert_eq!(
            sort_indices(keys, &mut group, &mut scratch),
            Some(()),
            "{name}"
        );
        assert_eq!(
            group,
            reference(keys, &(0..keys.len()).collect::<Vec<_>>()),
            "{name}"
        );
    }

    /// Key sets that defeat a window: duplicates, keys that share every bit but the last,
    /// keys equal in the 32 bits from the first difference but not past them (runs longer
    /// than `SMALL`), and the orders a sort meets first.
    fn cases<const W: usize>(seed: u64) -> Vec<(String, Vec<[u64; W]>)> {
        let mut state = seed;
        let random = |state: &mut u64| {
            let mut key = [0u64; W];
            for word in key.iter_mut() {
                *word = next(state);
            }
            key
        };
        let mut cases = Vec::new();
        for len in [
            0usize,
            1,
            2,
            3,
            SMALL,
            SMALL + 1,
            RADIX - 1,
            RADIX,
            100,
            2000,
        ] {
            let keys: Vec<_> = (0..len).map(|_| random(&mut state)).collect();
            let mut sorted = keys.clone();
            sorted.sort();
            let mut reversed = sorted.clone();
            reversed.reverse();
            cases.push((format!("random {len}"), keys));
            cases.push((format!("sorted {len}"), sorted));
            cases.push((format!("reversed {len}"), reversed));
        }
        // Sequential: only the last word's low bits differ.
        cases.push((
            "sequential".into(),
            (0..3000u64)
                .rev()
                .map(|i| {
                    let mut key = [0u64; W];
                    key[W - 1] = i;
                    key
                })
                .collect(),
        ));
        // Duplicates, few distinct values.
        cases.push((
            "duplicates".into(),
            (0..500)
                .map(|_| {
                    let mut key = [0u64; W];
                    key[0] = next(&mut state) % 4;
                    key
                })
                .collect(),
        ));
        cases.push(("all equal".into(), vec![[7u64; W]; 300]));
        // One key far above the rest makes the window the top 32 bits, which all the others
        // share: one run of every other key, past `SMALL`, ordered past the window.
        let mut tied: Vec<_> = (0..400)
            .map(|_| {
                let mut key = random(&mut state);
                key[0] &= 0xFFFF;
                key
            })
            .collect();
        tied.push([u64::MAX; W]);
        cases.push(("tied windows".into(), tied));
        // Runs just at and past `SMALL` of equal windows.
        for run in [SMALL, SMALL + 1, 2 * SMALL] {
            let mut keys = Vec::new();
            for group in 0..20u64 {
                for _ in 0..run {
                    let mut key = [0u64; W];
                    key[0] = group << 40;
                    key[W - 1] = next(&mut state);
                    keys.push(key);
                }
            }
            cases.push((format!("runs of {run}"), keys));
        }
        // The first difference across a word boundary.
        cases.push((
            "straddling".into(),
            (0..200)
                .map(|_| {
                    let mut key = [0u64; W];
                    key[0] = next(&mut state) & 0xF;
                    key[1] = next(&mut state);
                    key
                })
                .collect(),
        ));
        cases
    }

    #[test]
    fn indices_come_out_in_stable_key_order() {
        for (name, keys) in cases::<3>(1) {
            check(&keys, &name);
        }
        for (name, keys) in cases::<4>(2) {
            check(&keys, &name);
        }
    }

    #[test]
    fn a_subgroup_in_index_order_sorts_stably() {
        let mut state = 3;
        let keys: Vec<[u64; 4]> = (0..500)
            .map(|_| [0, 0, next(&mut state) % 7, next(&mut state) % 3])
            .collect();
        let group: Vec<usize> = (0..500).filter(|i| i % 3 != 0).collect();
        let mut sorted = group.clone();
        assert_eq!(sort_indices(&keys, &mut sorted, &mut Vec::new()), Some(()));
        assert_eq!(sorted, reference(&keys, &group));
    }

    #[test]
    fn an_index_past_the_keys_is_refused() {
        let keys = [[1u64; 4]; 3];
        assert_eq!(sort_indices(&keys, &mut [0, 5, 1], &mut Vec::new()), None);
        let many: Vec<usize> = (0..20).collect();
        assert_eq!(
            sort_indices(&keys, &mut many.clone(), &mut Vec::new()),
            None
        );
    }

    #[test]
    fn words_order_as_bytes() {
        let mut state = 4;
        let mut addresses: Vec<Address> = (0..300)
            .map(|i| {
                let mut bytes = [0u8; 20];
                for byte in bytes.iter_mut() {
                    *byte = next(&mut state) as u8;
                }
                // Shared prefixes of every length.
                for byte in bytes.iter_mut().take(i % 21) {
                    *byte = 0;
                }
                Address(bytes)
            })
            .collect();
        addresses.push(Address([0xff; 20]));
        addresses.push(Address([0; 20]));
        for a in &addresses {
            for b in addresses.iter().step_by(7) {
                assert_eq!(address_words(a).cmp(&address_words(b)), a.cmp(b));
            }
        }
        let slots: Vec<B256> = (0..200)
            .map(|i| {
                let mut bytes = [0u8; 32];
                for byte in bytes.iter_mut().skip(i % 33) {
                    *byte = next(&mut state) as u8;
                }
                B256(bytes)
            })
            .collect();
        for a in &slots {
            for b in slots.iter().step_by(5) {
                assert_eq!(slot_words(a).cmp(&slot_words(b)), a.cmp(b));
            }
        }
    }

    #[test]
    fn groups_by_rank_keep_position_order() {
        let mut state = 5;
        for (len, groups) in [
            (0, 0),
            (0, 3),
            (1, 1),
            (2, 2),
            (1000, 1),
            (1000, 37),
            (5000, 4000),
        ] {
            let ranks: Vec<usize> = (0..len)
                .map(|_| (next(&mut state) % groups.max(1) as u64) as usize)
                .collect();
            let (positions, starts) = group_by_rank(&ranks, groups).unwrap();
            assert_eq!(starts.len(), groups + 1);
            assert_eq!(starts.first(), Some(&0));
            assert_eq!(*starts.last().unwrap(), len);
            let mut expected: Vec<usize> = (0..len).collect();
            expected.sort_by_key(|position| ranks[*position]);
            assert_eq!(positions, expected, "{len} in {groups}");
            for rank in 0..groups {
                for position in &positions[starts[rank]..starts[rank + 1]] {
                    assert_eq!(ranks[*position], rank);
                }
            }
        }
        assert_eq!(group_by_rank(&[0, 3], 3), None);
    }

    /// Accounts of the table get their entry as id, others an id past them; only marked ones
    /// are ranked, in address order, whatever the table's order.
    #[test]
    fn ranks_order_the_used_addresses() {
        let mut state = 6;
        let pool: Vec<Address> = (0..60)
            .map(|i| {
                let mut bytes = [0u8; 20];
                bytes[19] = i as u8;
                if i % 2 == 0 {
                    bytes[0] = next(&mut state) as u8;
                }
                Address(bytes)
            })
            .collect();
        let mut accounts: HashTable<Address, u8> = HashTable::with_capacity(4);
        for address in pool.iter().step_by(3) {
            accounts.insert(*address, 0);
        }
        let mut ids = AddressIds::new(&accounts);
        let mut seen = Vec::new();
        ids.mark(1).unwrap();
        seen.push((*accounts.entry(1).unwrap().0, 1));
        for _ in 0..2000 {
            let address = pool[(next(&mut state) % 50) as usize];
            let id = ids.id(&address).unwrap();
            if let Some(entry) = accounts.find(&address) {
                assert_eq!(id, entry as usize);
            } else {
                assert!(id >= accounts.len());
            }
            seen.push((address, id));
        }
        let (addresses, ranks) = ids.ranks(&mut Vec::new()).unwrap();
        let mut expected: Vec<Address> = seen.iter().map(|(address, _)| *address).collect();
        expected.sort();
        expected.dedup();
        assert_eq!(addresses, expected);
        for (address, id) in seen {
            assert_eq!(addresses[ranks[id]], address);
        }
        assert_eq!(ids.mark(accounts.len() + 100), None);
    }

    #[test]
    fn merging_finds_exactly_the_changed_keys() {
        let mut state = 7;
        let keys: Vec<[u64; 4]> = (0..600)
            .map(|_| [0, 0, 0, next(&mut state) % 300])
            .collect();
        let mut reads: Vec<usize> = (0..300).collect();
        let mut changed: Vec<usize> = (300..600).collect();
        sort_indices(&keys, &mut reads, &mut Vec::new()).unwrap();
        sort_indices(&keys, &mut changed, &mut Vec::new()).unwrap();
        let mut from = 0;
        for read in &reads {
            let key = keys[*read];
            let expected = changed.iter().any(|other| keys[*other] == key);
            assert_eq!(merge_contains(&keys, &changed, &mut from, &key), expected);
        }
    }
}
