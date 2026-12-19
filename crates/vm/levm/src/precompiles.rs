use bytes::{Buf, Bytes};
use ethrex_common::H160;
use ethrex_common::seeded_hash::SeededState;
use ethrex_common::utils::u256_from_big_endian_const;
use ethrex_common::{
    Address, H256, U256, types::Fork, types::Fork::*, utils::u256_from_big_endian,
};
use ethrex_crypto::{Crypto, CryptoError};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry};
use std::sync::RwLock;

use crate::gas_cost::{MODEXP_STATIC_COST, P256_VERIFY_COST};
use crate::vm::VMType;
use crate::{
    constants::VERSIONED_HASH_VERSION_KZG,
    errors::{ExceptionalHalt, InternalError, PrecompileError, VMError},
    gas_cost::{
        self, BLAKE2F_ROUND_COST, BLS12_381_G1_K_DISCOUNT, BLS12_381_G1ADD_COST,
        BLS12_381_G2_K_DISCOUNT, BLS12_381_G2ADD_COST, BLS12_381_MAP_FP_TO_G1_COST,
        BLS12_381_MAP_FP2_TO_G2_COST, ECADD_COST, ECMUL_COST, G1_MUL_COST, G2_MUL_COST,
        POINT_EVALUATION_COST,
    },
};

pub const BLAKE2F_ELEMENT_SIZE: usize = 8;

pub const SIZE_PRECOMPILES_PRE_CANCUN: u64 = 9;
pub const SIZE_PRECOMPILES_CANCUN: u64 = 10;
pub const SIZE_PRECOMPILES_PRAGUE: u64 = 17;

pub const BLS12_381_G1_MSM_PAIR_LENGTH: usize = 160;
pub const BLS12_381_G2_MSM_PAIR_LENGTH: usize = 288;
pub const BLS12_381_PAIRING_CHECK_PAIR_LENGTH: usize = 384;

const BLS12_381_FP2_VALID_INPUT_LENGTH: usize = 128;
const BLS12_381_FP_VALID_INPUT_LENGTH: usize = 64;

pub const FIELD_ELEMENT_WITHOUT_PADDING_LENGTH: usize = 48;
pub const PADDED_FIELD_ELEMENT_SIZE_IN_BYTES: usize = 64;

pub const G1_POINT_AT_INFINITY: [u8; 128] = [0_u8; 128];
pub const G2_POINT_AT_INFINITY: [u8; 256] = [0_u8; 256];

/// Precomputed result for MAP_FP2_TO_G2 when input is (Fp::zero(), Fp::zero()).
/// The bls12_381 crate's map_to_curve does not handle the zero Fp2 case correctly,
/// so we return the known-correct padded result directly.
const FP2_ZERO_MAPPED_TO_G2: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 131, 32, 137, 110, 201, 238, 249, 213, 230,
    25, 132, 141, 194, 156, 226, 102, 244, 19, 208, 45, 211, 29, 155, 157, 68, 236, 12, 121, 205,
    97, 241, 139, 7, 93, 219, 166, 215, 189, 32, 183, 255, 39, 164, 179, 36, 191, 206, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 103, 209, 33, 24, 181, 163, 91, 176, 45, 46, 134, 179,
    235, 250, 126, 35, 65, 13, 185, 61, 227, 159, 176, 109, 112, 37, 250, 149, 233, 111, 250, 66,
    138, 122, 39, 195, 174, 77, 212, 180, 11, 210, 81, 172, 101, 136, 146, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 2, 96, 224, 54, 68, 209, 162, 195, 33, 37, 107, 50, 70, 186, 210, 184,
    149, 202, 209, 56, 144, 203, 230, 248, 93, 245, 81, 6, 160, 211, 52, 96, 79, 177, 67, 199, 160,
    66, 216, 120, 0, 98, 113, 134, 91, 195, 89, 65, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    4, 198, 151, 119, 164, 63, 11, 218, 7, 103, 157, 88, 5, 230, 63, 24, 207, 78, 14, 124, 97, 18,
    172, 127, 112, 38, 109, 25, 155, 79, 118, 174, 39, 198, 38, 154, 60, 238, 189, 174, 48, 128,
    110, 154, 118, 170, 223, 92,
];

pub struct Precompile {
    pub address: H160,
    pub name: &'static str,
    pub active_since_fork: Fork,
}

pub const ECRECOVER: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01,
    ]),
    name: "ECREC",
    active_since_fork: Frontier,
};

pub const SHA2_256: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x02,
    ]),
    name: "SHA256",
    active_since_fork: Frontier,
};

pub const RIPEMD_160: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x03,
    ]),
    name: "RIPEMD160",
    active_since_fork: Frontier,
};

pub const IDENTITY: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x04,
    ]),
    name: "ID",
    active_since_fork: Frontier,
};

pub const MODEXP: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x05,
    ]),
    name: "MODEXP",
    active_since_fork: Byzantium,
};

pub const ECADD: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x06,
    ]),
    name: "BN254_ADD",
    active_since_fork: Byzantium,
};

pub const ECMUL: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x07,
    ]),
    name: "BN254_MUL",
    active_since_fork: Byzantium,
};

pub const ECPAIRING: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x08,
    ]),
    name: "BN254_PAIRING",
    active_since_fork: Byzantium,
};

pub const BLAKE2F: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x09,
    ]),
    name: "BLAKE2F",
    active_since_fork: Istanbul,
};

pub const POINT_EVALUATION: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0a,
    ]),
    name: "KZG_POINT_EVALUATION",
    active_since_fork: Cancun,
};

pub const BLS12_G1ADD: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0b,
    ]),
    name: "BLS12_G1ADD",
    active_since_fork: Prague,
};

pub const BLS12_G1MSM: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0c,
    ]),
    name: "BLS12_G1MSM",
    active_since_fork: Prague,
};

pub const BLS12_G2ADD: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0d,
    ]),
    name: "BLS12_G2ADD",
    active_since_fork: Prague,
};

pub const BLS12_G2MSM: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0e,
    ]),
    name: "BLS12_G2MSM",
    active_since_fork: Prague,
};

pub const BLS12_PAIRING_CHECK: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0f,
    ]),
    name: "BLS12_PAIRING_CHECK",
    active_since_fork: Prague,
};

pub const BLS12_MAP_FP_TO_G1: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x10,
    ]),
    name: "BLS12_MAP_FP_TO_G1",
    active_since_fork: Prague,
};

pub const BLS12_MAP_FP2_TO_G2: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x11,
    ]),
    name: "BLS12_MAP_FP2_TO_G2",
    active_since_fork: Prague,
};

pub const P256VERIFY: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x00,
    ]),
    name: "P256VERIFY",
    active_since_fork: Osaka,
};

/// EXECUTE precompile address (0x0101) for Native Rollups (EIP-8079).
/// Active only on L1 at or above `Fork::LStar`. The L1-only + LStar gate is
/// enforced in `is_precompile` (the `matches!(vm_type, VMType::L1)` check);
/// `execute_precompile`'s dispatch only re-checks `fork >= LStar` and relies on
/// `is_precompile` having already rejected the L2 case at the call site.
/// NOTE: `EXECUTE` is intentionally NOT in the `PRECOMPILES` array, so its
/// `active_since_fork` below is never consulted by `precompiles_for_fork` — the
/// gating is entirely the hand-written checks above. The field is set for
/// documentation only.
pub const EXECUTE: Precompile = Precompile {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x01,
    ]),
    name: "EXECUTE",
    active_since_fork: LStar,
};

pub const PRECOMPILES: [Precompile; 18] = [
    ECRECOVER,
    SHA2_256,
    RIPEMD_160,
    IDENTITY,
    MODEXP,
    ECADD,
    ECMUL,
    ECPAIRING,
    BLAKE2F,
    POINT_EVALUATION,
    BLS12_G1ADD,
    BLS12_G1MSM,
    BLS12_G2ADD,
    BLS12_G2MSM,
    BLS12_PAIRING_CHECK,
    BLS12_MAP_FP_TO_G1,
    BLS12_MAP_FP2_TO_G2,
    P256VERIFY,
];

pub fn precompiles_for_fork(fork: Fork) -> impl Iterator<Item = Precompile> {
    PRECOMPILES
        .into_iter()
        .filter(move |precompile| precompile.active_since_fork <= fork)
}

#[inline]
pub fn is_precompile(address: &Address, fork: Fork, vm_type: VMType) -> bool {
    // All Ethereum precompiles live in 0x00..0001..0x0101; reject normal addresses in 3 instructions.
    if address.0[..18] != [0u8; 18] {
        return false;
    }
    let n = u16::from_be_bytes([address.0[18], address.0[19]]);
    if n == 0 {
        return false;
    }
    let max_contiguous: u16 = if fork >= Fork::Prague {
        17
    } else if fork >= Fork::Cancun {
        10
    } else if fork >= Fork::Istanbul {
        9
    } else if fork >= Fork::Byzantium {
        8
    } else {
        4
    };
    if n <= max_contiguous {
        return true;
    }
    if n == 0x100 {
        return fork >= Fork::Osaka || matches!(vm_type, VMType::L2(_));
    }
    if n == 0x101 {
        return fork >= Fork::LStar && matches!(vm_type, VMType::L1);
    }
    false
}

/// Precompile-dispatch changes requested by a geth State Override Set. Simulation-only:
/// this is `None` on every consensus path, in which case precompile dispatch is
/// bit-identical to [`is_precompile`].
///
/// Two independent effects, both matching geth's `StateOverride.Apply`:
///
/// - `movePrecompileToAddress` makes a destination address dispatch the precompile that
///   lives at the named source.
/// - **Any** overridden address stops dispatching as a precompile. geth does
///   `delete(precompiles, addr)` for every address in the override set, not only the
///   sources of a move, so overriding `0x04`'s balance alone takes the identity precompile
///   out of the active set and leaves an ordinary account behind.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PrecompileMoves {
    /// Overridden addresses, which no longer dispatch as precompiles.
    suppressed: BTreeSet<Address>,
    /// Destination -> the original precompile address whose implementation runs there.
    relocated: BTreeMap<Address, Address>,
}

impl PrecompileMoves {
    /// Build from the `(precompile_address, destination_address)` relocations and the full
    /// set of overridden addresses.
    ///
    /// A later pair wins if two moves name the same destination, which is also what
    /// geth's `StateOverride.Apply` does: it assigns `precompiles[dest]` per move, in
    /// address order, and only refuses a destination that is itself overridden.
    pub fn from_parts(
        moves: impl IntoIterator<Item = (Address, Address)>,
        overridden: impl IntoIterator<Item = Address>,
    ) -> Self {
        let mut result = Self {
            suppressed: overridden.into_iter().collect(),
            relocated: BTreeMap::new(),
        };
        for (source, destination) in moves {
            result.relocated.insert(destination, source);
        }
        result
    }

    pub fn is_empty(&self) -> bool {
        self.suppressed.is_empty() && self.relocated.is_empty()
    }

    /// True if `address` is overridden and so no longer dispatches as a precompile.
    pub fn is_suppressed(&self, address: &Address) -> bool {
        self.suppressed.contains(address)
    }

