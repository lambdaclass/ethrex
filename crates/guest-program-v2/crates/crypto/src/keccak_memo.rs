//! Direct-mapped memos of keccak256 over 20-, 32- and 64-byte inputs (addresses, slots and
//! mapping-slot preimages, the inputs blocks hash again and again): one for the 20- and 64-byte
//! inputs, and a larger one of their own for the 32-byte inputs.
//!
//! The bucket index is only a hint: a hit compares the input's length and every byte with the
//! stored input. Storage keys and CREATE2 salts are prover-chosen, so a memo keyed on a tag or a
//! folded word would let a block make `keccak(b)` answer with `keccak(a)`; a chosen collision
//! here only evicts an entry and costs a recomputation.

use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::B256;

const BUCKET_BITS: u32 = 14;

/// The 32-byte inputs' own memo, 32 MiB: a chain of hashes each over the one before, which a
/// block can run again in every transaction, is longer than the shared memo holds. Its entries
/// carry no length, so 64 bytes index with a shift.
const WORD_BUCKET_BITS: u32 = 19;
/// Words per 32-byte entry: the input, then the hash, whose first word zero marks an empty
/// entry.
const WORD_ENTRY_WORDS: usize = 8;
const WORD_HASH: usize = 4;
const _: () = assert!(WORD_BUCKET_BITS >= BUCKET_BITS);

/// Words per bucket: the input length (0 marks an empty bucket), the input as little-endian
/// words with the last one zero-padded, room for the longest input's eight, and the hash.
const BUCKET_WORDS: usize = 13;
const INPUT: usize = 1;
const HASH: usize = 9;

// `vec![[0u64; N]; n]` allocates zeroed memory without writing it, which ZisK's bump allocator
// gives for free, only for arrays of at most 16 elements; past that every word is written.
const _: () = assert!(BUCKET_WORDS <= 16);

pub struct KeccakMemo {
    buckets: Vec<[u64; BUCKET_WORDS]>,
    /// `2^bucket_bits - 1`: the bits of a full-width index that pick a bucket.
    mask: usize,
    words: Vec<[u64; WORD_ENTRY_WORDS]>,
    word_mask: usize,
}

impl Default for KeccakMemo {
    fn default() -> Self {
        Self::with_bucket_bits(WORD_BUCKET_BITS)
    }
}

impl KeccakMemo {
    /// `2^bucket_bits` buckets in each memo, at most its own size, allocated zeroed: a zero
    /// length or hash word marks an empty one.
    pub fn with_bucket_bits(bucket_bits: u32) -> Self {
        let word_bits = bucket_bits.min(WORD_BUCKET_BITS);
        let bucket_bits = bucket_bits.min(BUCKET_BITS);
        Self {
            buckets: vec![[0u64; BUCKET_WORDS]; 1 << bucket_bits],
            mask: (1 << bucket_bits) - 1,
            words: vec![[0u64; WORD_ENTRY_WORDS]; 1 << word_bits],
            word_mask: (1 << word_bits) - 1,
        }
    }

    /// keccak256 of `data`, from the memo when this exact input was stored, otherwise from
    /// `compute`, whose result is then stored. A memo already borrowed is skipped. Only the
    /// lengths the memo holds borrow it, each in a function of its own: borrowed before the
    /// length dispatch, the borrow and a lookup's frame cost every other input about 20 steps.
    pub fn hash(memo: &RefCell<Self>, data: &[u8], compute: impl FnOnce(&[u8]) -> B256) -> B256 {
        if let Ok(data) = <&[u8; 32]>::try_from(data) {
            return Self::hash_word(memo, data, compute);
        }
        if let Ok(data) = <&[u8; 20]>::try_from(data) {
            return Self::hash_short::<20, 3>(memo, data, compute);
        }
        if let Ok(data) = <&[u8; 64]>::try_from(data) {
            return Self::hash_short::<64, 8>(memo, data, compute);
        }
        compute(data)
    }

    /// [`KeccakMemo::hash`] of a 32-byte input.
    #[inline(never)]
    fn hash_word(
        memo: &RefCell<Self>,
        data: &[u8; 32],
        compute: impl FnOnce(&[u8]) -> B256,
    ) -> B256 {
        match memo.try_borrow_mut() {
            Ok(mut memo) => memo.probe_word(data, compute),
            Err(_) => compute(data),
        }
    }

