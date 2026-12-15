//! Recent Keccak-256 hashes of 64-byte inputs, per thread.
//!
//! Solidity finds a mapping's value at the hash of its key and the mapping's slot, 64 bytes,
//! and hashes them again at every read and every write: a token transfer hashes the sender's
//! balance slot once to read the balance and once more to write it. KECCAK256 of 64 bytes
//! looks its input up here first. A hit returns the hash this thread computed for the very
//! same 64 bytes, so it can never differ from hashing; inputs crafted to share an entry only
//! make each other miss.
//!
//! zkVM guests hash every input: their Keccak-256 is a precompile priced per call, and they
//! run one thread for one block.
//!
//! With `ETHREX_KECCAK64_STATS=1` in the environment, each thread prints to stderr how many
//! inputs it looked up and how many it found, every 16,384 misses. The thread counts them
//! either way, in the table it already holds: a hit adds one to a counter, and a miss, which
//! hashes, also counts itself and checks whether a line is due. The variable is read once per
//! process, at the first line due.

use ethrex_common::U256;

/// The Keccak-256 hash of `input` as a [`U256`]: this thread's earlier hash of the same input, or
/// `hash(input)`, remembered then; `hash` must be Keccak-256 itself. Also returns whether it
/// was remembered.
#[cfg(not(any(
    feature = "sp1",
    feature = "risc0",
    feature = "zisk",
    feature = "openvm",
    target_arch = "riscv32",
    target_arch = "riscv64"
)))]
#[inline]
pub(crate) fn keccak64(input: &[u8; 64], hash: impl Fn(&[u8]) -> [u8; 32]) -> (U256, bool) {
    memo::keccak64(input, hash)
}

#[cfg(any(
    feature = "sp1",
    feature = "risc0",
    feature = "zisk",
    feature = "openvm",
    target_arch = "riscv32",
    target_arch = "riscv64"
))]
#[inline]
pub(crate) fn keccak64(input: &[u8; 64], hash: impl Fn(&[u8]) -> [u8; 32]) -> (U256, bool) {
    (
        ethrex_common::utils::u256_from_big_endian_const(hash(input)),
        false,
    )
}

#[cfg(not(any(
    feature = "sp1",
    feature = "risc0",
    feature = "zisk",
    feature = "openvm",
    target_arch = "riscv32",
    target_arch = "riscv64"
)))]
mod memo {
    use ethrex_common::{U256, utils::u256_from_big_endian_const};
    use std::{cell::RefCell, io::Write, sync::OnceLock};

    /// Entries of each thread's table, which is direct-mapped: 2^`BITS`.
    const BITS: u32 = 8;
    const ENTRIES: usize = 1 << BITS;

    /// Misses between two lines of statistics, a power of two.
    const REPORT_EVERY: u64 = 1 << 14;

    #[derive(Clone)]
    struct Entry {
        /// The input's mix of its key's and slot's low bytes, never 0; 0 marks an empty
        /// entry. Compared before the input, so most misses compare 8 bytes, not 64.
        tag: u64,
        input: [u8; 64],
        hash: U256,
    }

    struct Table {
        entries: Vec<Entry>,
        lookups: u64,
        misses: u64,
        /// `lookups` at the last line of statistics.
        reported_lookups: u64,
    }

    thread_local! {
        /// Its entries are allocated at the thread's first 64-byte hash.
        static TABLE: RefCell<Table> = const {
            RefCell::new(Table {
                entries: Vec::new(),
                lookups: 0,
                misses: 0,
                reported_lookups: 0,
            })
        };
    }