    /// The address whose precompile implementation should run when `address` is
    /// called, or `None` if `address` is not a relocation destination.
    pub fn source_for(&self, address: &Address) -> Option<Address> {
        self.relocated.get(address).copied()
    }
}

/// [`is_precompile`], honoring any simulation-only precompile relocations.
///
/// With `moves == None` this is exactly [`is_precompile`] — the consensus path.
#[inline(always)]
pub fn is_precompile_with_moves(
    address: &Address,
    fork: Fork,
    vm_type: VMType,
    moves: Option<&PrecompileMoves>,
) -> bool {
    let Some(moves) = moves else {
        return is_precompile(address, fork, vm_type);
    };
    // A destination wins over the address's own identity: `movePrecompileToAddress`
    // may legitimately target an address that is itself a precompile. A destination
    // cannot also be overridden — the RPC layer rejects that, as geth does — so this
    // never has to arbitrate between a relocation and a suppression.
    if let Some(source) = moves.source_for(address) {
        return is_precompile(&source, fork, vm_type);
    }
    if moves.is_suppressed(address) {
        return false;
    }
    is_precompile(address, fork, vm_type)
}

/// The address whose precompile implementation should execute for a call to
/// `address`. Identity mapping unless `address` is a relocation destination.
pub fn effective_precompile_address(address: Address, moves: Option<&PrecompileMoves>) -> Address {
    moves
        .and_then(|m| m.source_for(&address))
        .unwrap_or(address)
}

/// Upper bound on the memory one [`PrecompileCache`] may hold. A cache lives for a
/// single block, and a block's working set sits far below this, so in normal operation
/// no result is ever turned away.
pub const PRECOMPILE_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Largest precompile input that is looked up in, or added to, the [`PrecompileCache`].
/// A lookup hashes and compares the whole input, while a precompile may read only a small
/// part of it (MODEXP with zero lengths reads 96 bytes of any input), so caching a large
/// input would make a cheap call cost time in proportion to its size. Real calls, such as
/// a pairing check over a few pairs or an RSA-sized MODEXP, are far smaller.
pub const PRECOMPILE_CACHE_MAX_INPUT_BYTES: usize = 4096;

/// Number of lock shards in [`PrecompileCache`]. A call's shard follows from the seeded hash
/// of its `(address, fork, calldata)`, so calls to one hot precompile (such as `ECRECOVER` or
/// `BN254`) spread across all shards instead of queueing on one lock. Must be a power of two.
const PRECOMPILE_CACHE_SHARDS: usize = 64;

/// Bit offset of the shard index inside a call's 64-bit hash: above the low bits used for
/// table bucket indexing and below the top seven bits used for hashbrown control tags.
const PRECOMPILE_CACHE_SHARD_SHIFT: u32 = 32;

/// A cached call key: its precompile address, fork, owned calldata copy, and precomputed
/// seeded hash.
struct CallKey {
    hash: u64,
    address: Address,
    fork: Fork,
    calldata: Bytes,
}

/// Borrowed-or-owned view of a precompile call key so lookups never allocate or copy calldata.
trait CallView {
    fn call_hash(&self) -> u64;
    fn call_address(&self) -> &Address;
    fn call_fork(&self) -> Fork;
    fn call_input(&self) -> &[u8];
}

impl CallView for CallKey {
    #[inline]
    fn call_hash(&self) -> u64 {
        self.hash
    }
    #[inline]
    fn call_address(&self) -> &Address {
        &self.address
    }
    #[inline]
    fn call_fork(&self) -> Fork {
        self.fork
    }
    #[inline]
    fn call_input(&self) -> &[u8] {
        &self.calldata
    }
}

struct BorrowedCall<'a> {
    hash: u64,
    address: &'a Address,
    fork: Fork,
    calldata: &'a [u8],
}

impl CallView for BorrowedCall<'_> {
    #[inline]
    fn call_hash(&self) -> u64 {
        self.hash
    }
    #[inline]
    fn call_address(&self) -> &Address {
        self.address
    }
    #[inline]
    fn call_fork(&self) -> Fork {
        self.fork
    }
    #[inline]
    fn call_input(&self) -> &[u8] {
        self.calldata
    }
}

impl core::hash::Hash for dyn CallView + '_ {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.call_hash());
    }
}

impl PartialEq for dyn CallView + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.call_hash() == other.call_hash()
            && self.call_fork() == other.call_fork()
            && self.call_address() == other.call_address()
            && self.call_input() == other.call_input()
    }
}

impl Eq for dyn CallView + '_ {}

impl core::hash::Hash for CallKey {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        let view: &dyn CallView = self;
        core::hash::Hash::hash(view, state);
    }
}

impl PartialEq for CallKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let lhs: &dyn CallView = self;
        let rhs: &dyn CallView = other;
        lhs == rhs
    }
}

impl Eq for CallKey {}

impl<'a> core::borrow::Borrow<dyn CallView + 'a> for CallKey {
    #[inline]
    fn borrow(&self) -> &(dyn CallView + 'a) {
        self
    }
}

/// Identity hasher that forwards the precomputed seeded 64-bit hash stored in [`CallView`],
/// avoiding hashing calldata twice (once for shard selection and once for bucket lookup).
#[derive(Default)]
struct CallHasher(u64);

impl core::hash::Hasher for CallHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, _bytes: &[u8]) {
        debug_assert!(false, "CallHasher only expects write_u64");
    }
    #[inline]
    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

type PrecompileShardMap =
    HashMap<CallKey, (Bytes, u64), core::hash::BuildHasherDefault<CallHasher>>;

/// Per-block cache for precompile results shared between warmer and executor.
///
/// Holds at most its budget, [`PRECOMPILE_CACHE_MAX_BYTES`] unless built with
/// [`PrecompileCache::with_max_bytes`], as counted by [`PrecompileCache::entry_size`];
/// once full, further results are simply not cached.
/// Nothing is evicted: the cache is dropped with its block, so there is no recency worth
/// tracking, and lookups stay on the shared read lock.
pub struct PrecompileCache {
    hasher: SeededState,
    shards: [RwLock<PrecompileShardMap>; PRECOMPILE_CACHE_SHARDS],
    used_bytes: core::sync::atomic::AtomicUsize,
    payload_bytes: core::sync::atomic::AtomicUsize,
    max_bytes: usize,
}

impl Default for PrecompileCache {
    fn default() -> Self {
        Self::with_max_bytes(PRECOMPILE_CACHE_MAX_BYTES)
    }
}

impl PrecompileCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache that holds at most `max_bytes`, as counted by [`PrecompileCache::entry_size`].
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            hasher: SeededState::default(),
            shards: core::array::from_fn(|_| RwLock::default()),
            used_bytes: core::sync::atomic::AtomicUsize::new(0),
            payload_bytes: core::sync::atomic::AtomicUsize::new(0),
            max_bytes,
        }
    }

    /// Clears every cached precompile entry and resets byte accounting while preserving bounded
    /// shard table capacities for reuse by a subsequent block.
    ///
    /// Oversized shard maps (`capacity() > MAX_RECYCLED_SHARD_CAP`) are dropped and replaced with
    /// empty default tables so outlier blocks never pin large allocations.
    pub(crate) fn clear_for_recycle(self) -> Self {
        const MAX_RECYCLED_SHARD_CAP: usize = 256;
        let shards = self.shards.map(|lock| {
            let mut shard = lock
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if shard.capacity() > MAX_RECYCLED_SHARD_CAP {
                drop(shard);
                RwLock::default()
            } else {
                shard.clear();
                RwLock::new(shard)
            }
        });
        Self {
            hasher: SeededState::default(),
            shards,
            used_bytes: core::sync::atomic::AtomicUsize::new(0),
            payload_bytes: core::sync::atomic::AtomicUsize::new(0),
            max_bytes: self.max_bytes,
        }
    }

    /// O(1) lower bound covering the shard hash tables before walking cached entries.
    pub fn fixed_table_bytes(&self) -> Option<usize> {
        let mut total = 0usize;
        for shard_lock in &self.shards {
            let shard = shard_lock
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            total = total.checked_add(crate::db::hash_map_table_bytes::<CallKey, (Bytes, u64)>(
                shard.capacity(),
            ))?;
        }
        Some(total)
    }

    /// Estimates per-entry heap bytes (copied calldata and output buffers), excluding
    /// [`Self::fixed_table_bytes`], stopping early and returning `None` once `budget` is exceeded.
    pub fn estimated_entries_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let mut total = 0usize;
        for shard_lock in &self.shards {
            let shard = shard_lock
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (key, (output, _)) in shard.iter() {
                total = total
                    .checked_add(crate::db::bytes_heap_bytes(&key.calldata))?
                    .checked_add(crate::db::bytes_heap_bytes(output))?;
                if total > budget {
                    return None;
                }
            }
        }
        Some(total)
    }

    /// O(1) lower bound on [`Self::estimated_entries_bytes_bounded`], derived from the atomic
    /// `payload_bytes` counter maintained on insert (`calldata.len() + output.len()`, which
    /// never exceeds allocator-rounded buffer bytes).
    pub fn min_entries_bytes(&self) -> usize {
        self.payload_bytes
            .load(core::sync::atomic::Ordering::Acquire)
    }

    /// Estimates heap bytes retained by this cache (excluding `size_of::<Self>()`, which the
    /// enclosing owner charges once), stopping early and returning `None` as soon as the running
    /// total exceeds `budget`.
    pub fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let fixed = self.fixed_table_bytes()?;
        if fixed.checked_add(self.min_entries_bytes())? > budget {
            return None;
        }
        let entries = self.estimated_entries_bytes_bounded(budget.checked_sub(fixed)?)?;
        fixed.checked_add(entries)
    }

    /// Estimates heap bytes retained by this cache (excluding `size_of::<Self>()`, which the
    /// enclosing owner charges once), including shard hash tables plus copied calldata/output
    /// buffers.
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes_bounded(usize::MAX)
            .unwrap_or(usize::MAX)
    }

    #[inline]
    fn hash_call(&self, address: &Address, fork: Fork, calldata: &[u8]) -> u64 {
        use core::hash::{BuildHasher, Hash, Hasher};
        let mut hasher = self.hasher.build_hasher();
        address.hash(&mut hasher);
        fork.hash(&mut hasher);
        calldata.hash(&mut hasher);
        hasher.finish()
    }

    #[inline]
    fn shard_index(hash: u64) -> usize {
        const MASK: u64 = 63;
        const _: () = assert!(PRECOMPILE_CACHE_SHARDS == 64);
        usize::try_from((hash >> PRECOMPILE_CACHE_SHARD_SHIFT) & MASK).unwrap_or(0)
    }

    /// Bytes one entry is charged against the budget: its calldata and output, plus
    /// the fixed size of the key and value it is stored as. Hash-table slack is not
    /// counted, so the budget is approximate, not an exact resident size.
    pub fn entry_size(calldata_len: usize, output_len: usize) -> usize {
        calldata_len
            .saturating_add(output_len)
            .saturating_add(size_of::<(CallKey, (Bytes, u64))>())
    }

    /// Looks up a cached precompile result scoped to `(address, fork)` so fork-dependent
    /// precompile gas schedules (e.g. Prague vs Osaka `MODEXP`) never collide even if a custom
    /// [`Database`](crate::db::Database) shares one cache across forks.
    #[expect(clippy::indexing_slicing)]
    pub fn get(&self, address: &Address, fork: Fork, calldata: &[u8]) -> Option<(Bytes, u64)> {
        let hash = self.hash_call(address, fork, calldata);
        let lookup = BorrowedCall {
            hash,
            address,
            fork,
            calldata,
        };
        // Recover poisoned shard locks rather than propagating a panic; entries are pure
        // memoized precompile outputs scoped to `(address, fork, calldata)`.
        let shard = self.shards[Self::shard_index(hash)]
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let view: &dyn CallView = &lookup;
        shard.get(view).cloned()
    }

    /// Stores copies of `calldata` and `output` scoped to `(address, fork)`, never the caller's
    /// buffers: calldata can be a view of a larger allocation (the calling frame's memory, or a
    /// slice of a transaction's data), and keeping a reference would hold that whole allocation
    /// while the budget counts only the length.
    ///
    /// The copies are made only for a call that is not cached yet and fits the budget, and
    /// outside the write lock. The warmer and the executor often compute the same call, and
    /// the second insert then costs a lookup under the shared read lock and nothing more.
    #[expect(clippy::indexing_slicing)]
    pub fn insert(
        &self,
        address: Address,
        fork: Fork,
        calldata: &[u8],
        output: &[u8],
        gas_cost: u64,
    ) {
        use core::sync::atomic::Ordering;
        let entry_size = Self::entry_size(calldata.len(), output.len());
        if self
            .used_bytes
            .load(Ordering::Relaxed)
            .saturating_add(entry_size)
            > self.max_bytes
        {
            return;
        }
        let hash = self.hash_call(&address, fork, calldata);
        let shard_lock = &self.shards[Self::shard_index(hash)];
        {
            let lookup = BorrowedCall {
                hash,
                address: &address,
                fork,
                calldata,
            };
            let shard = shard_lock
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let view: &dyn CallView = &lookup;
            if shard.contains_key(view) {
                return;
            }
        }
        let payload_len = calldata.len().saturating_add(output.len());
        let key = CallKey {
            hash,
            address,
            fork,
            calldata: Bytes::copy_from_slice(calldata),
        };
        let output = Bytes::copy_from_slice(output);
        let mut shard = shard_lock
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if shard.contains_key(&key) {
            return;
        }
        // Reserve budget atomically only once we know this entry is vacant.
        let mut cur = self.used_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(entry_size) else {
                return;
            };
            if next > self.max_bytes {
                return;
            }
            match self.used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        // The warmer and the executor can both compute the same call; the result is
        // identical, so keep the first one and charge it once.
        if let Entry::Vacant(slot) = shard.entry(key) {
            slot.insert((output, gas_cost));
            self.payload_bytes.fetch_add(payload_len, Ordering::Release);
        } else {
            self.used_bytes.fetch_sub(entry_size, Ordering::AcqRel);
        }
    }
}