    /// [`KeccakMemo::hash`] of a 20- or 64-byte input.
    #[inline(never)]
    fn hash_short<const LEN: usize, const W: usize>(
        memo: &RefCell<Self>,
        data: &[u8; LEN],
        compute: impl FnOnce(&[u8]) -> B256,
    ) -> B256 {
        match memo.try_borrow_mut() {
            Ok(mut memo) => memo.probe::<LEN, W>(data, compute),
            Err(_) => compute(data),
        }
    }

    /// [`KeccakMemo::hash`] for the KECCAK256 opcode: the 20-, 32- and 64-byte inputs as there,
    /// then any other input shorter than 64 bytes through
    /// [`KeccakMemo::hash_opcode_short`], tested only after those three, so their path is
    /// `hash`'s own.
    pub fn hash_opcode(
        memo: &RefCell<Self>,
        data: &[u8],
        compute: impl FnOnce(&[u8]) -> B256,
    ) -> B256 {
        if let Ok(data) = <&[u8; 32]>::try_from(data) {
            return Self::hash_word(memo, data, compute);
        }
        if let Ok(data) = <&[u8; 20]>::try_from(data) {
            return Self::hash_short::<20, 3>(memo, data, compute);
        }
        if let Ok(data) = <&[u8; 64]>::try_from(data) {
            return Self::hash_short::<64, 8>(memo, data, compute);
        }
        if data.len() < 64 {
            return Self::hash_opcode_short(memo, data, compute);
        }
        compute(data)
    }

    /// keccak256 of a KECCAK256 opcode input of 1 to 63 bytes other than 20 and 32, which a
    /// block may hash again and again (a loop over unchanged memory), in the shared memo beside
    /// the 20- and 64-byte inputs: from it when this exact input was stored, otherwise from
    /// `compute`, whose result is then stored. Any other length, and a memo already borrowed,
    /// go straight to `compute`. As in [`KeccakMemo::probe`], a hit needs the stored length and
    /// every input word, so a short entry never answers a 20- or 64-byte probe, nor theirs it.
    #[inline(never)]
    pub fn hash_opcode_short(
        memo: &RefCell<Self>,
        data: &[u8],
        compute: impl FnOnce(&[u8]) -> B256,
    ) -> B256 {
        let length = data.len();
        if length == 0 || length >= 8 * (HASH - INPUT) || length == 20 || length == 32 {
            return compute(data);
        }
        match memo.try_borrow_mut() {
            Ok(mut memo) => memo.probe_any(data, compute),
            Err(_) => compute(data),
        }
    }

