#![forbid(unsafe_code)]

//! Deterministic PRNG (SplitMix64 + Xoshiro256++) and TigerBeetle-style
//! per-seed `SwarmConfig` randomization.
//!
//! Zero OS entropy, zero wall-clock time, zero hash-randomization leakage:
//! given a single 64-bit `seed`, every decision and swarm parameter is 100%
//! bit-for-bit reproducible across runs and platforms.

/// Deterministic Xoshiro256++ PRNG seeded via SplitMix64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoprRng {
    s: [u64; 4],
}

impl VoprRng {
    pub fn from_seed(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut next_sm64 = || {
            z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut x = z;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        let mut s = [next_sm64(), next_sm64(), next_sm64(), next_sm64()];
        if s == [0, 0, 0, 0] {
            s[0] = 1;
        }
        Self { s }
    }

    /// Derive an independent child stream from `(parent_seed, domain_tag)`.
    pub fn derive(&mut self, domain_tag: u64) -> Self {
        let mixed = self.next_u64() ^ domain_tag.rotate_left(17);
        Self::from_seed(mixed)
    }

    pub fn next_u64(&mut self) -> u64 {
        let result = self.s[0]
            .wrapping_add(self.s[3])
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    /// Returns a uniform value in `0..bound` (or `0` if `bound == 0`).
    pub fn gen_range_u64(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        // Rejection sampling to avoid modulo bias.
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let r = self.next_u64();
            if r >= threshold {
                return r % bound;
            }
        }
    }

    /// Returns a uniform value in `low..=high`.
    pub fn gen_inclusive(&mut self, low: u64, high: u64) -> u64 {
        if low >= high {
            return low;
        }
        low + self.gen_range_u64(high - low + 1)
    }

    /// Returns a uniform `usize` in `low..=high`.
    pub fn gen_inclusive_usize(&mut self, low: usize, high: usize) -> usize {
        self.gen_inclusive(low as u64, high as u64) as usize
    }

    /// Returns `true` with probability `pct / 100`.
    pub fn chance_pct(&mut self, pct: u8) -> bool {
        if pct == 0 {
            return false;
        }
        if pct >= 100 {
            return true;
        }
        self.gen_range_u64(100) < u64::from(pct)
    }
}

/// TigerBeetle-style randomized swarm configuration derived deterministically from a seed.
///
/// Different seeds explore vastly different operating regimes (shallow vs deep reorgs,
/// quiet vs aggressive crash storms, frequent partitions vs Byzantine floods).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmConfig {
    pub seed: u64,
    pub honest_nodes: usize,
    pub byzantine_peers: usize,
    pub max_reorg_depth: usize,
    pub payload_cadence: usize,
    pub reorg_prob_pct: u8,
    pub invalid_block_prob_pct: u8,
    pub missed_slot_prob_pct: u8,
    pub partition_prob_pct: u8,
    pub reorder_delay_prob_pct: u8,
    pub crash_prob_pct: u8,
    pub volatile_drop_all_prob_pct: u8,
    pub byzantine_attack_prob_pct: u8,
    pub l2_l1_reorg_prob_pct: u8,
    pub l2_gas_spike_prob_pct: u8,
    pub l2_stale_rpc_prob_pct: u8,
    pub l2_tx_drop_prob_pct: u8,
}

impl SwarmConfig {
    /// Derives a randomized yet 100% reproducible swarm profile from `seed`.
    pub fn from_seed(seed: u64) -> Self {
        let mut rng = VoprRng::from_seed(seed ^ 0x57a2_cafe_babe_d00d);
        Self {
            seed,
            honest_nodes: rng.gen_inclusive_usize(3, 5),
            byzantine_peers: rng.gen_inclusive_usize(1, 2),
            max_reorg_depth: rng.gen_inclusive_usize(2, 16),
            payload_cadence: rng.gen_inclusive_usize(1, 3),
            reorg_prob_pct: rng.gen_inclusive(18, 45) as u8,
            invalid_block_prob_pct: rng.gen_inclusive(15, 35) as u8,
            missed_slot_prob_pct: rng.gen_inclusive(8, 22) as u8,
            partition_prob_pct: rng.gen_inclusive(12, 32) as u8,
            reorder_delay_prob_pct: rng.gen_inclusive(15, 45) as u8,
            crash_prob_pct: rng.gen_inclusive(12, 28) as u8,
            volatile_drop_all_prob_pct: rng.gen_inclusive(40, 85) as u8,
            byzantine_attack_prob_pct: rng.gen_inclusive(25, 55) as u8,
            l2_l1_reorg_prob_pct: rng.gen_inclusive(15, 40) as u8,
            l2_gas_spike_prob_pct: rng.gen_inclusive(15, 35) as u8,
            l2_stale_rpc_prob_pct: rng.gen_inclusive(20, 45) as u8,
            l2_tx_drop_prob_pct: rng.gen_inclusive(15, 35) as u8,
        }
    }
}
