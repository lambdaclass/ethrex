//! keccak256 over the keccak-f permutation, memoizing permutations through ZisK's keccak-f
//! cache fcalls (IDs 24 and 25).
//!
//! Before each permutation the executor is asked under which index it last saw this input
//! state. The answer is a hint nobody proves, so it is only an index into a table the guest
//! keeps itself: the cached output is used only when that entry exists, was written by this
//! run, and holds an input equal to the state word for word. Anything else is a miss and the
//! permutation is computed: a wrong answer is discarded, never halted on.

use alloc::vec::Vec;

use crate::B256;

/// What the sponge needs from the platform: the permutation and the two cache fcalls.
pub trait KeccakfBackend {
    fn permute(&mut self, state: &mut [u64; 25]);

    /// Asks the executor to remember the input state of the next permutation under `index`.
    fn request_cache_index(&mut self, index: u64);

    /// The executor's claim of the index `state` was remembered under; any value at all.
    fn cached_index(&mut self, state: &[u64; 25]) -> u64;
}

const RATE_BYTES: usize = 136;
const ENTRY_WORDS: usize = 50;
const CHUNK_ENTRIES: usize = 1024;

/// 64 chunks of 1,024 permutations (25 MiB when full) bound the table's memory; past that the
/// table wraps and overwrites its oldest entries, so a long run keeps its most recent
/// permutations.
pub const DEFAULT_MAX_CHUNKS: usize = 64;

/// Input state ‖ output state per permutation, in chunks allocated as the table fills so a
/// short run does not reserve the whole table.
struct Table {
    /// Flat `u64` words: `vec![0u64; n]` is allocated zeroed, which ZisK's bump allocator does
    /// without writing a word, while `vec![[0u64; 50]; n]` writes all of them, because the
    /// standard library only takes the zeroed path for arrays of at most 16 elements.
    chunks: Vec<Vec<u64>>,
    max_chunks: usize,
    /// Entries `0..written` hold a permutation of this run; no other entry is ever read.
    written: usize,
    next: usize,
}

impl Table {
    fn capacity(&self) -> usize {
        self.max_chunks.saturating_mul(CHUNK_ENTRIES)
    }

    fn entry(&self, index: usize) -> Option<&[u64; ENTRY_WORDS]> {
        if index >= self.written {
            return None;
        }
        let start = (index % CHUNK_ENTRIES) * ENTRY_WORDS;
        self.chunks
            .get(index / CHUNK_ENTRIES)?
            .get(start..start + ENTRY_WORDS)?
            .try_into()
            .ok()
    }

    /// The slot the next permutation goes to, allocating its chunk on first use.
    fn next_slot(&mut self) -> Option<usize> {
        let slot = self.next;
        let chunk = slot / CHUNK_ENTRIES;
        if chunk >= self.chunks.len() {
            if chunk >= self.max_chunks {
                return None;
            }
            self.chunks
                .push(alloc::vec![0u64; ENTRY_WORDS * CHUNK_ENTRIES]);
        }
        Some(slot)
    }

    fn store(&mut self, slot: usize, input: &[u64; 25], output: &[u64; 25]) {
        let start = (slot % CHUNK_ENTRIES) * ENTRY_WORDS;
        let Some(entry) = self
            .chunks
            .get_mut(slot / CHUNK_ENTRIES)
            .and_then(|chunk| chunk.get_mut(start..start + ENTRY_WORDS))
        else {
            return;
        };
        let (stored_input, stored_output) = entry.split_at_mut(25);
        stored_input.copy_from_slice(input);
        stored_output.copy_from_slice(output);
        self.written = self.written.max(slot + 1);
        self.next = (slot + 1) % self.capacity();
    }
}