    /// [`KeccakMemo::hash_opcode_short`] once borrowed: `data` is 1 to 63 bytes.
    #[inline(always)]
    fn probe_any(&mut self, data: &[u8], compute: impl FnOnce(&[u8]) -> B256) -> B256 {
        const WORDS: usize = HASH - INPUT;
        crate::profile_scope!(KeccakMemo);
        let length = data.len();
        // Little-endian words, the last zero-padded, as `words` makes them.
        let mut words = [0u64; WORDS];
        let (chunks, tail) = data.as_chunks::<8>();
        for (word, chunk) in words.iter_mut().zip(chunks) {
            *word = u64::from_le_bytes(*chunk);
        }
        if let Some(last) = words.get_mut(chunks.len()) {
            *last = tail
                .iter()
                .rev()
                .fold(0, |word, byte| (word << 8) | u64::from(*byte));
        }
        let used = length.div_ceil(8).min(WORDS);
        let folded = words[..used]
            .iter()
            .fold(length as u64, |folded, word| folded.rotate_left(23) ^ word);
        let index = (folded.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BUCKET_BITS)) as usize;
        let Some(bucket) = self.buckets.get_mut(index & self.mask) else {
            return crate::profile_outside!(compute(data));
        };
        // The stored length and every word the input has, not a tag; the words past them are
        // zero in both, since equal lengths have equal padding.
        let differs = words[..used]
            .iter()
            .zip(&bucket[INPUT..INPUT + used])
            .fold(bucket[0] ^ length as u64, |differs, (word, stored)| {
                differs | (word ^ stored)
            });
        if differs == 0 {
            return hash_from_words(&bucket[HASH..]);
        }
        let hash = crate::profile_outside!(compute(data));
        bucket[0] = length as u64;
        for (stored, word) in bucket[INPUT..HASH].iter_mut().zip(words) {
            *stored = word;
        }
        for (stored, bytes) in bucket[HASH..].iter_mut().zip(hash.0.as_chunks::<8>().0) {
            *stored = u64::from_le_bytes(*bytes);
        }
        hash
    }

    /// [`KeccakMemo::hash`] of a `LEN`-byte input, `W` words long: one code path per length, so
    /// the words are loaded, folded and compared without a padded copy or a loop.
    #[inline(always)]
    fn probe<const LEN: usize, const W: usize>(
        &mut self,
        data: &[u8; LEN],
        compute: impl FnOnce(&[u8]) -> B256,
    ) -> B256 {
        const { assert!(INPUT + W <= HASH) };
        crate::profile_scope!(KeccakMemo);
        let length = LEN as u64;
        let words = words::<LEN, W>(data);
        let index = bucket_index::<W, BUCKET_BITS>(length, &words) & self.mask;
        let Some(bucket) = self.buckets.get_mut(index) else {
            return crate::profile_outside!(compute(data));
        };
        // The stored length and every word of the input, not a tag: a prover-chosen input that
        // lands in this bucket must not answer with another input's hash.
        let differs = words
            .iter()
            .zip(&bucket[INPUT..INPUT + W])
            .fold(bucket[0] ^ length, |differs, (word, stored)| {
                differs | (word ^ stored)
            });
        if differs == 0 {
            return hash_from_words(&bucket[HASH..]);
        }
        let hash = crate::profile_outside!(compute(data));
        bucket[0] = length;
        for (stored, word) in bucket[INPUT..INPUT + W].iter_mut().zip(words) {
            *stored = word;
        }
        for (stored, bytes) in bucket[HASH..].iter_mut().zip(hash.0.as_chunks::<8>().0) {
            *stored = u64::from_le_bytes(*bytes);
        }
        hash
    }

    /// [`KeccakMemo::hash`] of a 32-byte input, in the memo of its own.
    #[inline(always)]
    fn probe_word(&mut self, data: &[u8; 32], compute: impl FnOnce(&[u8]) -> B256) -> B256 {
        crate::profile_scope!(KeccakMemo);
        let words = words::<32, 4>(data);
        let index = bucket_index::<4, WORD_BUCKET_BITS>(32, &words) & self.word_mask;
        let Some(entry) = self.words.get_mut(index) else {
            return crate::profile_outside!(compute(data));
        };
        // Every word of the input, as in `probe`. An empty entry holds a zero input, so its zero
        // hash word must miss; a stored hash whose first word is zero only misses as well. That
        // word is tested after the input, not folded in with it: folded, the compare would lose
        // its early exit and every probe would load and compare all five words.
        let differs = words
            .iter()
            .zip(&entry[..WORD_HASH])
            .fold(0, |differs, (word, stored)| differs | (word ^ stored));
        if differs == 0 && entry[WORD_HASH] != 0 {
            return hash_from_words(&entry[WORD_HASH..]);
        }
        let hash = crate::profile_outside!(compute(data));
        for (stored, word) in entry[..WORD_HASH].iter_mut().zip(words) {
            *stored = word;
        }
        for (stored, bytes) in entry[WORD_HASH..].iter_mut().zip(hash.0.as_chunks::<8>().0) {
            *stored = u64::from_le_bytes(*bytes);
        }
        hash
    }
}

/// The input as `W` little-endian words, the last zero-padded. Two inputs of the same length
/// have equal words exactly when their bytes are equal.
#[inline(always)]
fn words<const LEN: usize, const W: usize>(data: &[u8; LEN]) -> [u64; W] {
    const { assert!(W == LEN.div_ceil(8)) };
    let mut words = [0u64; W];
    let (chunks, tail) = data.as_chunks::<8>();
    for (word, chunk) in words.iter_mut().zip(chunks) {
        *word = u64::from_le_bytes(*chunk);
    }
    if let Some(last) = words.get_mut(chunks.len()) {
        *last = tail
            .iter()
            .rev()
            .fold(0, |word, byte| (word << 8) | u64::from(*byte));
    }
    words
}

