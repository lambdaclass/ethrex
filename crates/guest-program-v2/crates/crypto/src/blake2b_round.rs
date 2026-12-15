//! BLAKE2F on ziskos's `syscall_blake2b_rounds_chain` (through `bin/zisk`'s
//! `guest_zisk_blake2b_rounds_chain`), the call zisklib's own `blake2b_compress` makes: each run
//! of up to ten rounds is one chain, whose middle rounds pass the state to the next round on the
//! bus rather than through memory, which ZisK 1.4.0 prices well below a syscall a round.
//!
//! The ZisK hints ROM computes `blake2b_round` and never reads its result from the hints stream
//! (`precompile_results_blake2b` is `false` at ZisK 1.4.0), so this path needs no hint.
//!
//! Compiled on the host under `cfg(test)` against a model of the syscall, so a test can check it
//! against the host arm.

/// BLAKE2b's initialization vector (RFC 7693, section 2.6).
const IV: [u64; 8] = [
    0x6A09E667F3BCC908,
    0xBB67AE8584CAA73B,
    0x3C6EF372FE94F82B,
    0xA54FF53A5F1D36F1,
    0x510E527FADE682D1,
    0x9B05688C2B3E6C1F,
    0x1F83D9ABFB41BD6B,
    0x5BE0CD19137E2179,
];

/// The message schedule's period: round `r` uses permutation `r mod 10`.
#[cfg(test)]
const SCHEDULE: u32 = 10;

/// One round of the chain as the host model runs it: the round's index and the two arrays. The
/// circuit takes `index` only below 10 (`blake2br.pil`).
#[cfg(test)]
struct Blake2bRound {
    index: u64,
    state: *mut [u64; 16],
    input: *const [u64; 16],
}

/// The spec's `Blake2.compress` (`crypto/blake2.py`) with BLAKE2b's parameters: `rounds` rounds
/// over `h`, the message `m`, the offset `t` and the final-block flag.
pub fn compress(rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool) {
    let mut v = [0u64; 16];
    let (low, high) = v.split_at_mut(8);
    low.copy_from_slice(h.as_slice());
    high[..4].copy_from_slice(&IV[..4]);
    v[12] = IV[4] ^ t[0];
    v[13] = IV[5] ^ t[1];
    v[14] = if last { !IV[6] } else { IV[6] };
    v[15] = IV[7];
    // SAFETY: `v` and `m` are 16 limbs each, 8-aligned and alive for the call.
    unsafe { syscall::guest_zisk_blake2b_rounds_chain(rounds, &raw mut v, m) };
    let (low, high) = v.split_at(8);
    for ((word, low), high) in h.iter_mut().zip(low).zip(high) {
        *word ^= low ^ high;
    }
}

/// `rounds` calls of `round`, call `r` with `params.index = r mod 10`: the rounds ziskos's chain
/// runs, in order.
#[cfg(test)]
fn run(rounds: u32, params: &mut Blake2bRound, mut round: impl FnMut(&mut Blake2bRound)) {
    let mut remaining = rounds;
    while remaining >= SCHEDULE {
        for index in 0..u64::from(SCHEDULE) {
            params.index = index;
            round(params);
        }
        remaining -= SCHEDULE;
    }
    for index in 0..u64::from(remaining) {
        params.index = index;
        round(params);
    }
}

/// `bin/zisk`'s wrapper of ziskos's chain, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// `rounds` rounds of BLAKE2b's F over `state` with the message `input`, round `r`
        /// taking permutation `r mod 10`.
        pub fn guest_zisk_blake2b_rounds_chain(
            rounds: u32,
            state: *mut [u64; 16],
            input: *const [u64; 16],
        );
    }
}