/// Whether `(address, len)` is eligible for [`PrecompileCache`] lookup/insertion (independent of
/// provider identity).
#[inline]
pub(crate) fn precompile_cache_eligible_input(address: Address, len: usize) -> bool {
    address != IDENTITY.address
        && !((address == SHA2_256.address || address == RIPEMD_160.address) && len < 512)
        && len <= PRECOMPILE_CACHE_MAX_INPUT_BYTES
}

type PrecompileFn = fn(&[u8], &mut u64, Fork, &dyn Crypto) -> Result<Bytes, VMError>;

#[expect(clippy::as_conversions, clippy::indexing_slicing)]
const PRECOMPILE_TABLE: [Option<PrecompileFn>; 512] = const {
    let mut precompiles = [const { None }; 512];
    precompiles[ECRECOVER.address.0[19] as usize] = Some(ecrecover as PrecompileFn);
    precompiles[IDENTITY.address.0[19] as usize] = Some(identity as PrecompileFn);
    precompiles[SHA2_256.address.0[19] as usize] = Some(sha2_256 as PrecompileFn);
    precompiles[RIPEMD_160.address.0[19] as usize] = Some(ripemd_160 as PrecompileFn);
    precompiles[MODEXP.address.0[19] as usize] = Some(modexp as PrecompileFn);
    precompiles[ECADD.address.0[19] as usize] = Some(ecadd as PrecompileFn);
    precompiles[ECMUL.address.0[19] as usize] = Some(ecmul as PrecompileFn);
    precompiles[ECPAIRING.address.0[19] as usize] = Some(ecpairing as PrecompileFn);
    precompiles[BLAKE2F.address.0[19] as usize] = Some(blake2f as PrecompileFn);
    precompiles[POINT_EVALUATION.address.0[19] as usize] = Some(point_evaluation as PrecompileFn);
    precompiles[BLS12_G1ADD.address.0[19] as usize] = Some(bls12_g1add as PrecompileFn);
    precompiles[BLS12_G1MSM.address.0[19] as usize] = Some(bls12_g1msm as PrecompileFn);
    precompiles[BLS12_G2ADD.address.0[19] as usize] = Some(bls12_g2add as PrecompileFn);
    precompiles[BLS12_G2MSM.address.0[19] as usize] = Some(bls12_g2msm as PrecompileFn);
    precompiles[BLS12_PAIRING_CHECK.address.0[19] as usize] =
        Some(bls12_pairing_check as PrecompileFn);
    precompiles[BLS12_MAP_FP_TO_G1.address.0[19] as usize] =
        Some(bls12_map_fp_to_g1 as PrecompileFn);
    precompiles[BLS12_MAP_FP2_TO_G2.address.0[19] as usize] =
        Some(bls12_map_fp2_to_g2 as PrecompileFn);
    precompiles
        [u16::from_be_bytes([P256VERIFY.address.0[18], P256VERIFY.address.0[19]]) as usize] =
        Some(p_256_verify as PrecompileFn);
    precompiles
};

#[inline]
fn lookup_table_precompile(address: Address) -> Option<PrecompileFn> {
    let [prefix @ .., hi, lo] = address.0;
    if prefix != [0u8; 18] {
        return None;
    }
    let index = usize::from(u16::from_be_bytes([hi, lo]));
    PRECOMPILE_TABLE.get(index).copied().flatten()
}

/// Whether `address` maps to a known entry in the const precompile table (excludes `EXECUTE` and
/// invalid addresses).
#[inline]
pub(crate) fn is_table_precompile(address: Address) -> bool {
    lookup_table_precompile(address).is_some()
}

pub fn execute_precompile(
    address: Address,
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    cache: Option<&PrecompileCache>,
    crypto: &dyn Crypto,
    stateless_validator: Option<&dyn crate::StatelessValidator>,
) -> Result<Bytes, VMError> {
    execute_precompile_inner(
        address,
        calldata,
        gas_remaining,
        fork,
        cache,
        crypto,
        stateless_validator,
        true,
    )
}

/// Inner dispatcher for [`execute_precompile`] used when the caller has already verified
/// `crypto.is_native_crypto()` for `cache` (avoiding a duplicate `Crypto::is_native_crypto()`
/// call or any `Crypto` call while caller memory is borrowed).
pub(crate) fn execute_precompile_with_checked_cache(
    address: Address,
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    cache: Option<&PrecompileCache>,
    crypto: &dyn Crypto,
    stateless_validator: Option<&dyn crate::StatelessValidator>,
) -> Result<Bytes, VMError> {
    execute_precompile_inner(
        address,
        calldata,
        gas_remaining,
        fork,
        cache,
        crypto,
        stateless_validator,
        false,
    )
}

#[expect(clippy::too_many_arguments)]
fn execute_precompile_inner(
    address: Address,
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    cache: Option<&PrecompileCache>,
    crypto: &dyn Crypto,
    _stateless_validator: Option<&dyn crate::StatelessValidator>,
    check_native_crypto: bool,
) -> Result<Bytes, VMError> {
    // EXECUTE precompile is dispatched before the const table (LStar runtime gate;
    // L1-only enforcement is at the is_precompile call site).
    if fork >= Fork::LStar && address == EXECUTE.address {
        return crate::execute_precompile::execute_precompile(
            calldata,
            gas_remaining,
            fork,
            crypto,
            _stateless_validator,
        );
    }

    let precompile = lookup_table_precompile(address)
        .ok_or_else(|| VMError::from(InternalError::InvalidPrecompileAddress))?;

    // Check cache AFTER resolving EXECUTE / table dispatch so invalid addresses and EXECUTE
    // never invoke `crypto.is_native_crypto()`. Gate on `crypto.is_native_crypto()` when not
    // already checked by the caller so custom providers never share entries with native execution.
    let cache = cache.filter(|_| {
        precompile_cache_eligible_input(address, calldata.len())
            && (!check_native_crypto || crypto.is_native_crypto())
    });
    if let Some((output, gas_cost)) = cache.and_then(|c| c.get(&address, fork, calldata)) {
        increase_precompile_consumed_gas(gas_cost, gas_remaining)?;
        return Ok(output);
    }

    #[cfg(feature = "perf_opcode_timings")]
    let precompile_time_start = std::time::Instant::now();

    let gas_before = *gas_remaining;
    let result = precompile(calldata, gas_remaining, fork, crypto);

    #[cfg(feature = "perf_opcode_timings")]
    {
        let time = precompile_time_start.elapsed();
        let mut timings = crate::timings::PRECOMPILES_TIMINGS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        timings.update(address, time);
    }

    // Cache result on success
    if let Some(cache) = cache
        && let Ok(output) = &result
    {
        let gas_cost = gas_before.saturating_sub(*gas_remaining);
        cache.insert(address, fork, calldata, output, gas_cost);
    }

    result
}

/// Consumes gas and if it's higher than the gas limit returns an error.
pub(crate) fn increase_precompile_consumed_gas(
    gas_cost: u64,
    gas_remaining: &mut u64,
) -> Result<(), VMError> {
    *gas_remaining = gas_remaining
        .checked_sub(gas_cost)
        .ok_or(PrecompileError::NotEnoughGas)?;
    Ok(())
}

/// When slice length is less than `target_len`, the rest is filled with zeros. If slice length is
/// more than `target_len`, the excess bytes are kept.
#[inline(always)]
pub(crate) fn fill_with_zeros(calldata: &[u8], target_len: usize) -> Cow<'_, [u8]> {
    if calldata.len() >= target_len {
        return Cow::Borrowed(calldata);
    }
    let mut padded_calldata = calldata.to_vec();
    padded_calldata.resize(target_len, 0);
    Cow::Owned(padded_calldata)
}

fn crypto_error_to_precompile(e: CryptoError) -> VMError {
    match e {
        CryptoError::InvalidPoint(_) => PrecompileError::InvalidPoint.into(),
        CryptoError::InvalidInput(_) => PrecompileError::ParsingInputError.into(),
        CryptoError::InvalidSignature => PrecompileError::ParsingInputError.into(),
        CryptoError::InvalidRecoveryId => PrecompileError::ParsingInputError.into(),
        CryptoError::RecoveryFailed => PrecompileError::ParsingInputError.into(),
        CryptoError::VerificationFailed => PrecompileError::ParsingInputError.into(),
        CryptoError::Other(_) => PrecompileError::ParsingInputError.into(),
        // Misconfiguration rather than bad input: the BLS12-381 backend is
        // unavailable (host built without `blst`, or a provider failed to
        // override the trait default). Surface it as an internal error.
        CryptoError::Unsupported(msg) => InternalError::Custom(msg.to_string()).into(),
    }
}