/// The output state of the cached permutation `hint` names, if the guest's own table has an
/// entry at that index, written by this run, whose input equals `state` in all 25 words. An
/// index out of range, an entry never written and an entry holding another input are misses.
fn checked_hit(table: &Table, hint: u64, state: &[u64; 25]) -> Option<[u64; 25]> {
    let entry = table.entry(usize::try_from(hint).ok()?)?;
    let (input, output) = entry.split_at(25);
    if input != state {
        return None;
    }
    output.try_into().ok()
}

pub struct KeccakfCache<B> {
    backend: B,
    table: Table,
}

impl<B: KeccakfBackend> KeccakfCache<B> {
    pub fn new(backend: B, max_chunks: usize) -> Self {
        Self {
            backend,
            table: Table {
                chunks: Vec::new(),
                max_chunks: max_chunks.max(1),
                written: 0,
                next: 0,
            },
        }
    }

    pub fn keccak256(&mut self, data: &[u8]) -> B256 {
        let mut state = [0u64; 25];
        let (blocks, tail) = data.as_chunks::<RATE_BYTES>();
        for block in blocks {
            absorb(&mut state, block);
            self.permute(&mut state);
        }
        let mut last = [0u8; RATE_BYTES];
        for (out, byte) in last.iter_mut().zip(tail) {
            *out = *byte;
        }
        // keccak's pad10*1 with the 0x01 domain bit; the tail is shorter than a block.
        if let Some(byte) = last.get_mut(tail.len()) {
            *byte ^= 0x01;
        }
        last[RATE_BYTES - 1] ^= 0x80;
        absorb(&mut state, &last);
        self.permute(&mut state);

        let mut hash = B256::ZERO;
        for (bytes, word) in hash.0.as_chunks_mut::<8>().0.iter_mut().zip(&state) {
            *bytes = word.to_le_bytes();
        }
        hash
    }

    fn permute(&mut self, state: &mut [u64; 25]) {
        let hint = self.backend.cached_index(state);
        if let Some(output) = checked_hit(&self.table, hint, state) {
            *state = output;
            return;
        }
        let Some(slot) = self.table.next_slot() else {
            self.backend.permute(state);
            return;
        };
        let input = *state;
        self.backend.request_cache_index(slot as u64);
        self.backend.permute(state);
        self.table.store(slot, &input, state);
    }
}