/// What the chain computes, so the ZisK arm runs on the host in tests: its rounds one by one,
/// refusing an index the circuit would.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    pub unsafe fn guest_zisk_blake2b_rounds_chain(
        rounds: u32,
        state: *mut [u64; 16],
        input: *const [u64; 16],
    ) {
        let mut params = super::Blake2bRound {
            index: 0,
            state,
            input,
        };
        super::run(rounds, &mut params, |params| {
            assert!(
                params.index < 10,
                "blake2b_round with index {}",
                params.index
            );
            // SAFETY: the caller passes live operands.
            let (state, input) = unsafe { (&mut *params.state, &*params.input) };
            crate::host::blake2f::round(state, input, params.index as usize);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crypto, HostCrypto};

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn check(rounds: u32, h: &[u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool) {
        let mut ours = *h;
        compress(rounds, &mut ours, m, t, last);
        let mut host = *h;
        HostCrypto.blake2f(rounds, &mut host, m, t, last);
        assert_eq!(ours, host, "rounds {rounds}, last {last}");
    }

    #[test]
    fn eip152_vectors() {
        // `name \t input \t output`; the 213-byte inputs with a valid flag reach F.
        let text = include_str!("../tests/data/blake2f.tsv");
        let mut checked = 0;
        for line in text
            .lines()
            .filter(|line| !line.starts_with('#') && !line.is_empty())
        {
            let fields: Vec<&str> = line.split('\t').collect();
            let [name, input, output] = fields[..] else {
                panic!("malformed vector line: {line}");
            };
            let input = primitives::hex::decode(input).expect("input hex");
            if input.len() != 213 || input[212] > 1 {
                continue;
            }
            let words = |bytes: &[u8]| -> Vec<u64> {
                bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|chunk| u64::from_le_bytes(*chunk))
                    .collect()
            };
            let rounds = u32::from_be_bytes(input[..4].try_into().unwrap());
            let mut h: [u64; 8] = words(&input[4..68]).try_into().unwrap();
            let m: [u64; 16] = words(&input[68..196]).try_into().unwrap();
            let t: [u64; 2] = words(&input[196..212]).try_into().unwrap();
            compress(rounds, &mut h, &m, &t, input[212] == 1);
            let got: Vec<u8> = h.iter().flat_map(|word| word.to_le_bytes()).collect();
            assert_eq!(primitives::hex::encode(&got), output, "{name}");
            checked += 1;
        }
        assert_eq!(checked, 4, "EIP-152 vectors 4 to 7");
    }

    #[test]
    fn both_arms_agree_around_every_group_of_ten() {
        let mut state = 0xb1a4e2b_u64;
        let counts = [
            0, 1, 2, 9, 10, 11, 12, 19, 20, 21, 29, 30, 31, 99, 100, 101, 1000, 65535,
        ];
        for rounds in counts {
            for last in [false, true] {
                for _ in 0..4 {
                    let h = core::array::from_fn(|_| next(&mut state));
                    let m = core::array::from_fn(|_| next(&mut state));
                    let t = core::array::from_fn(|_| next(&mut state));
                    check(rounds, &h, &m, &t, last);
                }
            }
        }
    }

    #[test]
    fn both_arms_agree_on_random_inputs() {
        let mut state = 0xf_u64;
        for _ in 0..2_000 {
            let rounds = (next(&mut state) % 64) as u32;
            let last = next(&mut state) & 1 == 1;
            let h = core::array::from_fn(|_| next(&mut state));
            let m = core::array::from_fn(|_| next(&mut state));
            let t = core::array::from_fn(|_| next(&mut state));
            check(rounds, &h, &m, &t, last);
        }
    }

    #[test]
    fn each_input_word_reaches_its_place() {
        // One word set at a time, so a swapped t, a word of h or m out of place, or a flag
        // ignored gives a different state than the host arm's.
        for rounds in [0, 1, 12] {
            for last in [false, true] {
                for at in 0..8 {
                    let mut h = [0u64; 8];
                    h[at] = 0x0102_0304_0506_0708;
                    check(rounds, &h, &[0; 16], &[0; 2], last);
                }
                for at in 0..16 {
                    let mut m = [0u64; 16];
                    m[at] = 0x0102_0304_0506_0708;
                    check(rounds, &[0; 8], &m, &[0; 2], last);
                }
                for at in 0..2 {
                    let mut t = [0u64; 2];
                    t[at] = 0x0102_0304_0506_0708;
                    check(rounds, &[0; 8], &[0; 16], &t, last);
                }
            }
        }
    }

    #[test]
    fn the_index_follows_the_schedule_up_to_u32_max_rounds() {
        let mut v = [0u64; 16];
        let m = [0u64; 16];
        for rounds in [0, 1, 9, 10, 11, 12, 20, u32::MAX] {
            let mut params = Blake2bRound {
                index: u64::MAX,
                state: &raw mut v,
                input: &m,
            };
            let mut calls = 0u64;
            let mut expected = 0u64;
            run(rounds, &mut params, |params| {
                assert_eq!(params.index, expected, "rounds {rounds}, call {calls}");
                calls += 1;
                expected = if expected == 9 { 0 } else { expected + 1 };
            });
            assert_eq!(calls, u64::from(rounds));
        }
    }
}