/// Map crypto errors for BLS12-381 G1 operations (add).
/// The old code returned BLS12381G1PointNotInCurve for invalid G1 points.
fn bls12_g1_crypto_error(e: CryptoError) -> VMError {
    match e {
        CryptoError::InvalidPoint(_) => PrecompileError::BLS12381G1PointNotInCurve.into(),
        other => crypto_error_to_precompile(other),
    }
}

/// Map crypto errors for BLS12-381 G2 operations (add).
/// The old code returned BLS12381G2PointNotInCurve for invalid G2 points.
fn bls12_g2_crypto_error(e: CryptoError) -> VMError {
    match e {
        CryptoError::InvalidPoint(_) => PrecompileError::BLS12381G2PointNotInCurve.into(),
        other => crypto_error_to_precompile(other),
    }
}

/// Map crypto errors for BLS12-381 MSM and pairing operations.
/// The old code used `G1Affine::from_uncompressed` (checked), which returned
/// ParsingInputError for any invalid point (not on curve or not in subgroup).
fn bls12_msm_pairing_crypto_error(e: CryptoError) -> VMError {
    match e {
        CryptoError::InvalidPoint(_) => PrecompileError::ParsingInputError.into(),
        other => crypto_error_to_precompile(other),
    }
}

/// ## ECRECOVER precompile.
/// Elliptic curve digital signature algorithm (ECDSA) public key recovery function.
///
/// Input is 128 bytes (padded with zeros if shorter):
///   [0..32)  : keccak-256 hash (message digest)
///   [32..64) : v (27 or 28)
///   [64..128): r||s (64 bytes)
///
/// Returns the recovered address.
pub fn ecrecover(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    use crate::gas_cost::ECRECOVER_COST;

    increase_precompile_consumed_gas(ECRECOVER_COST, gas_remaining)?;

    const INPUT_LEN: usize = 128;
    const WORD: usize = 32;

    let input = fill_with_zeros(calldata, INPUT_LEN);

    #[expect(
        clippy::indexing_slicing,
        reason = "fill_with_zeros guarantees len >= 128"
    )]
    let raw_hash: &[u8] = &input[0..WORD];
    #[expect(
        clippy::indexing_slicing,
        reason = "fill_with_zeros guarantees len >= 128"
    )]
    let raw_v: &[u8] = &input[WORD..WORD * 2];
    #[expect(
        clippy::indexing_slicing,
        reason = "fill_with_zeros guarantees len >= 128"
    )]
    let raw_sig: &[u8] = &input[WORD * 2..WORD * 2 + 64];

    // EVM expects v ∈ {27, 28}. Anything else is invalid → empty return.
    let recid_byte: u8 = match u8::try_from(u256_from_big_endian(raw_v)) {
        Ok(27) => 0,
        Ok(28) => 1,
        _ => return Ok(Bytes::new()),
    };

    let msg_hash: [u8; 32] = raw_hash
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;
    let sig: [u8; 64] = raw_sig
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let pk_hash = match crypto.secp256k1_ecrecover(&sig, recid_byte, &msg_hash) {
        Ok(h) => h,
        Err(_) => return Ok(Bytes::new()),
    };

    // Address is the last 20 bytes of the keccak hash of the public key.
    let mut out = [0u8; 32];
    out[12..32].copy_from_slice(&pk_hash[12..32]);

    Ok(Bytes::copy_from_slice(&out))
}

#[inline]
fn charge_identity_gas(len: usize, gas_remaining: &mut u64) -> Result<(), VMError> {
    let gas_cost = gas_cost::identity(len)?;
    increase_precompile_consumed_gas(gas_cost, gas_remaining)
}

/// Charges gas and executes `IDENTITY` (`0x04`) using a zero-copy owned [`Bytes`] producer.
#[inline]
pub(crate) fn identity_with_output(
    len: usize,
    gas_remaining: &mut u64,
    into_output: impl FnOnce() -> Bytes,
) -> Result<Bytes, VMError> {
    #[cfg(feature = "perf_opcode_timings")]
    let precompile_time_start = std::time::Instant::now();

    let result = charge_identity_gas(len, gas_remaining).map(|()| into_output());

    #[cfg(feature = "perf_opcode_timings")]
    {
        let time = precompile_time_start.elapsed();
        let mut timings = crate::timings::PRECOMPILES_TIMINGS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        timings.update(IDENTITY.address, time);
    }

    result
}

/// Returns the calldata received
pub fn identity(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    _crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    charge_identity_gas(calldata.len(), gas_remaining)?;

    Ok(Bytes::copy_from_slice(calldata))
}

/// Returns the calldata hashed by sha2-256 algorithm
pub fn sha2_256(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let gas_cost = gas_cost::sha2_256(calldata.len())?;

    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    let digest = crypto.sha256(calldata);
    Ok(Bytes::copy_from_slice(&digest))
}

/// Returns the calldata hashed by ripemd-160 algorithm, padded by zeros at left
pub fn ripemd_160(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let gas_cost = gas_cost::ripemd_160(calldata.len())?;

    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    let result = crypto.ripemd160(calldata);
    Ok(Bytes::copy_from_slice(&result))
}

/// Returns the number of significant bits in a big-endian byte slice (0 if all bytes are zero),
/// matching `malachite::Natural::from_power_of_2_digits_desc(8, bytes).significant_bits()` with
/// zero heap allocation.
#[inline]
fn significant_bits_be(bytes: &[u8]) -> u64 {
    for (i, &b) in bytes.iter().enumerate() {
        if b != 0 {
            let remaining_bytes =
                u64::try_from(bytes.len().saturating_sub(i).saturating_sub(1)).unwrap_or(u64::MAX);
            return remaining_bytes
                .saturating_mul(8)
                .saturating_add(8u64.saturating_sub(u64::from(b.leading_zeros())));
        }
    }
    0
}

enum ModExpHeader {
    /// Pre-Osaka fast-path: both base and modulus lengths are zero, charge static floor cost and
    /// return empty output without invoking `crypto.modexp`.
    ZeroEarlyReturn(u64),
    /// Parsed operand lengths and computed EIP-2565/7883 gas cost.
    Computed {
        base_size: usize,
        exponent_size: usize,
        modulus_size: usize,
        gas_cost: u64,
    },
}

/// Parses MODEXP's 96-byte length header and first up-to-32 exponent bytes without allocating,
/// validating Osaka length bounds and computing the exact EIP-2565/7883 gas cost.
fn modexp_parse_header(calldata: &[u8], fork: Fork) -> Result<ModExpHeader, VMError> {
    let mut header = [0u8; 96];
    let header_len = calldata.len().min(96);
    if let (Some(dst), Some(src)) = (header.get_mut(..header_len), calldata.get(..header_len)) {
        dst.copy_from_slice(src);
    }

    let base_bytes: [u8; 32] = header
        .get(0..32)
        .ok_or(InternalError::Slicing)?
        .try_into()?;
    let exp_bytes: [u8; 32] = header
        .get(32..64)
        .ok_or(InternalError::Slicing)?
        .try_into()?;
    let mod_bytes: [u8; 32] = header
        .get(64..96)
        .ok_or(InternalError::Slicing)?
        .try_into()?;

    // Defer converting to a U256 after the zero check on pre-Osaka forks.
    if fork < Fork::Osaka && base_bytes == [0u8; 32] && mod_bytes == [0u8; 32] {
        let early_cost = if fork >= Fork::Berlin {
            MODEXP_STATIC_COST
        } else {
            0
        };
        return Ok(ModExpHeader::ZeroEarlyReturn(early_cost));
    }

    let base_size = u256_from_big_endian_const::<32>(base_bytes);
    let modulus_size = u256_from_big_endian_const::<32>(mod_bytes);
    let exponent_size = u256_from_big_endian_const::<32>(exp_bytes);

    if fork >= Fork::Osaka {
        if base_size > U256::from(1024) {
            return Err(PrecompileError::ModExpBaseTooLarge.into());
        }
        if exponent_size > U256::from(1024) {
            return Err(PrecompileError::ModExpExpTooLarge.into());
        }
        if modulus_size > U256::from(1024) {
            return Err(PrecompileError::ModExpModulusTooLarge.into());
        }
    }

    // Because on some cases conversions to usize exploded before the check of the zero value could be done
    let base_size = usize::try_from(base_size).map_err(|_| PrecompileError::ParsingInputError)?;
    let exponent_size =
        usize::try_from(exponent_size).map_err(|_| PrecompileError::ParsingInputError)?;
    let modulus_size =
        usize::try_from(modulus_size).map_err(|_| PrecompileError::ParsingInputError)?;

    // Charge gas from the declared lengths BEFORE anything is sized by them. Pre-Osaka the
    // lengths are uncapped, so a caller can declare operands far larger than any gas limit
    // pays for; zero-padding them first would attempt that allocation (aborting the process
    // when it cannot be satisfied) instead of failing the call with out-of-gas. Only the
    // first 32 bytes of the exponent feed the cost (EIP-2565), so only those are read here.
    // An exponent that starts past the end of the calldata (including a start offset that
    // overflows) reads as zero, like any other missing operand bytes.
    let exponent_start = base_size.saturating_add(96);
    let exponent_head_size = exponent_size.min(32);
    let mut exponent_head = [0u8; 32];
    if exponent_head_size > 0
        && let Some(tail) = calldata.get(exponent_start..)
    {
        let copy_len = tail.len().min(exponent_head_size);
        if let (Some(dst), Some(src)) = (exponent_head.get_mut(..copy_len), tail.get(..copy_len)) {
            dst.copy_from_slice(src);
        }
    }
    let exp_head_slice = exponent_head
        .get(..exponent_head_size)
        .ok_or(InternalError::Slicing)?;

    // Compute the significant bit length of the first (up to 32) exponent bytes directly
    // without allocating a `malachite::Natural`.
    let exp_head_bits = significant_bits_be(exp_head_slice);

    let gas_cost = if fork < Fork::Berlin {
        gas_cost::modexp_eip198(exp_head_bits, base_size, exponent_size, modulus_size)?
    } else {
        gas_cost::modexp_with_head_bits(
            exp_head_bits,
            base_size,
            exponent_size,
            modulus_size,
            fork,
        )?
    };

    Ok(ModExpHeader::Computed {
        base_size,
        exponent_size,
        modulus_size,
        gas_cost,
    })
}