/// A full-width bucket index: the words folded with a rotation, so equal words in different
/// places do not cancel, then mixed by one multiply whose high bits are taken.
#[inline(always)]
fn bucket_index<const W: usize, const BITS: u32>(length: u64, words: &[u64; W]) -> usize {
    let folded = words
        .iter()
        .fold(length, |folded, word| folded.rotate_left(23) ^ word);
    (folded.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BITS)) as usize
}

fn hash_from_words(words: &[u64]) -> B256 {
    let mut hash = B256::ZERO;
    for (bytes, word) in hash.0.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *bytes = word.to_le_bytes();
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Crypto;
    use crate::host::HostCrypto;
    use core::cell::Cell;

    fn reference(data: &[u8]) -> B256 {
        HostCrypto.keccak256(data)
    }

    /// Hashes through the memo and reports whether `compute` ran.
    fn hash_counting(memo: &RefCell<KeccakMemo>, data: &[u8]) -> (B256, bool) {
        let computed = Cell::new(false);
        let hash = KeccakMemo::hash(memo, data, |input| {
            computed.set(true);
            reference(input)
        });
        (hash, computed.get())
    }

    #[test]
    fn keccak_memo_inputs_sharing_a_bucket_each_get_their_own_hash() {
        let first = [0x11u8; 32];
        let first_index = bucket_index::<4, WORD_BUCKET_BITS>(32, &words::<32, 4>(&first));
        let second = (0u32..)
            .map(|seed| {
                let mut candidate = [0x22u8; 32];
                candidate[..4].copy_from_slice(&seed.to_le_bytes());
                candidate
            })
            .find(|candidate| {
                bucket_index::<4, WORD_BUCKET_BITS>(32, &words::<32, 4>(candidate)) == first_index
            })
            .unwrap();
        let memo = RefCell::new(KeccakMemo::default());
        for _ in 0..3 {
            assert_eq!(hash_counting(&memo, &first).0, reference(&first));
            assert_eq!(hash_counting(&memo, &second).0, reference(&second));
        }
    }

    /// A probe is O(1) and a collision only evicts: two inputs forced into one bucket each miss
    /// and get their own hash, every time the other was stored last, and never the other's.
    #[test]
    fn keccak_memo_collision_misses_and_evicts() {
        let first = [0x33u8; 32];
        let first_index = bucket_index::<4, WORD_BUCKET_BITS>(32, &words::<32, 4>(&first));
        let second = (0u32..)
            .map(|seed| {
                let mut candidate = [0x44u8; 32];
                candidate[28..].copy_from_slice(&seed.to_le_bytes());
                candidate
            })
            .find(|candidate| {
                bucket_index::<4, WORD_BUCKET_BITS>(32, &words::<32, 4>(candidate)) == first_index
            })
            .unwrap();
        let memo = RefCell::new(KeccakMemo::default());
        assert_eq!(hash_counting(&memo, &first), (reference(&first), true));
        assert_eq!(hash_counting(&memo, &first), (reference(&first), false));
        for _ in 0..3 {
            assert_eq!(hash_counting(&memo, &second), (reference(&second), true));
            assert_eq!(hash_counting(&memo, &first), (reference(&first), true));
        }
    }

    #[test]
    fn keccak_memo_length_is_part_of_the_key() {
        // A single bucket, so every input shares it. A 20-byte input and the same bytes
        // followed by twelve zeros have identical words where both have one, and the longer
        // input's last word is zero; only the length tells them apart.
        let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
        let short = [0xabu8; 20];
        let mut long = [0u8; 32];
        long[..20].copy_from_slice(&short);
        let long_words = words::<32, 4>(&long);
        assert_eq!(words::<20, 3>(&short)[..], long_words[..3]);
        assert_eq!(long_words[3], 0);

        assert_eq!(hash_counting(&memo, &short), (reference(&short), true));
        let (hash, computed) = hash_counting(&memo, &long);
        assert_eq!(hash, reference(&long));
        assert!(computed, "a stored 20-byte input answered a 32-byte one");
        assert_ne!(reference(&short), reference(&long));
    }

    #[test]
    fn keccak_memo_length_is_part_of_the_key_in_the_shared_memo() {
        // 32-byte inputs have a memo of their own; the shared one holds 20- and 64-byte inputs.
        // In one bucket, a 20-byte input and the same bytes followed by 44 zeros have identical
        // words where both have one, and the longer input's other words are zero; only the
        // length tells them apart, whichever was stored first.
        let short = [0xabu8; 20];
        let mut long = [0u8; 64];
        long[..20].copy_from_slice(&short);
        let long_words = words::<64, 8>(&long);
        assert_eq!(words::<20, 3>(&short)[..], long_words[..3]);
        assert!(long_words[3..].iter().all(|word| *word == 0));
        assert_ne!(reference(&short), reference(&long));

        for (first, second) in [(&short[..], &long[..]), (&long[..], &short[..])] {
            let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
            assert_eq!(hash_counting(&memo, first), (reference(first), true));
            let (hash, computed) = hash_counting(&memo, second);
            assert_eq!(hash, reference(second));
            assert!(computed, "a stored input answered one of another length");
        }
    }

    #[test]
    fn keccak_memo_compares_every_byte_not_a_tag() {
        // Same bucket, same length, same first and last words, same XOR fold of all words:
        // any short tag of these two inputs collides, and each must still get its own hash.
        let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
        let mut first = [0u8; 64];
        let mut second = [0u8; 64];
        for (index, byte) in first.iter_mut().enumerate() {
            *byte = index as u8;
        }
        second.copy_from_slice(&first);
        second[8..16].copy_from_slice(&first[16..24]);
        second[16..24].copy_from_slice(&first[8..16]);
        let fold = |words: [u64; 8]| words.iter().fold(0, |acc, word| acc ^ word);
        assert_eq!(fold(words(&first)), fold(words(&second)));
        assert_ne!(first, second);

        assert_eq!(hash_counting(&memo, &first), (reference(&first), true));
        assert_eq!(hash_counting(&memo, &second), (reference(&second), true));
        assert_eq!(hash_counting(&memo, &second), (reference(&second), false));
        assert_eq!(hash_counting(&memo, &first), (reference(&first), true));
    }

    #[test]
    fn keccak_memo_tells_apart_inputs_one_byte_apart() {
        // One bucket, so every input meets the stored one. Each byte position decides the hit,
        // the bytes of a 20-byte input's short last word among them.
        for length in [20usize, 32, 64] {
            let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
            let base: Vec<u8> = (0..length).map(|index| index as u8 ^ 0x5a).collect();
            assert_eq!(hash_counting(&memo, &base), (reference(&base), true));
            for position in 0..length {
                let mut other = base.clone();
                other[position] ^= 0x80;
                let expected = (reference(&other), true);
                assert_eq!(
                    hash_counting(&memo, &other),
                    expected,
                    "{length} {position}"
                );
                let expected = (reference(&base), true);
                assert_eq!(hash_counting(&memo, &base), expected, "{length} {position}");
            }
            assert_eq!(hash_counting(&memo, &base), (reference(&base), false));
        }
    }

    #[test]
    fn keccak_memo_table_is_fixed_at_1_7_mb() {
        let memo = RefCell::new(KeccakMemo::default());
        for seed in 0u32..50_000 {
            let data = [seed.to_le_bytes(); 8].concat();
            KeccakMemo::hash(&memo, &data[..32], reference);
        }
        let bytes = memo.borrow().buckets.len() * core::mem::size_of::<[u64; BUCKET_WORDS]>();
        assert_eq!(bytes, 1_703_936);
    }

    #[test]
    fn keccak_memo_word_table_is_fixed_at_32_mib() {
        let memo = KeccakMemo::default();
        let bytes = memo.words.len() * core::mem::size_of::<[u64; WORD_ENTRY_WORDS]>();
        assert_eq!(bytes, 33_554_432);
    }

    /// An empty entry holds the zero input and a zero hash: the zero input must miss it, get its
    /// own hash computed, and hit only once that is stored.
    #[test]
    fn keccak_memo_zero_word_input_is_not_an_empty_entry() {
        for memo in [KeccakMemo::default(), KeccakMemo::with_bucket_bits(0)].map(RefCell::new) {
            let zero = [0u8; 32];
            assert_eq!(hash_counting(&memo, &zero), (reference(&zero), true));
            assert_eq!(hash_counting(&memo, &zero), (reference(&zero), false));
        }
    }

    /// A stored hash whose first word is zero reads as an empty entry: never served, only
    /// computed again.
    #[test]
    fn keccak_memo_word_entry_whose_hash_starts_with_a_zero_word_only_misses() {
        let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
        let data = [0x5au8; 32];
        let mut stored = B256([0x77; 32]);
        stored.0[..8].fill(0);
        assert_eq!(KeccakMemo::hash(&memo, &data, |_| stored), stored);
        assert_eq!(hash_counting(&memo, &data), (reference(&data), true));
        assert_eq!(hash_counting(&memo, &data), (reference(&data), false));
    }

    #[test]
    fn keccak_memo_hit_skips_the_computation() {
        let memo = RefCell::new(KeccakMemo::default());
        for data in [&[7u8; 20][..], &[8u8; 32], &[9u8; 64]] {
            assert_eq!(hash_counting(&memo, data), (reference(data), true));
            assert_eq!(hash_counting(&memo, data), (reference(data), false));
        }
    }

    #[test]
    fn keccak_memo_passes_other_lengths_through() {
        let memo = RefCell::new(KeccakMemo::default());
        for length in [0usize, 1, 19, 21, 31, 33, 63, 65, 136, 200] {
            let data = alloc::vec![0x5au8; length];
            for _ in 0..2 {
                assert_eq!(hash_counting(&memo, &data), (reference(&data), true));
            }
        }
    }

    /// A memo already borrowed is neither read nor written: every input is computed, and an
    /// input stored before the borrow is still served after it.
    #[test]
    fn keccak_memo_borrowed_elsewhere_is_skipped() {
        let memo = RefCell::new(KeccakMemo::default());
        let stored = [0x21u8; 64];
        assert_eq!(hash_counting(&memo, &stored), (reference(&stored), true));
        let inputs = [
            &[0x31u8; 20][..],
            &[0x32u8; 32],
            &[0x33u8; 64],
            &stored,
            &[0x34u8; 65],
        ];
        {
            let _held = memo.borrow_mut();
            for data in inputs {
                assert_eq!(hash_counting(&memo, data), (reference(data), true));
            }
        }
        assert_eq!(hash_counting(&memo, &stored), (reference(&stored), false));
        for data in &inputs[..3] {
            assert_eq!(hash_counting(&memo, data), (reference(data), true));
        }
    }

    /// Hashes through the opcode's short-input path and reports whether `compute` ran.
    fn short_counting(memo: &RefCell<KeccakMemo>, data: &[u8]) -> (B256, bool) {
        let computed = Cell::new(false);
        let hash = KeccakMemo::hash_opcode_short(memo, data, |input| {
            computed.set(true);
            reference(input)
        });
        (hash, computed.get())
    }

    /// Every length the short-input path takes is computed once and then answered from the
    /// memo, with the right hash; the lengths it leaves (empty, 20, 32, 64 and up) are computed
    /// each time.
    #[test]
    fn keccak_memo_short_inputs_hit_after_their_first_hash() {
        let memo = RefCell::new(KeccakMemo::default());
        let mut inputs = alloc::vec::Vec::new();
        for length in 0..=70usize {
            let data: alloc::vec::Vec<u8> = (0..length)
                .map(|index| (index as u8).wrapping_mul(29) ^ length as u8)
                .collect();
            let taken = (1..64).contains(&length) && length != 20 && length != 32;
            assert_eq!(short_counting(&memo, &data), (reference(&data), true));
            inputs.push((data, taken));
        }
        for (data, taken) in &inputs {
            let length = data.len();
            assert_eq!(
                short_counting(&memo, data),
                (reference(data), !taken),
                "length {length}"
            );
        }
    }

    /// In one bucket, an input and the same bytes followed by a zero byte have identical words;
    /// only the stored length tells them apart, whichever was stored first. The same holds
    /// against the 20- and 64-byte probes that share the bucket: a short entry never answers
    /// them, nor theirs a short input.
    #[test]
    fn keccak_memo_short_inputs_keep_the_length_in_the_key() {
        for length in [2usize, 7, 8, 15, 62] {
            let first: alloc::vec::Vec<u8> = (0..length).map(|index| index as u8 | 0x40).collect();
            let mut second = first.clone();
            second.push(0);
            for (a, b) in [(&first[..], &second[..]), (&second[..], &first[..])] {
                let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
                assert_eq!(short_counting(&memo, a), (reference(a), true));
                assert_eq!(short_counting(&memo, b), (reference(b), true));
                assert_eq!(short_counting(&memo, a), (reference(a), true));
            }
        }
        // A 19-byte input padded with zeros to 20 and to 64 bytes: the same words where each
        // has one.
        let short = [0x44u8; 19];
        let mut twenty = [0u8; 20];
        twenty[..19].copy_from_slice(&short);
        let mut sixty_four = [0u8; 64];
        sixty_four[..19].copy_from_slice(&short);
        for other in [&twenty[..], &sixty_four[..]] {
            let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
            assert_eq!(short_counting(&memo, &short), (reference(&short), true));
            assert_eq!(hash_counting(&memo, other), (reference(other), true));
            assert_eq!(short_counting(&memo, &short), (reference(&short), true));
            assert_eq!(hash_counting(&memo, other), (reference(other), true));
        }
    }

    /// One bucket, so every input meets the stored one: each byte position of a short input
    /// decides the hit, and a changed byte misses and gets its own hash.
    #[test]
    fn keccak_memo_short_inputs_compare_every_byte() {
        for length in [1usize, 2, 7, 8, 9, 31, 33, 63] {
            let base: alloc::vec::Vec<u8> = (0..length).map(|index| index as u8 + 1).collect();
            for position in 0..length {
                let memo = RefCell::new(KeccakMemo::with_bucket_bits(0));
                let mut changed = base.clone();
                changed[position] ^= 0x80;
                assert_eq!(short_counting(&memo, &base), (reference(&base), true));
                assert_eq!(
                    short_counting(&memo, &changed),
                    (reference(&changed), true),
                    "length {length}, byte {position}"
                );
                assert_eq!(
                    short_counting(&memo, &changed),
                    (reference(&changed), false)
                );
            }
        }
    }

    /// A memo already borrowed is skipped by the short-input path too: the input is computed.
    #[test]
    fn keccak_memo_short_inputs_skip_a_borrowed_memo() {
        let memo = RefCell::new(KeccakMemo::default());
        let data = [0x66u8; 5];
        assert_eq!(short_counting(&memo, &data), (reference(&data), true));
        let held = memo.borrow_mut();
        assert_eq!(short_counting(&memo, &data), (reference(&data), true));
        drop(held);
        assert_eq!(short_counting(&memo, &data), (reference(&data), false));
    }

    /// The opcode's path answers the 20-, 32- and 64-byte inputs from the same memos as
    /// `hash`, and memoizes the other inputs shorter than 64 bytes; longer ones are computed
    /// each time.
    #[test]
    fn keccak_memo_opcode_path_shares_the_memos_and_adds_short_inputs() {
        let opcode = |memo: &RefCell<KeccakMemo>, data: &[u8]| {
            let computed = Cell::new(false);
            let hash = KeccakMemo::hash_opcode(memo, data, |input| {
                computed.set(true);
                reference(input)
            });
            (hash, computed.get())
        };
        let memo = RefCell::new(KeccakMemo::default());
        for length in [20usize, 32, 64] {
            let data = alloc::vec![length as u8; length];
            assert_eq!(hash_counting(&memo, &data), (reference(&data), true));
            assert_eq!(
                opcode(&memo, &data),
                (reference(&data), false),
                "length {length}"
            );
        }
        for length in [1usize, 2, 19, 21, 31, 33, 63] {
            let data = alloc::vec![length as u8 ^ 0x5a; length];
            assert_eq!(opcode(&memo, &data), (reference(&data), true));
            assert_eq!(
                opcode(&memo, &data),
                (reference(&data), false),
                "length {length}"
            );
            assert_eq!(hash_counting(&memo, &data), (reference(&data), true));
        }
        for length in [65usize, 136, 200] {
            let data = alloc::vec![0x77u8; length];
            assert_eq!(opcode(&memo, &data), (reference(&data), true));
            assert_eq!(opcode(&memo, &data), (reference(&data), true));
        }
    }
}