fn absorb(state: &mut [u64; 25], block: &[u8; RATE_BYTES]) {
    for (lane, bytes) in state.iter_mut().zip(block.as_chunks::<8>().0) {
        *lane ^= u64::from_le_bytes(*bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Crypto;
    use crate::host::HostCrypto;
    use std::collections::HashMap;

    /// What the hint says, honest or not.
    #[derive(Clone, Copy)]
    enum Hint {
        /// The index the executor really cached the state under, as ziskemu answers.
        Honest,
        /// Always this index.
        Fixed(u64),
    }

    struct MockBackend {
        hint: Hint,
        cache: HashMap<[u64; 25], u64>,
        pending: Option<u64>,
        permutations: usize,
    }

    impl MockBackend {
        fn new(hint: Hint) -> Self {
            Self {
                hint,
                cache: HashMap::new(),
                pending: None,
                permutations: 0,
            }
        }
    }

    impl KeccakfBackend for MockBackend {
        fn permute(&mut self, state: &mut [u64; 25]) {
            if let Some(index) = self.pending.take() {
                self.cache.insert(*state, index);
            }
            self.permutations += 1;
            tiny_keccak::keccakf(state);
        }

        fn request_cache_index(&mut self, index: u64) {
            self.pending = Some(index);
        }

        fn cached_index(&mut self, state: &[u64; 25]) -> u64 {
            match self.hint {
                Hint::Honest => self.cache.get(state).copied().unwrap_or(u64::MAX),
                Hint::Fixed(index) => index,
            }
        }
    }

    fn reference(data: &[u8]) -> B256 {
        HostCrypto.keccak256(data)
    }

    fn permutations_of(length: usize) -> usize {
        length / RATE_BYTES + 1
    }

    #[test]
    fn keccakf_cache_matches_keccak256_at_every_block_boundary() {
        let mut cache = KeccakfCache::new(MockBackend::new(Hint::Honest), DEFAULT_MAX_CHUNKS);
        for length in (0..=410).chain([1000, 4096]) {
            let data: Vec<u8> = (0..length).map(|i| (i * 7 + 3) as u8).collect();
            assert_eq!(cache.keccak256(&data), reference(&data), "length {length}");
        }
    }

    #[test]
    fn keccakf_cache_honest_hit_skips_the_permutation() {
        let mut cache = KeccakfCache::new(MockBackend::new(Hint::Honest), DEFAULT_MAX_CHUNKS);
        let data = [0x42u8; 300];
        assert_eq!(cache.keccak256(&data), reference(&data));
        assert_eq!(cache.backend.permutations, permutations_of(300));
        assert_eq!(cache.keccak256(&data), reference(&data));
        assert_eq!(cache.backend.permutations, permutations_of(300));
    }

    #[test]
    fn keccakf_cache_wrong_stored_state_is_computed() {
        // Index 0 is in range and written, but holds the permutation of another input.
        let mut cache = KeccakfCache::new(MockBackend::new(Hint::Fixed(0)), DEFAULT_MAX_CHUNKS);
        let first = [1u8; 32];
        let second = [2u8; 32];
        assert_eq!(cache.keccak256(&first), reference(&first));
        assert_eq!(cache.backend.permutations, 1);
        assert_eq!(cache.keccak256(&second), reference(&second));
        assert_eq!(cache.backend.permutations, 2);
    }

    #[test]
    fn keccakf_cache_out_of_range_index_is_computed() {
        for hint in [1, 5, CHUNK_ENTRIES as u64, u64::MAX - 1, u64::MAX] {
            let mut cache =
                KeccakfCache::new(MockBackend::new(Hint::Fixed(hint)), DEFAULT_MAX_CHUNKS);
            let data = [3u8; 64];
            assert_eq!(cache.keccak256(&data), reference(&data));
            assert_eq!(cache.keccak256(&data), reference(&data));
            assert_eq!(cache.backend.permutations, 2, "hint {hint}");
        }
    }

    #[test]
    fn keccakf_cache_unwritten_entry_is_computed() {
        // A zero first block makes the first permuted state all zeros, which is also what an
        // allocated but unwritten entry holds. Slot 5 is in the chunk but was never written.
        let mut cache = KeccakfCache::new(MockBackend::new(Hint::Fixed(5)), DEFAULT_MAX_CHUNKS);
        let data = [0u8; RATE_BYTES];
        assert_eq!(cache.keccak256(&data), reference(&data));
        assert_eq!(cache.backend.permutations, 2);
    }

    #[test]
    fn keccakf_cache_overwritten_entry_is_computed() {
        // One chunk, so the table wraps after CHUNK_ENTRIES permutations; the executor still
        // maps the first input to slot 0, which now holds another permutation.
        let mut cache = KeccakfCache::new(MockBackend::new(Hint::Honest), 1);
        let first = [0xeeu8; 32];
        assert_eq!(cache.keccak256(&first), reference(&first));
        for seed in 0..CHUNK_ENTRIES as u32 {
            let data = seed.to_le_bytes();
            assert_eq!(cache.keccak256(&data), reference(&data));
        }
        let before = cache.backend.permutations;
        let stale = cache.backend.cache.get(&{
            let mut state = [0u64; 25];
            let mut block = [0u8; RATE_BYTES];
            block[..32].copy_from_slice(&first);
            block[32] ^= 0x01;
            block[RATE_BYTES - 1] ^= 0x80;
            absorb(&mut state, &block);
            state
        });
        assert_eq!(
            stale,
            Some(&0),
            "the executor still names the overwritten slot"
        );
        assert_eq!(cache.keccak256(&first), reference(&first));
        assert_eq!(cache.backend.permutations, before + 1);
    }
}