/// Returns the maximum prefix length of `calldata` that `modexp` will actually read before
/// invoking `crypto.modexp`, or `None` if `modexp` will fail validation / OOG or return early
/// without invoking `Crypto`.
pub(crate) fn modexp_snapshot_len(calldata: &[u8], avail_gas: u64, fork: Fork) -> Option<usize> {
    let ModExpHeader::Computed {
        base_size,
        exponent_size,
        modulus_size,
        gas_cost,
    } = modexp_parse_header(calldata, fork).ok()?
    else {
        return None;
    };
    if gas_cost > avail_gas || (base_size == 0 && modulus_size == 0) {
        return None;
    }
    let modulus_limit = 96usize
        .checked_add(base_size)?
        .checked_add(exponent_size)?
        .checked_add(modulus_size)?;
    Some(calldata.len().min(modulus_limit))
}

/// Returns the result of the module-exponentiation operation
pub fn modexp(
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let (base_size, exponent_size, modulus_size, gas_cost) =
        match modexp_parse_header(calldata, fork)? {
            ModExpHeader::ZeroEarlyReturn(static_cost) => {
                // On Berlin or newer there is a floor cost for the modexp precompile
                increase_precompile_consumed_gas(static_cost, gas_remaining)?;
                return Ok(Bytes::new());
            }
            ModExpHeader::Computed {
                base_size,
                exponent_size,
                modulus_size,
                gas_cost,
            } => (base_size, exponent_size, modulus_size, gas_cost),
        };

    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    if base_size == 0 && modulus_size == 0 {
        return Ok(Bytes::new());
    }

    // The gas just charged bounds the declared lengths, so the operands can be materialized.
    let base_limit = base_size.checked_add(96).ok_or(InternalError::Overflow)?;

    let exponent_limit = exponent_size
        .checked_add(base_limit)
        .ok_or(InternalError::Overflow)?;

    let modulus_limit = modulus_size
        .checked_add(exponent_limit)
        .ok_or(InternalError::Overflow)?;

    if fork >= Fork::Osaka && crypto.is_native_keccak256() && calldata.len() <= exponent_limit {
        return Ok(Bytes::from(vec![0u8; modulus_size]));
    }

    let b = get_slice_or_default(calldata, 96, base_limit, base_size)?;
    let e = get_slice_or_default(calldata, base_limit, exponent_limit, exponent_size)?;
    let m = get_slice_or_default(calldata, exponent_limit, modulus_limit, modulus_size)?;

    let result = crypto
        .modexp(&b, &e, &m)
        .map_err(|_| VMError::from(PrecompileError::ParsingInputError))?;

    let res_bytes = increase_left_pad(&Bytes::from(result), modulus_size);

    Ok(res_bytes.slice(..modulus_size))
}

/// This function returns the slice between the lower and upper limit of the calldata (as a vector),
/// padding with zeros at the end if necessary.
///
/// Uses Cow so that the best case of no resizing doesn't require an allocation. Fails with
/// out-of-gas when the host cannot provide `size_to_expand` bytes: the gas charged for them
/// bounds the size under any real gas limit, but a simulation run without one can pay for an
/// operand no machine can allocate, and that must fail the call rather than abort the process.
#[expect(clippy::indexing_slicing, reason = "bounds checked")]
fn get_slice_or_default<'c>(
    calldata: &'c [u8],
    lower_limit: usize,
    upper_limit: usize,
    size_to_expand: usize,
) -> Result<Cow<'c, [u8]>, VMError> {
    let upper_limit = calldata.len().min(upper_limit);
    if let Some(data) = calldata.get(lower_limit..upper_limit)
        && !data.is_empty()
    {
        if data.len() == size_to_expand {
            return Ok(data.into());
        }
        let mut extended = Vec::new();
        extended
            .try_reserve_exact(size_to_expand)
            .map_err(|_| ExceptionalHalt::OutOfGas)?;
        let copy_size = size_to_expand.min(data.len());
        extended.extend_from_slice(&data[..copy_size]);
        extended.resize(size_to_expand, 0);
        return Ok(extended.into());
    }
    Ok(Vec::new().into())
}

/// If the result size is less than needed, pads left with zeros.
#[inline(always)]
pub fn increase_left_pad(result: &Bytes, m_size: usize) -> Bytes {
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "overflow checked with the if condition, bounds checked"
    )]
    if result.len() < m_size {
        let mut padded_result = vec![0u8; m_size];
        let size_diff = m_size - result.len();
        padded_result[size_diff..].copy_from_slice(result);

        padded_result.into()
    } else {
        // this clone is cheap (Arc)
        result.clone()
    }
}

/// Makes a point addition on the elliptic curve 'alt_bn128'
pub fn ecadd(
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    // If calldata does not reach the required length, we should fill the rest with zeros
    let calldata = fill_with_zeros(calldata, 128);

    let cost = if fork < Fork::Istanbul {
        gas_cost::ECADD_COST_BYZANTIUM
    } else {
        ECADD_COST
    };
    increase_precompile_consumed_gas(cost, gas_remaining)?;

    let (Some(first_point), Some(second_point)) =
        (parse_bn254_g1(&calldata, 0), parse_bn254_g1(&calldata, 64))
    else {
        return Err(InternalError::Slicing.into());
    };
    validate_bn254_g1_coords(&first_point)?;
    validate_bn254_g1_coords(&second_point)?;

    #[expect(clippy::indexing_slicing, reason = "calldata padded to 128 bytes")]
    let result = crypto
        .bn254_g1_add(&calldata[..64], &calldata[64..128])
        .map_err(crypto_error_to_precompile)?;

    Ok(Bytes::copy_from_slice(&result))
}

/// Makes a scalar multiplication on the elliptic curve 'alt_bn128'
pub fn ecmul(
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    // If calldata does not reach the required length, we should fill the rest with zeros
    let calldata = fill_with_zeros(calldata, 96);
    let cost = if fork < Fork::Istanbul {
        gas_cost::ECMUL_COST_BYZANTIUM
    } else {
        ECMUL_COST
    };
    increase_precompile_consumed_gas(cost, gas_remaining)?;

    let (Some(g1), Some(_scalar)) = (
        parse_bn254_g1(&calldata, 0),
        parse_bn254_scalar(&calldata, 64),
    ) else {
        return Err(InternalError::Slicing.into());
    };
    validate_bn254_g1_coords(&g1)?;

    #[expect(clippy::indexing_slicing, reason = "calldata padded to 96 bytes")]
    let result = crypto
        .bn254_g1_mul(&calldata[..64], &calldata[64..96])
        .map_err(crypto_error_to_precompile)?;

    Ok(Bytes::copy_from_slice(&result))
}

const ALT_BN128_PRIME: U256 = U256([
    0x3c208c16d87cfd47,
    0x97816a916871ca8d,
    0xb85045b68181585d,
    0x30644e72e131a029,
]);

pub struct G1(U256, U256);
impl G1 {
    /// According to EIP-197, the point at infinity (also called neutral element of G1 or zero) is encoded as (0, 0)
    pub fn is_zero(&self) -> bool {
        self.0.is_zero() && self.1.is_zero()
    }
}
pub struct G2(U256, U256, U256, U256);
impl G2 {
    /// According to EIP-197, the point at infinity (also called neutral element of G2 or zero) is encoded as (0, 0, 0, 0)
    pub fn is_zero(&self) -> bool {
        self.0.is_zero() && self.1.is_zero() && self.2.is_zero() && self.3.is_zero()
    }
}

/// Parses 32 bytes as BN254 scalar
#[inline]
fn parse_bn254_scalar(buf: &[u8], offset: usize) -> Option<U256> {
    buf.get(offset..offset.checked_add(32)?)
        .map(u256_from_big_endian)
}

/// Parses 64 bytes as a BN254 G1 point
#[inline]
fn parse_bn254_g1(buf: &[u8], offset: usize) -> Option<G1> {
    let chunk = buf.get(offset..offset.checked_add(64)?)?;
    let (x_bytes, y_bytes) = chunk.split_at_checked(32)?;
    Some(G1(
        u256_from_big_endian(x_bytes),
        u256_from_big_endian(y_bytes),
    ))
}

/// Parses 128 bytes as a BN254 G2 point
fn parse_bn254_g2(buf: &[u8], offset: usize) -> Option<G2> {
    let chunk = buf.get(offset..offset.checked_add(128)?)?;
    let (g2_xy, rest) = chunk.split_at_checked(32)?;
    let (g2_xx, rest) = rest.split_at_checked(32)?;
    let (g2_yy, g2_yx) = rest.split_at_checked(32)?;
    Some(G2(
        u256_from_big_endian(g2_xx),
        u256_from_big_endian(g2_xy),
        u256_from_big_endian(g2_yx),
        u256_from_big_endian(g2_yy),
    ))
}

#[inline]
fn validate_bn254_g1_coords(g1: &G1) -> Result<(), VMError> {
    // check each element is in field
    if g1.0 >= ALT_BN128_PRIME || g1.1 >= ALT_BN128_PRIME {
        return Err(PrecompileError::CoordinateExceedsFieldModulus.into());
    }
    Ok(())
}

#[inline]
fn validate_bn254_g2_coords(g2: &G2) -> Result<(), VMError> {
    // check each element is in field
    if g2.0 >= ALT_BN128_PRIME
        || g2.1 >= ALT_BN128_PRIME
        || g2.2 >= ALT_BN128_PRIME
        || g2.3 >= ALT_BN128_PRIME
    {
        return Err(PrecompileError::CoordinateExceedsFieldModulus.into());
    }
    Ok(())
}

/// Performs a bilinear pairing on points on the elliptic curve 'alt_bn128', returns 1 on success and 0 on failure
pub fn ecpairing(
    calldata: &[u8],
    gas_remaining: &mut u64,
    fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    // The input must always be a multiple of 192 (6 32-byte values)
    if !calldata.len().is_multiple_of(192) {
        return Err(PrecompileError::ParsingInputError.into());
    }

    let inputs_amount = calldata.len() / 192;
    let gas_cost = if fork < Fork::Istanbul {
        gas_cost::ecpairing_byzantium(inputs_amount)?
    } else {
        gas_cost::ecpairing(inputs_amount)?
    };
    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    let mut pairs: Vec<(&[u8], &[u8])> = Vec::new();
    for input in calldata.as_chunks::<192>().0 {
        let (Some(g1), Some(g2)) = (parse_bn254_g1(input, 0), parse_bn254_g2(input, 64)) else {
            return Err(InternalError::Slicing.into());
        };
        validate_bn254_g1_coords(&g1)?;
        validate_bn254_g2_coords(&g2)?;
        pairs.push((&input[..64], &input[64..192]));
    }

    let pairing_check = if pairs.is_empty() {
        true
    } else {
        crypto
            .bn254_pairing_check(&pairs)
            .map_err(crypto_error_to_precompile)?
    };

    let mut result = [0; 32];
    result[31] = u8::from(pairing_check);
    Ok(Bytes::from_owner(result))
}