    /// Whether `ETHREX_KECCAK64_STATS=1` was set, read once per process.
    fn stats_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var_os("ETHREX_KECCAK64_STATS").is_some_and(|value| value == "1")
        })
    }

    /// Prints this thread's lookups and hits so far and since its last line, `REPORT_EVERY`
    /// misses ago.
    #[cold]
    #[inline(never)]
    fn report(table: &mut Table) {
        if !stats_enabled() {
            return;
        }
        let recent_lookups = table.lookups.wrapping_sub(table.reported_lookups);
        table.reported_lookups = table.lookups;
        let hits = table.lookups.saturating_sub(table.misses);
        let recent_hits = recent_lookups.saturating_sub(REPORT_EVERY);
        // Hundredths of a percent.
        let share = |hits: u64, lookups: u64| {
            u128::from(hits)
                .saturating_mul(10_000)
                .checked_div(u128::from(lookups))
                .unwrap_or_default()
        };
        let (total, recent) = (
            share(hits, table.lookups),
            share(recent_hits, recent_lookups),
        );
        let thread = std::thread::current();
        // `eprintln!` panics when stderr cannot be written, and this runs inside the EVM: a
        // statistics line that fails to print is dropped instead.
        let _ = writeln!(
            std::io::stderr(),
            "keccak64 memo: thread {} ({:?}): {} lookups, {} hits ({}.{:02}%); last {} lookups: {} hits ({}.{:02}%)",
            thread.name().unwrap_or("unnamed"),
            thread.id(),
            table.lookups,
            hits,
            total / 100,
            total % 100,
            recent_lookups,
            recent_hits,
            recent / 100,
            recent % 100,
        );
    }

    /// `input`'s key's and slot's low bytes, mixed.
    fn mix(input: &[u8; 64]) -> u64 {
        let word = |at: usize| {
            input
                .get(at..)
                .and_then(<[u8]>::first_chunk::<8>)
                .map_or(0, |bytes| u64::from_le_bytes(*bytes))
        };
        (word(24) ^ word(56).rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    /// The entry `input` maps to.
    pub(super) fn index(input: &[u8; 64]) -> usize {
        usize::try_from(mix(input) >> (64 - BITS)).unwrap_or_default() % ENTRIES
    }

    pub(super) fn keccak64(input: &[u8; 64], hash: impl Fn(&[u8]) -> [u8; 32]) -> (U256, bool) {
        let at = index(input);
        let tag = mix(input) | 1;
        // One access to the table, a miss hashed under the same borrow: the hasher never
        // touches the table.
        let found = TABLE.try_with(|table| {
            let mut table = table.try_borrow_mut().ok()?;
            let table = &mut *table;
            if table.entries.is_empty() {
                table.entries.resize(
                    ENTRIES,
                    Entry {
                        tag: 0,
                        input: [0; 64],
                        hash: U256::zero(),
                    },
                );
            }
            table.lookups = table.lookups.wrapping_add(1);
            let entry = table.entries.get_mut(at)?;
            if entry.tag == tag && entry.input == *input {
                return Some((entry.hash, true));
            }
            let computed = u256_from_big_endian_const(hash(input));
            *entry = Entry {
                tag,
                input: *input,
                hash: computed,
            };
            table.misses = table.misses.wrapping_add(1);
            if table.misses & (REPORT_EVERY - 1) == 0 {
                report(table);
            }
            Some((computed, false))
        });
        // With the table out of reach, hash without it.
        found
            .ok()
            .flatten()
            .unwrap_or_else(|| (u256_from_big_endian_const(hash(input)), false))
    }
}

#[cfg(all(
    test,
    not(any(
        feature = "sp1",
        feature = "risc0",
        feature = "zisk",
        feature = "openvm",
        target_arch = "riscv32",
        target_arch = "riscv64"
    ))
))]
mod tests {
    use super::*;
    use ethrex_common::utils::u256_from_big_endian_const;
    use ethrex_crypto::{Crypto, NativeCrypto};

    fn keccak(input: &[u8]) -> [u8; 32] {
        NativeCrypto.keccak256(input)
    }

    /// Two inputs sharing an entry each get their own hash, before and after the other one
    /// replaced them; an all-zero input is not mistaken for the empty entry; and every input
    /// hashes to its own hash, hit or not.
    #[test]
    fn inputs_sharing_an_entry_keep_their_own_hashes() {
        let expected = |input: &[u8]| u256_from_big_endian_const(keccak(input));
        let zero = [0u8; 64];
        assert_eq!(keccak64(&zero, keccak), (expected(&zero), false));
        let mut other = [0u8; 64];
        other[0] = 1;
        assert_eq!(
            memo::index(&other),
            memo::index(&zero),
            "bytes outside the index share it"
        );
        assert_eq!(keccak64(&other, keccak), (expected(&other), false));
        assert_eq!(keccak64(&other, keccak), (expected(&other), true));
        assert_eq!(keccak64(&zero, keccak), (expected(&zero), false));
        assert_eq!(keccak64(&zero, keccak), (expected(&zero), true));
        for seed in 0..2_000u32 {
            let mut input = [0u8; 64];
            input[28..32].copy_from_slice(&(seed % 300).to_be_bytes());
            input[60..64].copy_from_slice(&(seed % 7).to_be_bytes());
            assert_eq!(keccak64(&input, keccak).0, expected(&input));
        }
    }
}