/// Returns the result of Blake2 hashing algorithm given a certain parameters from the calldata.
pub fn blake2f(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    if calldata.len() != 213 {
        return Err(PrecompileError::ParsingInputError.into());
    }

    #[expect(clippy::indexing_slicing, reason = "length checked above")]
    let mut calldata = &calldata[..213];

    let rounds = calldata.get_u32();

    let gas_cost = u64::from(rounds) * BLAKE2F_ROUND_COST;
    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    let mut h = [0; 8];

    h.copy_from_slice(&std::array::from_fn::<u64, 8, _>(|_| calldata.get_u64_le()));

    let mut m = [0; 16];

    m.copy_from_slice(&std::array::from_fn::<u64, 16, _>(|_| {
        calldata.get_u64_le()
    }));

    let mut t = [0; 2];
    t.copy_from_slice(&std::array::from_fn::<u64, 2, _>(|_| calldata.get_u64_le()));

    let f = calldata.get_u8();
    if f != 0 && f != 1 {
        return Err(PrecompileError::ParsingInputError.into());
    }
    let f = f == 1;

    crypto.blake2_compress(rounds, &mut h, m, t, f);

    let mut output = [0u8; 64];
    for (chunk, value) in output.as_chunks_mut::<8>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    Ok(Bytes::copy_from_slice(&output))
}

/// Converts the provided commitment to match the provided versioned_hash.
fn kzg_commitment_to_versioned_hash(commitment_bytes: &[u8; 48], crypto: &dyn Crypto) -> H256 {
    let mut versioned_hash: [u8; 32] = crypto.sha256(commitment_bytes);
    versioned_hash[0] = VERSIONED_HASH_VERSION_KZG;
    versioned_hash.into()
}

const POINT_EVALUATION_OUTPUT_BYTES: [u8; 64] = [
    // Big endian FIELD_ELEMENTS_PER_BLOB bytes
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00,
    // Big endian BLS_MODULUS bytes
    0x73, 0xED, 0xA7, 0x53, 0x29, 0x9D, 0x7D, 0x48, 0x33, 0x39, 0xD8, 0x08, 0x09, 0xA1, 0xD8, 0x05,
    0x53, 0xBD, 0xA4, 0x02, 0xFF, 0xFE, 0x5B, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01,
];

/// Makes verifications on the received point, proof and commitment, if true returns a constant value
fn point_evaluation(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    if calldata.len() != 192 {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // Consume gas
    let gas_cost = POINT_EVALUATION_COST;
    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    // Parse inputs
    let versioned_hash: [u8; 32] = calldata
        .get(..32)
        .ok_or(InternalError::Slicing)?
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let z: [u8; 32] = calldata
        .get(32..64)
        .ok_or(InternalError::Slicing)?
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let y: [u8; 32] = calldata
        .get(64..96)
        .ok_or(InternalError::Slicing)?
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let commitment: [u8; 48] = calldata
        .get(96..144)
        .ok_or(InternalError::Slicing)?
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let proof: [u8; 48] = calldata
        .get(144..192)
        .ok_or(InternalError::Slicing)?
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    // Perform the evaluation

    // This checks if the commitment is equal to the versioned hash
    if kzg_commitment_to_versioned_hash(&commitment, crypto) != H256::from(versioned_hash) {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // This verifies the proof from a point (z, y) and a commitment
    crypto
        .verify_kzg_proof(&z, &y, &commitment, &proof)
        .map_err(|_| VMError::from(PrecompileError::ParsingInputError))?;

    // The first 32 bytes consist of the number of field elements in the blob, and the
    // other 32 bytes consist of the modulus used in the BLS signature scheme.
    Ok(Bytes::from_static(&POINT_EVALUATION_OUTPUT_BYTES))
}

/// Signature verification in the "secp256r1" elliptic curve
/// If the verification succeeds, returns 1 in a 32-bit big-endian format.
/// If the verification fails, returns an empty `Bytes` object.
/// Implemented following https://github.com/ethereum/EIPs/blob/master/EIPS/eip-7951.md
pub fn p_256_verify(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    increase_precompile_consumed_gas(P256_VERIFY_COST, gas_remaining)
        .map_err(|_| PrecompileError::NotEnoughGas)?;

    // Validate input data length is 160 bytes
    if calldata.len() != 160 {
        return Ok(Bytes::new());
    }

    // Parse parameters
    #[expect(
        clippy::indexing_slicing,
        reason = "length of the calldata is checked before slicing"
    )]
    let msg: &[u8; 32] = calldata[0..32].try_into()?;
    #[expect(clippy::indexing_slicing, reason = "length checked")]
    let r: &[u8; 32] = calldata[32..64].try_into()?;
    #[expect(clippy::indexing_slicing, reason = "length checked")]
    let s: &[u8; 32] = calldata[64..96].try_into()?;
    #[expect(clippy::indexing_slicing, reason = "length checked")]
    let pk_x: &[u8; 32] = calldata[96..128].try_into()?;
    #[expect(clippy::indexing_slicing, reason = "length checked")]
    let pk_y: &[u8; 32] = calldata[128..160].try_into()?;

    // Build 64-byte sig (r||s) and 64-byte pk (x||y)
    let mut sig_bytes = [0u8; 64];
    sig_bytes[..32].copy_from_slice(r);
    sig_bytes[32..].copy_from_slice(s);

    let mut pk_bytes = [0u8; 64];
    pk_bytes[..32].copy_from_slice(pk_x);
    pk_bytes[32..].copy_from_slice(pk_y);

    let success = crypto.secp256r1_verify(msg, &sig_bytes, &pk_bytes);

    // If the verification succeeds, returns 1 in a 32-bit big-endian format.
    // If the verification fails, returns an empty `Bytes` object.
    if success {
        const RESULT: [u8; 32] = [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 1,
        ];
        Ok(Bytes::from_static(&RESULT))
    } else {
        Ok(Bytes::new())
    }
}

/// Parse a 64-byte padded BLS12-381 field element into a 48-byte unpadded element.
/// The first 16 bytes must be zero (padding). Returns error if padding is invalid.
fn parse_bls12_padded_fp(padded: &[u8; 64]) -> Result<[u8; 48], VMError> {
    if padded[..16] != [0u8; 16] {
        return Err(PrecompileError::ParsingInputError.into());
    }
    let fp: [u8; 48] = padded[16..64]
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;
    Ok(fp)
}

pub fn bls12_g1add(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let (x_data, calldata) = calldata
        .split_first_chunk::<128>()
        .ok_or(PrecompileError::ParsingInputError)?;
    let (y_data, calldata) = calldata
        .split_first_chunk::<128>()
        .ok_or(PrecompileError::ParsingInputError)?;
    if !calldata.is_empty() {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // Apply precompile gas cost.
    increase_precompile_consumed_gas(BLS12_381_G1ADD_COST, gas_remaining)
        .map_err(|_| PrecompileError::NotEnoughGas)?;

    // Parse two 128-byte padded G1 points into 48-byte unpadded coordinates.
    let ax = parse_bls12_padded_fp(
        x_data[..64]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let ay = parse_bls12_padded_fp(
        x_data[64..128]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let bx = parse_bls12_padded_fp(
        y_data[..64]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let by = parse_bls12_padded_fp(
        y_data[64..128]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;

    let result = crypto
        .bls12_381_g1_add((ax, ay), (bx, by))
        .map_err(bls12_g1_crypto_error)?;

    // Re-pad the 96-byte unpadded result (x||y each 48 bytes) to 128 bytes.
    let mut output = [0u8; 128];
    output[16..64].copy_from_slice(&result[..48]);
    output[80..128].copy_from_slice(&result[48..96]);
    Ok(Bytes::copy_from_slice(&output))
}

#[allow(clippy::type_complexity)]
pub(crate) fn decode_bls12_g1msm(
    calldata: &[u8],
    gas_remaining: &mut u64,
) -> Result<Vec<(([u8; 48], [u8; 48]), [u8; 32])>, VMError> {
    if calldata.is_empty() || !calldata.len().is_multiple_of(BLS12_381_G1_MSM_PAIR_LENGTH) {
        return Err(PrecompileError::ParsingInputError.into());
    }

    let k = calldata.len() / BLS12_381_G1_MSM_PAIR_LENGTH;
    let required_gas = gas_cost::bls12_msm(k, &BLS12_381_G1_K_DISCOUNT, G1_MUL_COST)?;
    increase_precompile_consumed_gas(required_gas, gas_remaining)?;

    #[allow(clippy::type_complexity)]
    let mut pairs: Vec<(([u8; 48], [u8; 48]), [u8; 32])> = Vec::with_capacity(k);

    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "bounds checked"
    )]
    for i in 0..k {
        let point_offset = i * BLS12_381_G1_MSM_PAIR_LENGTH;
        let scalar_offset = point_offset + 128;
        let pair_end = scalar_offset + 32;

        let point_bytes = &calldata[point_offset..scalar_offset];
        let scalar_bytes = &calldata[scalar_offset..pair_end];

        let px = parse_bls12_padded_fp(
            point_bytes[..64]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let py = parse_bls12_padded_fp(
            point_bytes[64..128]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let scalar: [u8; 32] = scalar_bytes
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?;

        pairs.push(((px, py), scalar));
    }

    Ok(pairs)
}

#[allow(clippy::type_complexity)]
pub(crate) fn eval_bls12_g1msm(
    pairs: &[(([u8; 48], [u8; 48]), [u8; 32])],
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let result = crypto
        .bls12_381_g1_msm(pairs)
        .map_err(bls12_msm_pairing_crypto_error)?;

    // Re-pad output: 96-byte result → 128-byte padded
    let mut output = [0u8; 128];
    output[16..64].copy_from_slice(&result[..48]);
    output[80..128].copy_from_slice(&result[48..96]);
    Ok(Bytes::copy_from_slice(&output))
}

pub fn bls12_g1msm(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let pairs = decode_bls12_g1msm(calldata, gas_remaining)?;
    eval_bls12_g1msm(&pairs, crypto)
}

#[allow(clippy::type_complexity)]
fn decode_bls12_g2add(
    calldata: &[u8],
    gas_remaining: &mut u64,
) -> Result<
    (
        ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
        ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    ),
    VMError,
> {
    let (x_data, calldata) = calldata
        .split_first_chunk::<256>()
        .ok_or(PrecompileError::ParsingInputError)?;
    let (y_data, calldata) = calldata
        .split_first_chunk::<256>()
        .ok_or(PrecompileError::ParsingInputError)?;
    if !calldata.is_empty() {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // Apply precompile gas cost.
    increase_precompile_consumed_gas(BLS12_381_G2ADD_COST, gas_remaining)
        .map_err(|_| PrecompileError::NotEnoughGas)?;

    // Parse two 256-byte padded G2 points into four 48-byte unpadded coordinates each.
    // G2 point layout: x_0(64) || x_1(64) || y_0(64) || y_1(64) = 256 bytes
    let ax0 = parse_bls12_padded_fp(
        x_data[0..64]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let ax1 = parse_bls12_padded_fp(
        x_data[64..128]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let ay0 = parse_bls12_padded_fp(
        x_data[128..192]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let ay1 = parse_bls12_padded_fp(
        x_data[192..256]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;

    let bx0 = parse_bls12_padded_fp(
        y_data[0..64]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let bx1 = parse_bls12_padded_fp(
        y_data[64..128]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let by0 = parse_bls12_padded_fp(
        y_data[128..192]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    let by1 = parse_bls12_padded_fp(
        y_data[192..256]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;

    Ok(((ax0, ax1, ay0, ay1), (bx0, bx1, by0, by1)))
}

#[allow(clippy::type_complexity)]
fn eval_bls12_g2add(
    a: ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    b: ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let result = crypto
        .bls12_381_g2_add(a, b)
        .map_err(bls12_g2_crypto_error)?;

    // Re-pad the 192-byte unpadded result to 256 bytes.
    // Unpadded: x_0(48) || x_1(48) || y_0(48) || y_1(48) = 192 bytes
    // Padded output: x_0_padded(64) || x_1_padded(64) || y_0_padded(64) || y_1_padded(64) = 256 bytes
    let mut output = [0u8; 256];
    output[16..64].copy_from_slice(&result[0..48]);
    output[80..128].copy_from_slice(&result[48..96]);
    output[144..192].copy_from_slice(&result[96..144]);
    output[208..256].copy_from_slice(&result[144..192]);
    Ok(Bytes::copy_from_slice(&output))
}

pub fn bls12_g2add(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let (a, b) = decode_bls12_g2add(calldata, gas_remaining)?;
    eval_bls12_g2add(a, b, crypto)
}

#[allow(clippy::type_complexity)]
pub(crate) fn decode_bls12_g2msm(
    calldata: &[u8],
    gas_remaining: &mut u64,
) -> Result<Vec<(([u8; 48], [u8; 48], [u8; 48], [u8; 48]), [u8; 32])>, VMError> {
    if calldata.is_empty() || !calldata.len().is_multiple_of(BLS12_381_G2_MSM_PAIR_LENGTH) {
        return Err(PrecompileError::ParsingInputError.into());
    }

    let k = calldata.len() / BLS12_381_G2_MSM_PAIR_LENGTH;
    let required_gas = gas_cost::bls12_msm(k, &BLS12_381_G2_K_DISCOUNT, G2_MUL_COST)?;
    increase_precompile_consumed_gas(required_gas, gas_remaining)?;

    #[allow(clippy::type_complexity)]
    let mut pairs: Vec<(([u8; 48], [u8; 48], [u8; 48], [u8; 48]), [u8; 32])> =
        Vec::with_capacity(k);

    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "bounds checked"
    )]
    for i in 0..k {
        let point_offset = i * BLS12_381_G2_MSM_PAIR_LENGTH;
        let scalar_offset = point_offset + 256;
        let pair_end = scalar_offset + 32;

        let point_bytes = &calldata[point_offset..scalar_offset];
        let scalar_bytes = &calldata[scalar_offset..pair_end];

        let x0 = parse_bls12_padded_fp(
            point_bytes[0..64]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let x1 = parse_bls12_padded_fp(
            point_bytes[64..128]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let y0 = parse_bls12_padded_fp(
            point_bytes[128..192]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let y1 = parse_bls12_padded_fp(
            point_bytes[192..256]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let scalar: [u8; 32] = scalar_bytes
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?;

        pairs.push(((x0, x1, y0, y1), scalar));
    }

    Ok(pairs)
}

#[allow(clippy::type_complexity)]
pub(crate) fn eval_bls12_g2msm(
    pairs: &[(([u8; 48], [u8; 48], [u8; 48], [u8; 48]), [u8; 32])],
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let result = crypto
        .bls12_381_g2_msm(pairs)
        .map_err(bls12_msm_pairing_crypto_error)?;

    // Re-pad the 192-byte unpadded result to 256 bytes.
    let mut output = [0u8; 256];
    output[16..64].copy_from_slice(&result[0..48]);
    output[80..128].copy_from_slice(&result[48..96]);
    output[144..192].copy_from_slice(&result[96..144]);
    output[208..256].copy_from_slice(&result[144..192]);
    Ok(Bytes::copy_from_slice(&output))
}

pub fn bls12_g2msm(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let pairs = decode_bls12_g2msm(calldata, gas_remaining)?;
    eval_bls12_g2msm(&pairs, crypto)
}

#[allow(clippy::type_complexity)]
pub(crate) fn decode_bls12_pairing_check(
    calldata: &[u8],
    gas_remaining: &mut u64,
) -> Result<
    Vec<(
        ([u8; 48], [u8; 48]),
        ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    )>,
    VMError,
> {
    if calldata.is_empty()
        || !calldata
            .len()
            .is_multiple_of(BLS12_381_PAIRING_CHECK_PAIR_LENGTH)
    {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // GAS
    let k = calldata.len() / BLS12_381_PAIRING_CHECK_PAIR_LENGTH;
    let gas_cost = gas_cost::bls12_pairing_check(k)?;
    increase_precompile_consumed_gas(gas_cost, gas_remaining)?;

    #[allow(clippy::type_complexity)]
    let mut pairs: Vec<(
        ([u8; 48], [u8; 48]),
        ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    )> = Vec::with_capacity(k);

    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "bounds checked"
    )]
    for i in 0..k {
        let g1_offset = i * BLS12_381_PAIRING_CHECK_PAIR_LENGTH;
        let g2_offset = g1_offset + 128;
        let pair_end = g2_offset + 256;

        let g1_bytes = &calldata[g1_offset..g2_offset];
        let g2_bytes = &calldata[g2_offset..pair_end];

        let g1x = parse_bls12_padded_fp(
            g1_bytes[0..64]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let g1y = parse_bls12_padded_fp(
            g1_bytes[64..128]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;

        let g2x0 = parse_bls12_padded_fp(
            g2_bytes[0..64]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let g2x1 = parse_bls12_padded_fp(
            g2_bytes[64..128]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let g2y0 = parse_bls12_padded_fp(
            g2_bytes[128..192]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;
        let g2y1 = parse_bls12_padded_fp(
            g2_bytes[192..256]
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?,
        )?;

        pairs.push(((g1x, g1y), (g2x0, g2x1, g2y0, g2y1)));
    }

    Ok(pairs)
}

#[allow(clippy::type_complexity)]
pub(crate) fn eval_bls12_pairing_check(
    pairs: &[(
        ([u8; 48], [u8; 48]),
        ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    )],
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let result = crypto
        .bls12_381_pairing_check(pairs)
        .map_err(bls12_msm_pairing_crypto_error)?;

    if result {
        let mut out = vec![0_u8; 31];
        out.push(1);
        Ok(Bytes::from(out))
    } else {
        Ok(Bytes::copy_from_slice(&[0_u8; 32]))
    }
}

pub fn bls12_pairing_check(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    let pairs = decode_bls12_pairing_check(calldata, gas_remaining)?;
    eval_bls12_pairing_check(&pairs, crypto)
}

pub fn bls12_map_fp_to_g1(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    if calldata.len() != BLS12_381_FP_VALID_INPUT_LENGTH {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // GAS
    increase_precompile_consumed_gas(BLS12_381_MAP_FP_TO_G1_COST, gas_remaining)?;

    // Parse the 64-byte padded field element into 48-byte unpadded.
    #[expect(clippy::indexing_slicing, reason = "bounds checked")]
    let fp = parse_bls12_padded_fp(
        calldata[0..PADDED_FIELD_ELEMENT_SIZE_IN_BYTES]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;

    let result = crypto
        .bls12_381_fp_to_g1(&fp)
        .map_err(crypto_error_to_precompile)?;

    // Re-pad the 96-byte unpadded G1 result to 128 bytes.
    let mut output = [0u8; 128];
    output[16..64].copy_from_slice(&result[0..48]);
    output[80..128].copy_from_slice(&result[48..96]);
    Ok(Bytes::copy_from_slice(&output))
}

pub fn bls12_map_fp2_to_g2(
    calldata: &[u8],
    gas_remaining: &mut u64,
    _fork: Fork,
    crypto: &dyn Crypto,
) -> Result<Bytes, VMError> {
    if calldata.len() != BLS12_381_FP2_VALID_INPUT_LENGTH {
        return Err(PrecompileError::ParsingInputError.into());
    }

    // GAS
    increase_precompile_consumed_gas(BLS12_381_MAP_FP2_TO_G2_COST, gas_remaining)?;

    // Parse the two 64-byte padded field elements into 48-byte unpadded.
    #[expect(clippy::indexing_slicing, reason = "bounds checked")]
    let c0 = parse_bls12_padded_fp(
        calldata[0..PADDED_FIELD_ELEMENT_SIZE_IN_BYTES]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;
    #[expect(clippy::indexing_slicing, reason = "bounds checked")]
    let c1 = parse_bls12_padded_fp(
        calldata[PADDED_FIELD_ELEMENT_SIZE_IN_BYTES..BLS12_381_FP2_VALID_INPUT_LENGTH]
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    )?;

    if c0 == [0u8; 48] && c1 == [0u8; 48] {
        return Ok(Bytes::copy_from_slice(&FP2_ZERO_MAPPED_TO_G2));
    }

    let result = crypto
        .bls12_381_fp2_to_g2((c0, c1))
        .map_err(crypto_error_to_precompile)?;

    // Re-pad the 192-byte unpadded G2 result to 256 bytes.
    // Unpadded: x_0(48) || x_1(48) || y_0(48) || y_1(48) = 192 bytes
    // Padded output: x_0_padded(64) || x_1_padded(64) || y_0_padded(64) || y_1_padded(64) = 256 bytes
    let mut output = [0u8; 256];
    output[16..64].copy_from_slice(&result[0..48]);
    output[80..128].copy_from_slice(&result[48..96]);
    output[144..192].copy_from_slice(&result[96..144]);
    output[208..256].copy_from_slice(&result[144..192]);
    Ok(Bytes::copy_from_slice(&output))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;
    use crate::errors::ExceptionalHalt;
    use ethrex_common::types::Fork;
    use ethrex_crypto::NativeCrypto;

    /// MODEXP calldata: the 96-byte header (base, exponent and modulus lengths as 32-byte
    /// big-endian words) followed by `operands`, which may be shorter than the declared
    /// lengths (the precompile zero-pads missing bytes).
    fn modexp_calldata(base_len: u64, exp_len: u64, mod_len: u64, operands: &[u8]) -> Bytes {
        let mut calldata = Vec::with_capacity(96 + operands.len());
        for len in [base_len, exp_len, mod_len] {
            calldata.extend_from_slice(&[0u8; 24]);
            calldata.extend_from_slice(&len.to_be_bytes());
        }
        calldata.extend_from_slice(operands);
        Bytes::from(calldata)
    }

    /// Pre-Osaka MODEXP has no cap on the declared operand lengths (EIP-7823 only applies
    /// from Osaka), so a caller can declare a length the gas limit can never pay for. The
    /// call must fail with out-of-gas before any operand is sized by that length: sizing
    /// first would try to allocate the declared length, and an allocation of 2^62 bytes
    /// aborts the process rather than returning an error.
    #[test]
    fn modexp_pre_osaka_huge_declared_length_halts_with_out_of_gas() {
        // Both fit in a 64-bit usize, so they survive the length conversion and reach the
        // padding step. 2^62 overflows the gas formula; 2^33 does not, but its cost is far
        // above any gas limit. Neither must ever be allocated.
        for huge in [1u64 << 62, 1u64 << 33] {
            // One operand declared huge at a time, the other two one byte each. The three
            // operand bytes make every operand region non-empty, which is the branch of the
            // padding helper that allocates.
            for (base_len, exp_len, mod_len) in [(huge, 1, 1), (1, huge, 1), (1, 1, huge)] {
                let calldata = modexp_calldata(base_len, exp_len, mod_len, &[1, 1, 1]);
                let mut gas_remaining = 30_000_000;
                let result = modexp(&calldata, &mut gas_remaining, Fork::Prague, &NativeCrypto);
                assert!(
                    matches!(
                        result,
                        Err(VMError::ExceptionalHalt(
                            ExceptionalHalt::OutOfGas
                                | ExceptionalHalt::Precompile(PrecompileError::NotEnoughGas)
                        ))
                    ),
                    "lengths ({base_len}, {exp_len}, {mod_len}) must halt with out-of-gas, got {result:?}"
                );
            }
        }
    }

    /// EIP-198 worked example under EIP-2565 pricing: 3^(p-1) mod p for the secp256k1 field
    /// prime p is 1 (Fermat), for 1360 gas. Pins the ordinary path: gas and output.
    #[test]
    fn modexp_eip198_example_gas_and_output() {
        // p - 1 and p, 32 bytes each.
        let mut exponent = [0xffu8; 32];
        exponent[27..].copy_from_slice(&[0xfe, 0xff, 0xff, 0xfc, 0x2e]);
        let mut modulus = [0xffu8; 32];
        modulus[27..].copy_from_slice(&[0xfe, 0xff, 0xff, 0xfc, 0x2f]);
        let mut operands = vec![0x03];
        operands.extend_from_slice(&exponent);
        operands.extend_from_slice(&modulus);
        let calldata = modexp_calldata(1, 32, 32, &operands);

        let mut gas_remaining = 100_000;
        let output = modexp(&calldata, &mut gas_remaining, Fork::Prague, &NativeCrypto).unwrap();

        let mut expected = [0u8; 32];
        expected[31] = 1;
        assert_eq!(output.as_ref(), expected);
        assert_eq!(100_000 - gas_remaining, 1360);
    }

    /// The exponent head that prices the call is read straight from the calldata, so a
    /// calldata that ends inside the exponent must still price it zero-padded on the right
    /// (0x80 followed by 31 missing bytes is 2^255, 256 significant bits) and a missing
    /// modulus must still read as zero, which yields a zero output of the declared length.
    #[test]
    fn modexp_truncated_calldata_prices_zero_padded_exponent_head() {
        let calldata = modexp_calldata(1, 32, 32, &[0x03, 0x80]);

        let mut gas_remaining = 100_000;
        let output = modexp(&calldata, &mut gas_remaining, Fork::Prague, &NativeCrypto).unwrap();

        // words(32) = 4, multiplication complexity 16, iteration count 255: 16 * 255 / 3.
        assert_eq!(100_000 - gas_remaining, 1360);
        assert_eq!(output.as_ref(), [0u8; 32]);
    }

    /// A simulation run without a gas cap can pay for an operand no host can allocate: with
    /// the largest 64-bit gas limit, a 2^61-byte exponent (one-byte base and modulus) costs
    /// about 6.1e18, so the charge succeeds and the padding step is reached. Reserving 2^61
    /// bytes fails on every 64-bit machine (it exceeds the address space), and the call must
    /// fail with out-of-gas there instead of aborting the process.
    #[test]
    fn modexp_unsatisfiable_operand_allocation_halts_with_out_of_gas() {
        let calldata = modexp_calldata(1, 1 << 61, 1, &[1, 1, 1]);
        let mut gas_remaining = u64::MAX;
        let result = modexp(&calldata, &mut gas_remaining, Fork::Prague, &NativeCrypto);
        assert!(
            matches!(
                result,
                Err(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas))
            ),
            "an operand the host cannot allocate must halt with out-of-gas, got {result:?}"
        );
    }

    /// I3 gate test: EXECUTE precompile is L1-only and only active since LStar.
    #[test]
    fn execute_precompile_gated_by_lstar_and_l1() {
        let execute_addr = EXECUTE.address;
        // Pre-LStar L1: not a precompile.
        assert!(!is_precompile(&execute_addr, Fork::Amsterdam, VMType::L1));
        // LStar on L2: not a precompile (L1-only, I3).
        assert!(!is_precompile(
            &execute_addr,
            Fork::LStar,
            VMType::L2(Default::default())
        ));
        // LStar on L1: is a precompile.
        assert!(is_precompile(&execute_addr, Fork::LStar, VMType::L1));
    }

    #[test]
    fn modexp_osaka_absent_modulus_short_circuit_preserves_gas_output_and_custom_provider() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingCrypto {
            calls: AtomicUsize,
        }

        impl Crypto for CountingCrypto {
            fn is_native_crypto(&self) -> bool {
                // Intentionally spoof `is_native_crypto() == true` to ensure `modexp` relies on
                // the sealed `is_native_keccak256()` singleton check rather than this trait method.
                true
            }

            fn modexp(
                &self,
                base: &[u8],
                exp: &[u8],
                modulus: &[u8],
            ) -> Result<Vec<u8>, CryptoError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                NativeCrypto.modexp(base, exp, modulus)
            }
        }

        let native = ethrex_crypto::native_crypto();
        assert!(native.is_native_keccak256());

        // Case 1: calldata.len() < exponent_limit (truncated exponent, absent modulus).
        // Under EIP-7883 (Osaka), base=32, exp=32 (head = 8 bytes of 0x03 followed by 24 zero bytes,
        // bit_length = 250 -> iter_count = 249), mod=48 (max_len=48 -> words=6 -> mult=72):
        // gas = 72 * 249 = 17_928.
        let calldata_trunc = modexp_calldata(32, 32, 48, &[0x03; 40]);
        let mut exact_gas = 17_928;
        let out_native = modexp(&calldata_trunc, &mut exact_gas, Fork::Osaka, native).unwrap();
        assert_eq!(exact_gas, 0);
        assert_eq!(out_native.as_ref(), &[0u8; 48]);

        let mut one_short = 17_927;
        let oog_trunc = modexp(&calldata_trunc, &mut one_short, Fork::Osaka, native);
        assert!(matches!(
            oog_trunc,
            Err(VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                PrecompileError::NotEnoughGas
            )))
        ));
        assert_eq!(one_short, 17_927);

        let mut gas_ref = 100_000;
        let out_ref = modexp(&calldata_trunc, &mut gas_ref, Fork::Osaka, &NativeCrypto).unwrap();
        assert_eq!(100_000 - gas_ref, 17_928);
        assert_eq!(out_native, out_ref);

        // Case 1b: Osaka >1024 length error takes precedence over OOG.
        let calldata_over_cap = modexp_calldata(1025, 1, 1, &[]);
        let mut zero_gas = 0;
        assert!(matches!(
            modexp(&calldata_over_cap, &mut zero_gas, Fork::Osaka, native),
            Err(VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                PrecompileError::ModExpBaseTooLarge
            )))
        ));

        // Case 2: calldata.len() == exponent_limit (exact boundary: modulus wholly absent).
        let calldata_exact = modexp_calldata(4, 4, 32, &[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut gas_native = 100_000;
        let out_native = modexp(&calldata_exact, &mut gas_native, Fork::Osaka, native).unwrap();
        let mut gas_ref = 100_000;
        let out_ref = modexp(&calldata_exact, &mut gas_ref, Fork::Osaka, &NativeCrypto).unwrap();
        assert_eq!(gas_native, gas_ref);
        assert_eq!(out_native, out_ref);
        assert_eq!(out_native.as_ref(), &[0u8; 32]);

        // Case 3: calldata.len() == exponent_limit + 1 (1 byte into modulus -> normal path).
        let calldata_plus_one = modexp_calldata(1, 1, 1, &[2, 3, 5]);
        let mut gas_native = 100_000;
        let out_native = modexp(&calldata_plus_one, &mut gas_native, Fork::Osaka, native).unwrap();
        assert_eq!(out_native.as_ref(), &[3]); // 2^3 mod 5 = 3

        // Case 4: modulus_size == 0 with non-zero base_size and absent modulus.
        let calldata_zero_mod = modexp_calldata(4, 4, 0, &[1, 2]);
        let mut gas_native = 100_000;
        let out_native = modexp(&calldata_zero_mod, &mut gas_native, Fork::Osaka, native).unwrap();
        assert!(out_native.is_empty());

        // Case 5: Out-of-gas still fires before short-circuit.
        let mut low_gas = 1;
        let oog = modexp(&calldata_exact, &mut low_gas, Fork::Osaka, native);
        assert!(matches!(
            oog,
            Err(VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                PrecompileError::NotEnoughGas
            )))
        ));
        assert_eq!(low_gas, 1);

        // Case 6: Custom Crypto provider callback is still invoked.
        let custom = CountingCrypto {
            calls: AtomicUsize::new(0),
        };
        let mut gas_custom = 100_000;
        let out_custom = modexp(&calldata_exact, &mut gas_custom, Fork::Osaka, &custom).unwrap();
        assert_eq!(custom.calls.load(Ordering::Relaxed), 1);
        assert_eq!(out_custom.as_ref(), &[0u8; 32]);
        assert_eq!(gas_custom, gas_ref);
    }
}

#[cfg(test)]
mod seeded_calldata_tests {
    use super::*;
    use std::hash::BuildHasher;

    /// Fails if `state` hashes a key like a fresh instance of its type does, as every
    /// instance of an unseeded hasher does.
    #[track_caller]
    fn assert_seeded<S: BuildHasher + Default>(state: &S) {
        let calldata = Bytes::from_static(&[0x5a; 32]);
        assert_ne!(state.hash_one(&calldata), S::default().hash_one(&calldata));
    }

    /// Calldata is chosen by the calling contract, so the per-precompile cache must hash
    /// with a seeded hasher and spread calls to one precompile across shards.
    #[test]
    fn precompile_results_are_seeded() {
        let cache = PrecompileCache::new();
        assert_seeded(&cache.hasher);

        let ecrecover = Address::from_low_u64_be(1);
        for i in 0..256u32 {
            let input = i.to_be_bytes();
            cache.insert(ecrecover, Fork::Prague, &input, &input, 3_000);
        }
        let non_empty_shards = cache
            .shards
            .iter()
            .filter(|s| !s.read().unwrap().is_empty())
            .count();
        assert!(
            non_empty_shards >= 32,
            "calls to one precompile must spread across 64 shards, got {non_empty_shards}"
        );
        // Fork scoping: Prague entry must not collide with Osaka.
        let sample = 7u32.to_be_bytes();
        assert!(cache.get(&ecrecover, Fork::Prague, &sample).is_some());
        assert!(cache.get(&ecrecover, Fork::Osaka, &sample).is_none());
        // Lower bound invariant: fixed + min_entries <= estimated_bytes.
        let fixed = cache.fixed_table_bytes().unwrap();
        let min_entries = cache.min_entries_bytes();
        let est = cache.estimated_bytes();
        assert!(fixed + min_entries <= est);

        // Recycle clears all entries and resets payload/used accounting.
        let recycled = cache.clear_for_recycle();
        assert_eq!(recycled.min_entries_bytes(), 0);
        assert!(recycled.get(&ecrecover, Fork::Prague, &sample).is_none());
    }
}
