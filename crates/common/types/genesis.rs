use bytes::Bytes;
use ethereum_types::{Address, Bloom, H256, U256};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::encode::RLPEncode;
use ethrex_trie::Trie;
use rkyv::{Archive, Deserialize as RDeserialize, Serialize as RSerialize};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    collections::{BTreeMap, HashMap},
    io::{BufReader, Error},
    path::Path,
};
use tracing::warn;

use super::{
    AccountState, Block, BlockBody, BlockHeader, BlockNumber, INITIAL_BASE_FEE,
    compute_receipts_root, compute_transactions_root, compute_withdrawals_root,
};
use crate::{
    constants::{DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, EMPTY_BLOCK_ACCESS_LIST_HASH},
    rkyv_utils,
    serde_utils::renamed_field::RenamedField,
};

#[allow(unused)]
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Genesis {
    /// Chain configuration
    pub config: ChainConfig,
    /// The initial state of the accounts in the genesis block.
    /// This is a BTreeMap because: https://github.com/lambdaclass/ethrex/issues/2070
    pub alloc: BTreeMap<Address, GenesisAccount>,
    /// Genesis header values
    pub coinbase: Address,
    pub difficulty: U256,
    #[serde(default, with = "crate::serde_utils::bytes")]
    pub extra_data: Bytes,
    #[serde(with = "crate::serde_utils::u64::hex_or_dec")]
    pub gas_limit: u64,
    #[serde(with = "crate::serde_utils::u64::hex_or_dec")]
    pub nonce: u64,
    #[serde(alias = "mixHash", alias = "mixhash")]
    pub mix_hash: H256,
    #[serde(deserialize_with = "crate::serde_utils::u64::hex_or_dec::deserialize")]
    #[serde(serialize_with = "crate::serde_utils::u256::serialize_number")]
    pub timestamp: u64,
    #[serde(default, with = "crate::serde_utils::u64::hex_or_dec_opt")]
    pub base_fee_per_gas: Option<u64>,
    #[serde(default, with = "crate::serde_utils::u64::hex_or_dec_opt")]
    pub blob_gas_used: Option<u64>,
    #[serde(default, with = "crate::serde_utils::u64::hex_or_dec_opt")]
    pub excess_blob_gas: Option<u64>,
    pub requests_hash: Option<H256>,
    // Amsterdam fork fields (EIP-7928)
    pub block_access_list_hash: Option<H256>,
    #[serde(default, with = "crate::serde_utils::u64::hex_or_dec_opt")]
    pub slot_number: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum GenesisError {
    #[error("Failed to decode genesis file: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("Fork not supported. Only post-merge networks are supported.")]
    InvalidFork(),
    #[error("Failed to open genesis file: {0}")]
    File(#[from] Error),
}

impl TryFrom<&Path> for Genesis {
    type Error = GenesisError;

    fn try_from(genesis_file_path: &Path) -> Result<Self, Self::Error> {
        let genesis_file = std::fs::File::open(genesis_file_path)?;
        let genesis_reader = BufReader::new(genesis_file);
        let genesis: Genesis = serde_json::from_reader(genesis_reader)?;

        // ethrex only supports post-merge (PoS) networks. PoW execution is not planned.
        if is_unsupported_pow_genesis(&genesis) {
            warn!("Genesis has no merge configuration; ethrex only supports post-merge networks.");
        }

        if genesis.config.bpo3_time.is_some() && genesis.config.blob_schedule.bpo3.is_none()
            || genesis.config.bpo4_time.is_some() && genesis.config.blob_schedule.bpo4.is_none()
            || genesis.config.bpo5_time.is_some() && genesis.config.blob_schedule.bpo5.is_none()
        {
            warn!("BPO time set but no BPO BlobSchedule found in ChainConfig")
        }

        Ok(genesis)
    }
}

/// Returns true for a genesis that describes a pre-merge PoW chain with no
/// merge configured. A real post-merge genesis either configures the merge
/// (terminal total difficulty or merge-netsplit block) or starts post-merge
/// (genesis difficulty 0). The previous heuristic warned whenever the
/// post-merge forks were scheduled at non-zero timestamps, which false-fired
/// on every mainnet-style genesis.
///
/// Note: `terminal_total_difficulty = Some(0)` is the sentinel for "PoS active
/// from genesis" and counts as merge-configured here, as does the
/// `terminal_total_difficulty_passed` flag (the post-merge signal used by the
/// sync manager).
fn is_unsupported_pow_genesis(genesis: &Genesis) -> bool {
    let merge_configured = genesis.config.terminal_total_difficulty.is_some()
        || genesis.config.merge_netsplit_block.is_some()
        || genesis.config.terminal_total_difficulty_passed;
    let post_merge_at_genesis = genesis.difficulty.is_zero();
    !merge_configured && !post_merge_at_genesis
}

#[allow(unused)]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    PartialEq,
    RSerialize,
    RDeserialize,
    Archive,
    Default,
)]
#[serde(rename_all = "camelCase")]
pub struct ForkBlobSchedule {
    pub base_fee_update_fraction: u64,
    pub max: u32,
    pub target: u32,
}

impl ForkBlobSchedule {
    /// Whether the blob gas formulas are defined for the schedule: they divide by the update
    /// fraction and by the maximum, and EIP-7918 subtracts the target from the maximum.
    pub fn is_valid(&self) -> bool {
        self.base_fee_update_fraction != 0 && self.max != 0 && self.target <= self.max
    }
}

#[allow(unused)]
// `remote` makes the derived functions inherent ones, for the trait's `deserialize` to call.
// The archive is that of `rkyv_utils::BlobScheduleLayout`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", remote = "Self")]
pub struct BlobSchedule {
    #[serde(default = "default_cancun_schedule")]
    pub cancun: ForkBlobSchedule,
    #[serde(default = "default_prague_schedule")]
    pub prague: ForkBlobSchedule,
    #[serde(default = "default_osaka_schedule")]
    pub osaka: ForkBlobSchedule,
    #[serde(default = "default_bpo1_schedule")]
    pub bpo1: ForkBlobSchedule,
    #[serde(default = "default_bpo2_schedule")]
    pub bpo2: ForkBlobSchedule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpo3: Option<ForkBlobSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpo4: Option<ForkBlobSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpo5: Option<ForkBlobSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amsterdam: Option<ForkBlobSchedule>,
    /// Read from `heze` and `bogota` too, as [`ChainConfig::hegota_time`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hegota: Option<ForkBlobSchedule>,
}

impl Serialize for BlobSchedule {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        BlobSchedule::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for BlobSchedule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let aliases = &["heze", "bogota"];
        BlobSchedule::deserialize(RenamedField::new(deserializer, "hegota", aliases))
    }
}

impl Default for BlobSchedule {
    fn default() -> Self {
        BlobSchedule {
            cancun: default_cancun_schedule(),
            prague: default_prague_schedule(),
            osaka: default_osaka_schedule(),
            bpo1: default_bpo1_schedule(),
            bpo2: default_bpo2_schedule(),
            bpo3: None,
            bpo4: None,
            bpo5: None,
            amsterdam: None,
            hegota: None,
        }
    }
}

fn default_cancun_schedule() -> ForkBlobSchedule {
    ForkBlobSchedule {
        target: 3,
        max: 6,
        base_fee_update_fraction: 3338477,
    }
}

fn default_prague_schedule() -> ForkBlobSchedule {
    ForkBlobSchedule {
        target: 6,
        max: 9,
        base_fee_update_fraction: 5007716,
    }
}

fn default_osaka_schedule() -> ForkBlobSchedule {
    ForkBlobSchedule {
        target: 6,
        max: 9,
        base_fee_update_fraction: 5007716,
    }
}

fn default_bpo1_schedule() -> ForkBlobSchedule {
    ForkBlobSchedule {
        target: 10,
        max: 15,
        base_fee_update_fraction: 8346193,
    }
}

fn default_bpo2_schedule() -> ForkBlobSchedule {
    ForkBlobSchedule {
        target: 14,
        max: 21,
        base_fee_update_fraction: 11684671,
    }
}
/// Blockchain settings defined per block
#[allow(unused)]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    Default,
    PartialEq,
    RSerialize,
    RDeserialize,
    Archive,
)]
#[serde(rename_all = "camelCase", remote = "Self")]
pub struct ChainConfig {
    /// Current chain identifier
    pub chain_id: u64,

    /// Block numbers for the block where each fork was activated
    /// (None = no fork, 0 = fork is already active)
    pub homestead_block: Option<u64>,

    pub dao_fork_block: Option<u64>,
    /// Whether the node supports or opposes the DAO hard-fork
    #[serde(default)]
    pub dao_fork_support: bool,

    pub eip150_block: Option<u64>,
    pub eip155_block: Option<u64>,
    pub eip158_block: Option<u64>,

    pub byzantium_block: Option<u64>,
    pub constantinople_block: Option<u64>,
    pub petersburg_block: Option<u64>,
    pub istanbul_block: Option<u64>,
    pub muir_glacier_block: Option<u64>,
    pub berlin_block: Option<u64>,
    pub london_block: Option<u64>,
    pub arrow_glacier_block: Option<u64>,
    pub gray_glacier_block: Option<u64>,
    pub merge_netsplit_block: Option<u64>,

    /// Timestamp at which each fork was activated
    /// (None = no fork, 0 = fork is already active)
    pub shanghai_time: Option<u64>,
    pub cancun_time: Option<u64>,
    pub prague_time: Option<u64>,
    pub verkle_time: Option<u64>,
    pub osaka_time: Option<u64>,

    pub bpo1_time: Option<u64>,
    pub bpo2_time: Option<u64>,
    pub bpo3_time: Option<u64>,
    pub bpo4_time: Option<u64>,
    pub bpo5_time: Option<u64>,
    pub amsterdam_time: Option<u64>,
    /// `hezeTime`/`heze_time`, and `bogotaTime`/`bogota_time` in genesis JSON
    /// to track upstream rename of the post-Glamsterdam fork
    /// (Bogotá → Hegotá → Hezé). The ethereum-genesis-generator (6.0.5)
    /// currently emits `bogotaTime` regardless of which name kurtosis args
    /// use. Internal name stays `hegota_time` until upstream picks a final
    /// name; these are purely parsing aliases. A config with a time under two
    /// of the names is rejected: upstream has Bogotá as a fork of its own after
    /// Hezé, which activates EIP-8141, and ethrex does not have it.
    pub hegota_time: Option<u64>,
    pub lstar_time: Option<u64>,

    /// Amount of total difficulty reached by the network that triggers the consensus upgrade.
    /// A 256-bit quantity, like the total difficulty it is compared with.
    #[serde(default, with = "crate::serde_utils::u256::hex_str_or_number_opt")]
    #[rkyv(with = rkyv_utils::OptionU256Wrapper)]
    pub terminal_total_difficulty: Option<U256>,
    /// Network has already passed the terminal total difficult
    #[serde(default)]
    pub terminal_total_difficulty_passed: bool,
    #[serde(default)]
    pub blob_schedule: BlobSchedule,
    #[rkyv(with = rkyv_utils::H160Wrapper)]
    // Deposits system contract address
    pub deposit_contract_address: Address,

    #[serde(default)]
    pub enable_verkle_at_genesis: bool,
}

impl Serialize for ChainConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ChainConfig::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for ChainConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let aliases = &["hezeTime", "heze_time", "bogotaTime", "bogota_time"];
        ChainConfig::deserialize(RenamedField::new(deserializer, "hegotaTime", aliases))
    }
}

lazy_static::lazy_static! {
    pub static ref NETWORK_NAMES: HashMap<u64, &'static str> = {
        HashMap::from([
            (1, "mainnet"),
            (11155111, "sepolia"),
            (560048, "hoodi"),
            (7091047534, "plataberget"),
            (9, "L1 local devnet"),
            (65536999, "L2 local devnet"),
        ])
    };
}

#[repr(u8)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Default, Hash, Clone, Copy, Serialize, Deserialize)]
pub enum Fork {
    Frontier = 0,
    FrontierThawing = 1,
    Homestead = 2,
    DaoFork = 3,
    Tangerine = 4,
    SpuriousDragon = 5,
    Byzantium = 6,
    Constantinople = 7,
    Petersburg = 8,
    Istanbul = 9,
    MuirGlacier = 10,
    Berlin = 11,
    London = 12,
    ArrowGlacier = 13,
    GrayGlacier = 14,
    Paris = 15,
    Shanghai = 16,
    #[default]
    Cancun = 17,
    Prague = 18,
    Osaka = 19,
    BPO1 = 20,
    BPO2 = 21,
    BPO3 = 22,
    BPO4 = 23,
    BPO5 = 24,
    Amsterdam = 25,
    Hegota = 26,
    LStar = 27,
}

/// Every fork scheduled by timestamp, in schedule order.
///
/// NOTE: every timestamp-based fork MUST appear here. Omitting a fork makes
/// `ChainConfig::next_fork` silently skip it. Forks activating at the same timestamp resolve
/// by position, so the order also encodes the canonical schedule independent of the `Fork`
/// enum's discriminants.
///
/// `ChainConfig::gather_forks`, which the fork id and `eth_config` read, holds all of them
/// too, and `verkle_time`, which has no `Fork`.
pub const TIMESTAMP_SCHEDULED_FORKS: [Fork; 12] = [
    Fork::Shanghai,
    Fork::Cancun,
    Fork::Prague,
    Fork::Osaka,
    Fork::BPO1,
    Fork::BPO2,
    Fork::BPO3,
    Fork::BPO4,
    Fork::BPO5,
    Fork::Amsterdam,
    Fork::Hegota,
    Fork::LStar,
];

impl From<Fork> for &str {
    fn from(fork: Fork) -> Self {
        match fork {
            Fork::Frontier => "Frontier",
            Fork::FrontierThawing => "FrontierThawing",
            Fork::Homestead => "Homestead",
            Fork::DaoFork => "DaoFork",
            Fork::Tangerine => "Tangerine",
            Fork::SpuriousDragon => "SpuriousDragon",
            Fork::Byzantium => "Byzantium",
            Fork::Constantinople => "Constantinople",
            Fork::Petersburg => "Petersburg",
            Fork::Istanbul => "Istanbul",
            Fork::MuirGlacier => "MuirGlacier",
            Fork::Berlin => "Berlin",
            Fork::London => "London",
            Fork::ArrowGlacier => "ArrowGlacier",
            Fork::GrayGlacier => "GrayGlacier",
            Fork::Paris => "Paris",
            Fork::Shanghai => "Shanghai",
            Fork::Cancun => "Cancun",
            Fork::Prague => "Prague",
            Fork::Osaka => "Osaka",
            Fork::BPO1 => "BPO1",
            Fork::BPO2 => "BPO2",
            Fork::BPO3 => "BPO3",
            Fork::BPO4 => "BPO4",
            Fork::BPO5 => "BPO5",
            Fork::Amsterdam => "Amsterdam",
            Fork::Hegota => "Hegota",
            Fork::LStar => "LStar",
        }
    }
}

impl ChainConfig {
    pub fn is_hegota_activated(&self, block_timestamp: u64) -> bool {
        self.hegota_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_lstar_activated(&self, block_timestamp: u64) -> bool {
        self.lstar_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_amsterdam_activated(&self, block_timestamp: u64) -> bool {
        self.amsterdam_time
            .is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_bpo5_activated(&self, block_timestamp: u64) -> bool {
        self.bpo5_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_bpo4_activated(&self, block_timestamp: u64) -> bool {
        self.bpo4_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_bpo3_activated(&self, block_timestamp: u64) -> bool {
        self.bpo3_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_bpo2_activated(&self, block_timestamp: u64) -> bool {
        self.bpo2_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_bpo1_activated(&self, block_timestamp: u64) -> bool {
        self.bpo1_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_osaka_activated(&self, block_timestamp: u64) -> bool {
        self.osaka_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_prague_activated(&self, block_timestamp: u64) -> bool {
        self.prague_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_shanghai_activated(&self, block_timestamp: u64) -> bool {
        self.shanghai_time
            .is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_cancun_activated(&self, block_timestamp: u64) -> bool {
        self.cancun_time.is_some_and(|time| time <= block_timestamp)
    }

    pub fn is_istanbul_activated(&self, block_number: BlockNumber) -> bool {
        self.istanbul_block.is_some_and(|num| num <= block_number)
    }

    pub fn is_london_activated(&self, block_number: BlockNumber) -> bool {
        self.london_block.is_some_and(|num| num <= block_number)
    }

    pub fn is_eip155_activated(&self, block_number: BlockNumber) -> bool {
        self.eip155_block.is_some_and(|num| num <= block_number)
    }

    pub fn display_config(&self) -> String {
        let network = NETWORK_NAMES.get(&self.chain_id).unwrap_or(&"unknown");
        let mut output = format!("Chain ID: {} ({})\n\n", self.chain_id, network);

        let post_merge_forks = [
            ("Shanghai", self.shanghai_time),
            ("Cancun", self.cancun_time),
            ("Prague", self.prague_time),
            ("Verkle", self.verkle_time),
            ("Osaka", self.osaka_time),
            ("Amsterdam", self.amsterdam_time),
            ("Hegota", self.hegota_time),
        ];

        let active_forks: Vec<_> = post_merge_forks
            .iter()
            .filter_map(|(name, t)| t.map(|time| format!("- {}: @{:<10}", name, time)))
            .collect();

        if !active_forks.is_empty() {
            output.push_str("Network is post-merge\n\n");
            output.push_str("Post-Merge hard forks (timestamp based):\n");
            output.push_str(&active_forks.join("\n"));
        } else {
            output.push_str("Network is at Paris\n\n");
        }

        output
    }

    /// The fork whose rules apply at `block_timestamp`.
    ///
    /// A BPO fork takes the rules of the fork before it and changes only the blob parameters
    /// (EIP-7892), which come from [`Self::get_fork_blob_schedule`]. The BPO variants of
    /// [`Fork`] compare above Osaka, so they are returned only once Osaka is active: on a
    /// chain that schedules a BPO fork without it, the rules stay those of the fork before
    /// Osaka.
    pub fn get_fork(&self, block_timestamp: u64) -> Fork {
        if self.is_lstar_activated(block_timestamp) {
            Fork::LStar
        } else if self.is_hegota_activated(block_timestamp) {
            Fork::Hegota
        } else if self.is_amsterdam_activated(block_timestamp) {
            Fork::Amsterdam
        } else if self.is_osaka_activated(block_timestamp) {
            if self.is_bpo5_activated(block_timestamp) {
                Fork::BPO5
            } else if self.is_bpo4_activated(block_timestamp) {
                Fork::BPO4
            } else if self.is_bpo3_activated(block_timestamp) {
                Fork::BPO3
            } else if self.is_bpo2_activated(block_timestamp) {
                Fork::BPO2
            } else if self.is_bpo1_activated(block_timestamp) {
                Fork::BPO1
            } else {
                Fork::Osaka
            }
        } else if self.is_prague_activated(block_timestamp) {
            Fork::Prague
        } else if self.is_cancun_activated(block_timestamp) {
            Fork::Cancun
        } else if self.is_shanghai_activated(block_timestamp) {
            Fork::Shanghai
        } else {
            Fork::Paris
        }
    }

    pub fn get_fork_blob_schedule(&self, block_timestamp: u64) -> Option<ForkBlobSchedule> {
        // EIP-7892: from Prague onward the blob schedule only changes at BPO forks.
        // Named forks (Osaka, Amsterdam, Hegotá, LStar) carry no blob params of their own
        // and inherit the latest activated BPO entry. A genesis that pins an entry for
        // Amsterdam anyway applies from the first of Amsterdam, Hegotá and LStar to
        // activate, and one that pins an entry for Hegotá from the first of the last two.
        //
        // The entry in force is the one activated last. BPO3 and later may come after
        // Amsterdam, as they do on the test forks since tests@v21.0.2, so a fixed
        // precedence between the two cannot work. Entries that activate at the same
        // timestamp resolve in the order below, where BPO3 and later follow Hegotá.
        let first = |times: &[Option<u64>]| times.iter().copied().flatten().min();
        let hegota_time = first(&[self.hegota_time, self.lstar_time]);
        let amsterdam_time = first(&[self.amsterdam_time, hegota_time]);
        [
            (self.cancun_time, Some(self.blob_schedule.cancun)),
            (self.prague_time, Some(self.blob_schedule.prague)),
            (self.osaka_time, Some(self.blob_schedule.osaka)),
            (self.bpo1_time, Some(self.blob_schedule.bpo1)),
            (self.bpo2_time, Some(self.blob_schedule.bpo2)),
            (amsterdam_time, self.blob_schedule.amsterdam),
            (hegota_time, self.blob_schedule.hegota),
            (self.bpo3_time, self.blob_schedule.bpo3),
            (self.bpo4_time, self.blob_schedule.bpo4),
            (self.bpo5_time, self.blob_schedule.bpo5),
        ]
        .into_iter()
        .enumerate()
        .filter_map(|(pos, (time, schedule))| {
            let time = time.filter(|&time| time <= block_timestamp)?;
            Some((time, pos, schedule?))
        })
        .max_by_key(|&(time, pos, _)| (time, pos))
        .map(|(_, _, schedule)| schedule)
    }

    pub fn fork(&self, block_timestamp: u64) -> Fork {
        self.get_fork(block_timestamp)
    }

    pub fn next_fork(&self, block_timestamp: u64) -> Option<Fork> {
        // Pick the scheduled fork with the smallest activation timestamp strictly
        // greater than `block_timestamp`. Iterating all timestamp-based forks avoids
        // bugs when intermediate forks (e.g. BPOs) are skipped in a network's schedule.
        // Forks scheduled at one timestamp activate together, so a tie goes to the later
        // one in `TIMESTAMP_SCHEDULED_FORKS`, the fork in force from that timestamp on.
        TIMESTAMP_SCHEDULED_FORKS
            .into_iter()
            .enumerate()
            .filter_map(|(pos, fork)| {
                self.get_activation_timestamp_for_fork(fork)
                    .filter(|&t| t > block_timestamp)
                    .map(|t| (fork, t, pos))
            })
            .min_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)))
            .map(|(fork, _, _)| fork)
    }

    pub fn get_last_scheduled_fork(&self) -> Fork {
        if self.lstar_time.is_some() {
            Fork::LStar
        } else if self.hegota_time.is_some() {
            Fork::Hegota
        } else if self.amsterdam_time.is_some() {
            Fork::Amsterdam
        } else if self.bpo5_time.is_some() {
            Fork::BPO5
        } else if self.bpo4_time.is_some() {
            Fork::BPO4
        } else if self.bpo3_time.is_some() {
            Fork::BPO3
        } else if self.bpo2_time.is_some() {
            Fork::BPO2
        } else if self.bpo1_time.is_some() {
            Fork::BPO1
        } else if self.osaka_time.is_some() {
            Fork::Osaka
        } else if self.prague_time.is_some() {
            Fork::Prague
        } else if self.cancun_time.is_some() {
            Fork::Cancun
        } else {
            Fork::Paris
        }
    }

    /// The activation timestamp of a timestamp-scheduled fork. `None` when the fork is
    /// not scheduled, or is activated by block number (Paris and earlier), since a block
    /// number is not a timestamp.
    pub fn get_activation_timestamp_for_fork(&self, fork: Fork) -> Option<u64> {
        match fork {
            Fork::Shanghai => self.shanghai_time,
            Fork::Cancun => self.cancun_time,
            Fork::Prague => self.prague_time,
            Fork::Osaka => self.osaka_time,
            Fork::BPO1 => self.bpo1_time,
            Fork::BPO2 => self.bpo2_time,
            Fork::BPO3 => self.bpo3_time,
            Fork::BPO4 => self.bpo4_time,
            Fork::BPO5 => self.bpo5_time,
            Fork::Amsterdam => self.amsterdam_time,
            Fork::Hegota => self.hegota_time,
            Fork::LStar => self.lstar_time,
            _ => None,
        }
    }

    pub fn get_blob_schedule_for_fork(&self, fork: Fork) -> Option<ForkBlobSchedule> {
        // Blob params are timestamp-scheduled from Cancun onward; earlier forks are
        // activated by block number and have no blob schedule. Resolving through the
        // fork's activation timestamp keeps this in step with the inheritance rules in
        // `get_fork_blob_schedule`, so a named fork that declares no entry of its own
        // reports the entry actually in force at its activation.
        if fork < Fork::Cancun {
            return None;
        }
        self.get_activation_timestamp_for_fork(fork)
            .and_then(|timestamp| self.get_fork_blob_schedule(timestamp))
    }

    pub fn gather_forks(&self, genesis_header: BlockHeader) -> (Vec<u64>, Vec<u64>) {
        let mut block_number_based_forks: Vec<u64> = vec![
            self.homestead_block,
            if self.dao_fork_support {
                self.dao_fork_block
            } else {
                None
            },
            self.eip150_block,
            self.eip155_block,
            self.eip158_block,
            self.byzantium_block,
            self.constantinople_block,
            self.petersburg_block,
            self.istanbul_block,
            self.muir_glacier_block,
            self.berlin_block,
            self.london_block,
            self.arrow_glacier_block,
            self.gray_glacier_block,
            self.merge_netsplit_block,
        ]
        .into_iter()
        .flatten()
        .collect();

        // Remove repeated values
        block_number_based_forks.sort();
        block_number_based_forks.dedup();

        let mut timestamp_based_forks: Vec<u64> = vec![
            self.shanghai_time,
            self.cancun_time,
            self.prague_time,
            self.osaka_time,
            self.bpo1_time,
            self.bpo2_time,
            self.bpo3_time,
            self.bpo4_time,
            self.bpo5_time,
            self.amsterdam_time,
            self.hegota_time,
            self.lstar_time,
            self.verkle_time,
        ]
        .into_iter()
        .flatten()
        .collect();

        // Remove repeated values
        timestamp_based_forks.sort();
        timestamp_based_forks.dedup();

        // Filter forks before genesis
        block_number_based_forks.retain(|block_number| *block_number != 0);
        timestamp_based_forks.retain(|block_timestamp| *block_timestamp > genesis_header.timestamp);

        (block_number_based_forks, timestamp_based_forks)
    }
}

#[allow(unused)]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct GenesisAccount {
    #[serde(default, with = "crate::serde_utils::bytes")]
    pub code: Bytes,
    #[serde(default)]
    pub storage: BTreeMap<U256, U256>,
    #[serde(deserialize_with = "crate::serde_utils::u256::hex_or_dec::deserialize")]
    pub balance: U256,
    #[serde(default, with = "crate::serde_utils::u64::hex_or_dec")]
    pub nonce: u64,
}

impl Genesis {
    pub fn get_block(&self) -> Block {
        Block::new(self.get_block_header(), self.get_block_body())
    }

    fn get_block_header(&self) -> BlockHeader {
        let mut blob_gas_used: Option<u64> = None;
        let mut excess_blob_gas: Option<u64> = None;

        if let Some(cancun_time) = self.config.cancun_time
            && cancun_time <= self.timestamp
        {
            blob_gas_used = Some(self.blob_gas_used.unwrap_or(0));
            excess_blob_gas = Some(self.excess_blob_gas.unwrap_or(0));
        }
        let base_fee_per_gas = self.base_fee_per_gas.or_else(|| {
            self.config
                .is_london_activated(0)
                .then_some(INITIAL_BASE_FEE)
        });

        let withdrawals_root = self
            .config
            .is_shanghai_activated(self.timestamp)
            .then_some(compute_withdrawals_root(&[], &NativeCrypto));

        let parent_beacon_block_root = self
            .config
            .is_cancun_activated(self.timestamp)
            .then_some(H256::zero());

        let requests_hash = self
            .config
            .is_prague_activated(self.timestamp)
            .then_some(self.requests_hash.unwrap_or(*DEFAULT_REQUESTS_HASH));

        let block_access_list_hash = self
            .config
            .is_amsterdam_activated(self.timestamp)
            .then_some(
                self.block_access_list_hash
                    .unwrap_or(*EMPTY_BLOCK_ACCESS_LIST_HASH),
            );

        let slot_number = self
            .config
            .is_amsterdam_activated(self.timestamp)
            .then_some(self.slot_number.unwrap_or(0));

        BlockHeader {
            parent_hash: H256::zero(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            coinbase: self.coinbase,
            state_root: self.compute_state_root(),
            transactions_root: compute_transactions_root(&[], &NativeCrypto),
            receipts_root: compute_receipts_root(&[], &NativeCrypto),
            logs_bloom: Bloom::zero(),
            difficulty: self.difficulty,
            number: 0,
            gas_limit: self.gas_limit,
            gas_used: 0,
            timestamp: self.timestamp,
            extra_data: self.extra_data.clone(),
            prev_randao: self.mix_hash,
            nonce: self.nonce,
            base_fee_per_gas,
            withdrawals_root,
            blob_gas_used,
            excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
            slot_number,
            ..Default::default()
        }
    }

    fn get_block_body(&self) -> BlockBody {
        BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: Some(vec![]),
        }
    }

    pub fn compute_state_root(&self) -> H256 {
        let iter = self.alloc.iter().map(|(addr, account)| {
            (
                keccak_hash(addr).to_vec(),
                AccountState::from(account).encode_to_vec(),
            )
        });
        Trie::compute_hash_from_unsorted_iter(iter, &NativeCrypto)
    }
}
#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::{fs::File, io::BufReader};

    use ethereum_types::H160;

    use crate::types::INITIAL_BASE_FEE;

    use super::*;

    #[test]
    fn terminal_total_difficulty_accepts_number_or_hex_string() {
        // geth/reth-style genesis files encode terminalTotalDifficulty as a
        // bare decimal number that exceeds u64::MAX; ethrex must accept it as
        // well as the 0x-hex-string form.
        let dca = r#""depositContractAddress":"0x00000000219ab540356cbb839cbe05303d7705fa""#;

        let from_number: ChainConfig = serde_json::from_str(&format!(
            r#"{{"chainId":1,"terminalTotalDifficulty":58750000000000000000000,{dca}}}"#
        ))
        .expect("number-encoded TTD should parse");
        // Every digit counts: through an f64 this would be 58749999999999996329984.
        assert_eq!(
            from_number.terminal_total_difficulty,
            Some(U256::from(58750000000000000000000u128))
        );

        let from_hex: ChainConfig = serde_json::from_str(&format!(
            r#"{{"chainId":1,"terminalTotalDifficulty":"0xc70d808a128d7380000",{dca}}}"#
        ))
        .expect("hex-string TTD should parse");
        assert_eq!(
            from_hex.terminal_total_difficulty,
            Some(U256::from(58750000000000000000000u128))
        );

        let small: ChainConfig = serde_json::from_str(&format!(
            r#"{{"chainId":1,"terminalTotalDifficulty":17000000000000000,{dca}}}"#
        ))
        .expect("small number TTD should parse");
        assert_eq!(
            small.terminal_total_difficulty,
            Some(U256::from(17000000000000000u128))
        );
    }

    #[test]
    fn terminal_total_difficulty_is_absent_only_when_null_or_omitted() {
        let dca = r#""depositContractAddress":"0x00000000219ab540356cbb839cbe05303d7705fa""#;
        let omitted: ChainConfig =
            serde_json::from_str(&format!(r#"{{"chainId":1,{dca}}}"#)).unwrap();
        assert_eq!(omitted.terminal_total_difficulty, None);

        let read = |ttd: &str| {
            serde_json::from_str::<ChainConfig>(&format!(
                r#"{{"chainId":1,"terminalTotalDifficulty":{ttd},{dca}}}"#
            ))
            .map(|config| config.terminal_total_difficulty)
        };
        assert_eq!(read("null").unwrap(), None);

        let above_max =
            "115792089237316195423570985008687907853269984665640564039457584007913129639936";
        let above_max_hex = format!(r#""0x1{}""#, "0".repeat(64));
        for malformed in [
            // Numbers that are not whole decimal digits.
            "-1",
            "-0",
            "1.5",
            "17.0",
            "58750000000000000000000.5",
            "5.875e22",
            "1e78",
            // 2^256.
            above_max,
            &above_max_hex,
            // Strings that are not one optional 0x and hex digits.
            r#""""#,
            r#""0x""#,
            r#""0x0x1""#,
            r#""0X1""#,
            r#""0xg""#,
            r#""-0x1""#,
            r#""+1""#,
            r#""0x1_0""#,
            r#"" 0x1""#,
            r#""0x1 ""#,
            r#""1.5""#,
            // Other JSON types.
            "true",
            "false",
            "[]",
            "[1]",
            "{}",
            r#"{"value":1}"#,
        ] {
            let error = read(malformed)
                .expect_err(&format!("{malformed} is not a terminal total difficulty"));
            assert!(
                error.to_string().contains("a u256 value must be"),
                "{malformed}: {error}"
            );
        }
    }

    /// A `ChainConfig` with a different value in each field, so that a field read at the
    /// wrong offset shows.
    fn config_with_distinct_fields() -> ChainConfig {
        ChainConfig {
            chain_id: 0x0101,
            homestead_block: Some(0x0201),
            dao_fork_block: Some(0x0202),
            dao_fork_support: true,
            eip150_block: Some(0x0203),
            eip155_block: Some(0x0204),
            eip158_block: Some(0x0205),
            byzantium_block: Some(0x0206),
            constantinople_block: Some(0x0207),
            petersburg_block: Some(0x0208),
            istanbul_block: Some(0x0209),
            muir_glacier_block: Some(0x020a),
            berlin_block: Some(0x020b),
            london_block: Some(0x020c),
            arrow_glacier_block: Some(0x020d),
            gray_glacier_block: Some(0x020e),
            merge_netsplit_block: Some(0x020f),
            shanghai_time: Some(0x0301),
            cancun_time: Some(0x0302),
            prague_time: Some(0x0303),
            verkle_time: None,
            osaka_time: Some(0x0304),
            bpo1_time: Some(0x0305),
            bpo2_time: Some(0x0306),
            amsterdam_time: Some(0x0307),
            terminal_total_difficulty: Some(U256::from(58_750_000_000_000_000_000_000u128)),
            terminal_total_difficulty_passed: true,
            blob_schedule: BlobSchedule {
                bpo3: Some(ForkBlobSchedule {
                    target: 0x0401,
                    max: 0x0402,
                    base_fee_update_fraction: 0x0403,
                }),
                ..Default::default()
            },
            deposit_contract_address: H160::repeat_byte(0xdc),
            enable_verkle_at_genesis: true,
            ..Default::default()
        }
    }

    /// The rkyv archive of [`config_with_distinct_fields`] written when
    /// `terminal_total_difficulty` was an `Option<u128>`. The L2 rollup store keeps such
    /// archives, inside prover inputs, and reads them back after an upgrade.
    const ARCHIVE_WITH_U128_TERMINAL_TOTAL_DIFFICULTY: &[u8] = &hex_literal::hex!(
        "01010000000000000101020000000000000102020000000000000101030200000000000001040200"
        "00000000000105020000000000000106020000000000000107020000000000000108020000000000"
        "00010902000000000000010a02000000000000010b02000000000000010c02000000000000010d02"
        "000000000000010e02000000000000010f0200000000000001010300000000000001020300000000"
        "00000103030000000000000000000000000000000104030000000000000105030000000000000106"
        "03000000000000000000000000000000000000000000000000000000000000000000010703000000"
        "00000000000000000000000000000000000000000001000038d728a108d8700c00000000000001ed"
        "f0320000000000060000000300000064694c0000000000090000000600000064694c000000000009"
        "00000006000000515a7f00000000000f0000000a0000003f4bb20000000000150000000e00000001"
        "03040000000000000204000001040000000000000000000000000000000000000000000000000000"
        "000000000000000000000000000000000000000000000000000000dcdcdcdcdcdcdcdcdcdcdcdcdc"
        "dcdcdcdcdcdcdc01"
    );

    #[test]
    fn chain_config_archived_with_a_u128_terminal_total_difficulty_still_reads() {
        let archive = ARCHIVE_WITH_U128_TERMINAL_TOTAL_DIFFICULTY;
        let config = config_with_distinct_fields();
        assert_eq!(
            rkyv::from_bytes::<ChainConfig, rkyv::rancor::Error>(archive).unwrap(),
            config
        );
        // The bytes are the same in the other direction, so a node still on the previous
        // version reads what this one writes.
        assert_eq!(
            rkyv::to_bytes::<rkyv::rancor::Error>(&config)
                .unwrap()
                .as_slice(),
            archive
        );
    }

    #[test]
    fn chain_config_archive_keeps_a_terminal_total_difficulty_above_u128_max() {
        for ttd in [U256::from(u128::MAX) + 1, U256::MAX] {
            let config = ChainConfig {
                terminal_total_difficulty: Some(ttd),
                ..config_with_distinct_fields()
            };
            let archive = rkyv::to_bytes::<rkyv::rancor::Error>(&config).unwrap();
            assert_eq!(
                rkyv::from_bytes::<ChainConfig, rkyv::rancor::Error>(&archive).unwrap(),
                config
            );
        }
    }

    #[test]
    fn terminal_total_difficulty_holds_256_bit_values_and_keeps_its_hex_form() {
        let dca = r#""depositContractAddress":"0x00000000219ab540356cbb839cbe05303d7705fa""#;
        let read = |ttd: &str| {
            serde_json::from_str::<ChainConfig>(&format!(
                r#"{{"chainId":1,"terminalTotalDifficulty":{ttd},{dca}}}"#
            ))
            .map(|config| config.terminal_total_difficulty)
        };
        let two_to_the = |bits: usize| U256::one() << bits;

        // Hex strings are read exactly, above u128::MAX too, with or without `0x`.
        let undecided = U256::MAX - U256::from(1023);
        assert_eq!(
            read(&format!(r#""{undecided:#x}""#)).unwrap(),
            Some(undecided)
        );
        assert_eq!(
            read(&format!(r#""{:#x}""#, two_to_the(128))).unwrap(),
            Some(two_to_the(128))
        );
        assert_eq!(read(r#""1f""#).unwrap(), Some(U256::from(0x1f)));
        // So are bare numbers, whether the reader is given the file's text or a parsed
        // `Value`, which can only hold a number exactly up to u64::MAX.
        for value in [
            U256::from(u64::MAX) + 1,
            two_to_the(128) + 1,
            two_to_the(200) + 1,
            undecided,
            U256::MAX,
        ] {
            assert_eq!(read(&value.to_string()).unwrap(), Some(value));
        }
        let parsed = serde_json::json!({
            "chainId": 1,
            "terminalTotalDifficulty": u64::MAX,
            "depositContractAddress": Address::zero(),
        });
        assert_eq!(
            serde_json::from_value::<ChainConfig>(parsed)
                .unwrap()
                .terminal_total_difficulty,
            Some(U256::from(u64::MAX))
        );

        // Written as a 0x-hex string, the form it had as a u128, so a stored
        // configuration reads back the same.
        let mut config = ChainConfig {
            terminal_total_difficulty: Some(U256::zero()),
            ..Default::default()
        };
        let written = |config: &ChainConfig| {
            serde_json::to_value(config).unwrap()["terminalTotalDifficulty"].clone()
        };
        assert_eq!(written(&config), serde_json::json!("0x0"));
        config.terminal_total_difficulty = Some(U256::from(58750000000000000000000u128));
        assert_eq!(written(&config), serde_json::json!("0xc70d808a128d7380000"));
        config.terminal_total_difficulty = Some(undecided);
        assert_eq!(
            written(&config),
            serde_json::json!("0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffc00")
        );
        let round_trip: ChainConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(round_trip, config);
        config.terminal_total_difficulty = None;
        assert_eq!(written(&config), serde_json::Value::Null);
    }

    #[test]
    fn genesis_quantities_accept_numbers_and_hex_or_decimal_strings() {
        // geth reads these fields as a JSON number, a 0x-hex string or a decimal
        // string, and genesis files written by other tooling use all three. An
        // unprefixed string is decimal, so "10" must not be read as 0x10.
        let fixture: serde_json::Value = serde_json::from_reader(BufReader::new(
            File::open("../../fixtures/genesis/l1.json").expect("Failed to open genesis file"),
        ))
        .expect("Failed to deserialize genesis file");
        for encoded in [
            serde_json::json!(10),
            serde_json::json!("0xa"),
            serde_json::json!("0XA"),
            serde_json::json!("10"),
        ] {
            let account: GenesisAccount =
                serde_json::from_value(serde_json::json!({"balance": encoded, "nonce": encoded}))
                    .expect("account quantities should parse");
            assert_eq!(
                (account.balance, account.nonce),
                (U256::from(10), 10),
                "account quantities {encoded}"
            );

            let mut genesis = fixture.clone();
            for field in [
                "gasLimit",
                "nonce",
                "timestamp",
                "baseFeePerGas",
                "blobGasUsed",
                "excessBlobGas",
                "slotNumber",
            ] {
                genesis[field] = encoded.clone();
            }
            let genesis: Genesis =
                serde_json::from_value(genesis).expect("genesis header fields should parse");
            assert_eq!(
                (genesis.gas_limit, genesis.nonce, genesis.timestamp),
                (10, 10, 10),
                "genesis header fields {encoded}"
            );
            assert_eq!(
                (
                    genesis.base_fee_per_gas,
                    genesis.blob_gas_used,
                    genesis.excess_blob_gas,
                    genesis.slot_number
                ),
                (Some(10), Some(10), Some(10), Some(10)),
                "optional genesis header fields {encoded}"
            );
        }

        // As in geth, an empty string is 0.
        let account: GenesisAccount =
            serde_json::from_value(serde_json::json!({"balance": "", "nonce": ""}))
                .expect("empty account quantities should parse");
        assert_eq!((account.balance, account.nonce), (U256::zero(), 0));

        for invalid in [
            serde_json::json!(-1),
            serde_json::json!("0xzz"),
            serde_json::json!("0x"),
            serde_json::json!("0x0x10"),
            serde_json::json!("+10"),
            serde_json::json!(true),
        ] {
            assert!(
                serde_json::from_value::<GenesisAccount>(
                    serde_json::json!({"balance": "0", "nonce": invalid})
                )
                .is_err(),
                "account nonce {invalid} must be rejected"
            );
            assert!(
                serde_json::from_value::<GenesisAccount>(serde_json::json!({"balance": invalid}))
                    .is_err(),
                "account balance {invalid} must be rejected"
            );
        }
        // serde_json holds an integer this large as a float, so it must be rejected
        // rather than rounded.
        assert!(
            serde_json::from_str::<GenesisAccount>(r#"{"balance": 1000000000000000000000000}"#)
                .is_err(),
            "a balance above u64::MAX given as a JSON number must be rejected"
        );
    }

    #[test]
    fn pow_genesis_detection() {
        // Default genesis: difficulty 0 (post-merge at genesis) -> supported.
        let mut g = Genesis::default();
        assert!(!is_unsupported_pow_genesis(&g));

        // PoW genesis: non-zero difficulty, no merge configured -> unsupported.
        g.difficulty = U256::from(0x4000_0000u64);
        assert!(is_unsupported_pow_genesis(&g));

        // Mainnet-style: non-zero difficulty but TTD configured -> supported.
        g.config.terminal_total_difficulty = Some(U256::from(58750000000000000000000u128));
        assert!(!is_unsupported_pow_genesis(&g));

        // Merge-netsplit block configured (no TTD) -> supported.
        g.config.terminal_total_difficulty = None;
        g.config.merge_netsplit_block = Some(15537394);
        assert!(!is_unsupported_pow_genesis(&g));

        // TTD = Some(0) sentinel (PoS from genesis), non-zero difficulty -> supported.
        g.config.merge_netsplit_block = None;
        g.config.terminal_total_difficulty = Some(U256::zero());
        assert!(!is_unsupported_pow_genesis(&g));

        // terminal_total_difficulty_passed with no TTD value (post-merge snapshot
        // that dropped the redundant field), non-zero difficulty -> supported.
        g.config.terminal_total_difficulty = None;
        g.config.terminal_total_difficulty_passed = true;
        assert!(!is_unsupported_pow_genesis(&g));
    }

    #[test]
    fn deserialize_genesis_file() {
        // Deserialize genesis file
        let file = File::open("../../fixtures/genesis/kurtosis.json")
            .expect("Failed to open genesis file");
        let reader = BufReader::new(file);
        let genesis: Genesis =
            serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
        // Check Genesis fields
        // Chain config
        let expected_chain_config = ChainConfig {
            chain_id: 3151908_u64,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            merge_netsplit_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(1718232101),
            terminal_total_difficulty: Some(U256::zero()),
            terminal_total_difficulty_passed: true,
            deposit_contract_address: H160::from_str("0x4242424242424242424242424242424242424242")
                .unwrap(),
            // Note this BlobSchedule config is not the default
            blob_schedule: BlobSchedule {
                cancun: ForkBlobSchedule {
                    target: 2,
                    max: 3,
                    base_fee_update_fraction: 6676954,
                },
                prague: ForkBlobSchedule {
                    target: 3,
                    max: 4,
                    base_fee_update_fraction: 13353908,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(&genesis.config, &expected_chain_config);
        // Genesis header fields
        assert_eq!(genesis.coinbase, Address::from([0; 20]));
        assert_eq!(genesis.difficulty, U256::from(1));
        assert!(genesis.extra_data.is_empty());
        assert_eq!(genesis.gas_limit, 0x17d7840);
        assert_eq!(genesis.nonce, 0x1234);
        assert_eq!(genesis.mix_hash, H256::from([0; 32]));
        assert_eq!(genesis.timestamp, 1718040081);
        // Check alloc field
        // We will only check a couple of the hashmap's values as it is quite large
        let addr_a = Address::from_str("0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02").unwrap();
        assert!(genesis.alloc.contains_key(&addr_a));
        let expected_account_a = GenesisAccount {
        code: Bytes::from(hex::decode("3373fffffffffffffffffffffffffffffffffffffffe14604d57602036146024575f5ffd5b5f35801560495762001fff810690815414603c575f5ffd5b62001fff01545f5260205ff35b5f5ffd5b62001fff42064281555f359062001fff015500").unwrap()),
        balance: 0.into(),
        nonce: 1,
        storage: Default::default(),
    };
        assert_eq!(genesis.alloc[&addr_a], expected_account_a);
        // Check some storage values from another account
        let addr_b = Address::from_str("0x4242424242424242424242424242424242424242").unwrap();
        assert!(genesis.alloc.contains_key(&addr_b));
        let addr_b_storage = &genesis.alloc[&addr_b].storage;
        assert_eq!(
            addr_b_storage.get(
                &U256::from_str(
                    "0x0000000000000000000000000000000000000000000000000000000000000022"
                )
                .unwrap()
            ),
            Some(
                &U256::from_str(
                    "0xf5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4b"
                )
                .unwrap()
            )
        );
        assert_eq!(
            addr_b_storage.get(
                &U256::from_str(
                    "0x0000000000000000000000000000000000000000000000000000000000000038"
                )
                .unwrap()
            ),
            Some(
                &U256::from_str(
                    "0xe71f0aa83cc32edfbefa9f4d3e0174ca85182eec9f3a09f6a6c0df6377a510d7"
                )
                .unwrap()
            )
        );
    }

    #[test]
    fn genesis_block() {
        // Deserialize genesis file
        let file = File::open("../../fixtures/genesis/kurtosis.json")
            .expect("Failed to open genesis file");
        let reader = BufReader::new(file);
        let genesis: Genesis =
            serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
        let genesis_block = genesis.get_block();
        let header = genesis_block.header;
        let body = genesis_block.body;
        assert_eq!(header.parent_hash, H256::from([0; 32]));
        assert_eq!(header.ommers_hash, *DEFAULT_OMMERS_HASH);
        assert_eq!(header.coinbase, Address::default());
        assert_eq!(
            header.state_root,
            H256::from_str("0x2dab6a1d6d638955507777aecea699e6728825524facbd446bd4e86d44fa5ecd")
                .unwrap()
        );
        assert_eq!(
            header.transactions_root,
            compute_transactions_root(&[], &NativeCrypto)
        );
        assert_eq!(
            header.receipts_root,
            compute_receipts_root(&[], &NativeCrypto)
        );
        assert_eq!(header.logs_bloom, Bloom::default());
        assert_eq!(header.difficulty, U256::from(1));
        assert_eq!(header.gas_limit, 25_000_000);
        assert_eq!(header.gas_used, 0);
        assert_eq!(header.timestamp, 1_718_040_081);
        assert_eq!(header.extra_data, Bytes::default());
        assert_eq!(header.prev_randao, H256::from([0; 32]));
        assert_eq!(header.nonce, 4660);
        assert_eq!(
            header.base_fee_per_gas.unwrap_or(INITIAL_BASE_FEE),
            INITIAL_BASE_FEE
        );
        assert_eq!(
            header.withdrawals_root,
            Some(compute_withdrawals_root(&[], &NativeCrypto))
        );
        assert_eq!(header.blob_gas_used, Some(0));
        assert_eq!(header.excess_blob_gas, Some(0));
        assert_eq!(header.parent_beacon_block_root, Some(H256::zero()));
        assert!(body.transactions.is_empty());
        assert!(body.ommers.is_empty());
        assert!(body.withdrawals.is_some_and(|w| w.is_empty()));
    }

    #[test]
    // Parses genesis received by kurtosis and checks that the hash matches the next block's parent hash
    fn read_and_compute_kurtosis_hash() {
        let file = File::open("../../fixtures/genesis/kurtosis.json")
            .expect("Failed to open genesis file");
        let reader = BufReader::new(file);
        let genesis: Genesis =
            serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
        let genesis_block_hash = genesis.get_block().hash();
        assert_eq!(
            genesis_block_hash,
            H256::from_str("0xcb5306dd861d0f2c1f9952fbfbc75a46d0b6ce4f37bea370c3471fe8410bf40b")
                .unwrap()
        )
    }

    #[test]
    fn parse_hive_genesis_file() {
        let file =
            File::open("../../fixtures/genesis/hive.json").expect("Failed to open genesis file");
        let reader = BufReader::new(file);
        let _genesis: Genesis =
            serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
    }

    #[test]
    fn read_and_compute_hive_hash() {
        let file =
            File::open("../../fixtures/genesis/hive.json").expect("Failed to open genesis file");
        let reader = BufReader::new(file);
        let genesis: Genesis =
            serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
        let computed_block_hash = genesis.get_block().hash();
        let genesis_block_hash =
            H256::from_str("0x30f516e34fc173bb5fc4daddcc7532c4aca10b702c7228f3c806b4df2646fb7e")
                .unwrap();
        assert_eq!(genesis_block_hash, computed_block_hash)
    }

    #[test]
    fn deserialize_chain_config_blob_schedule() {
        let json = r#"

            {
                "chainId": 123,
                "blobSchedule": {
                  "cancun": {
                    "target": 1,
                    "max": 2,
                    "baseFeeUpdateFraction": 10000
                  },
                  "prague": {
                    "target": 3,
                    "max": 4,
                    "baseFeeUpdateFraction": 20000
                  }
                },
                "depositContractAddress": "0x4242424242424242424242424242424242424242"
            }
            "#;

        let config: ChainConfig =
            serde_json::from_str(json).expect("Failed to deserialize ChainConfig");
        let expected_chain_config = ChainConfig {
            chain_id: 123,
            blob_schedule: BlobSchedule {
                cancun: ForkBlobSchedule {
                    target: 1,
                    max: 2,
                    base_fee_update_fraction: 10000,
                },
                prague: ForkBlobSchedule {
                    target: 3,
                    max: 4,
                    base_fee_update_fraction: 20000,
                },
                ..Default::default()
            },
            deposit_contract_address: H160::from_str("0x4242424242424242424242424242424242424242")
                .unwrap(),
            ..Default::default()
        };
        assert_eq!(&config, &expected_chain_config);
    }

    #[test]
    fn deserialize_chain_config_missing_entire_blob_schedule() {
        let json = r#"
            {
                "chainId": 123,
                "depositContractAddress": "0x4242424242424242424242424242424242424242"
            }
            "#;

        let config: ChainConfig =
            serde_json::from_str(json).expect("Failed to deserialize ChainConfig");
        let expected_chain_config = ChainConfig {
            chain_id: 123,
            blob_schedule: BlobSchedule {
                cancun: ForkBlobSchedule {
                    target: 3,
                    max: 6,
                    base_fee_update_fraction: 3338477,
                },
                prague: ForkBlobSchedule {
                    target: 6,
                    max: 9,
                    base_fee_update_fraction: 5007716,
                },
                ..Default::default()
            },
            deposit_contract_address: H160::from_str("0x4242424242424242424242424242424242424242")
                .unwrap(),
            ..Default::default()
        };
        assert_eq!(&config, &expected_chain_config);
    }

    #[test]
    fn deserialize_chain_config_missing_cancun_blob_schedule() {
        let json = r#"
            {
                "chainId": 123,
                "blobSchedule": {
                    "prague": {
                      "target": 3,
                      "max": 4,
                      "baseFeeUpdateFraction": 20000
                    }
                },
                "depositContractAddress": "0x4242424242424242424242424242424242424242"
            }
            "#;

        let config: ChainConfig =
            serde_json::from_str(json).expect("Failed to deserialize ChainConfig");
        let expected_chain_config = ChainConfig {
            chain_id: 123,
            blob_schedule: BlobSchedule {
                cancun: ForkBlobSchedule {
                    target: 3,
                    max: 6,
                    base_fee_update_fraction: 3338477,
                },
                prague: ForkBlobSchedule {
                    target: 3,
                    max: 4,
                    base_fee_update_fraction: 20000,
                },
                ..Default::default()
            },
            deposit_contract_address: H160::from_str("0x4242424242424242424242424242424242424242")
                .unwrap(),
            ..Default::default()
        };
        assert_eq!(&config, &expected_chain_config);
    }

    #[test]
    fn deserialize_chain_config_missing_prague_blob_schedule() {
        let json = r#"
            {
                "chainId": 123,
                "blobSchedule": {
                  "cancun": {
                    "target": 1,
                    "max": 2,
                    "baseFeeUpdateFraction": 10000
                  }
                },
                "depositContractAddress": "0x4242424242424242424242424242424242424242"
            }
            "#;

        let config: ChainConfig =
            serde_json::from_str(json).expect("Failed to deserialize ChainConfig");
        let expected_chain_config = ChainConfig {
            chain_id: 123,
            blob_schedule: BlobSchedule {
                cancun: ForkBlobSchedule {
                    target: 1,
                    max: 2,
                    base_fee_update_fraction: 10000,
                },
                prague: ForkBlobSchedule {
                    target: 6,
                    max: 9,
                    base_fee_update_fraction: 5007716,
                },
                ..Default::default()
            },
            deposit_contract_address: H160::from_str("0x4242424242424242424242424242424242424242")
                .unwrap(),
            ..Default::default()
        };
        assert_eq!(&config, &expected_chain_config);
    }

    #[test]
    fn deserialize_chain_config_missing_deposit_contract_address() {
        let json = r#"
            {
                "chainId": 123
            }
            "#;

        let result: Result<ChainConfig, _> = serde_json::from_str(json);

        assert!(result.is_err());

        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("missing field `depositContractAddress`"),);
    }

    #[test]
    fn lstar_fork_ordering_and_activation() {
        // LStar is the highest fork and strictly greater than Amsterdam.
        assert!(Fork::LStar > Fork::Amsterdam);
        assert_eq!(<&str>::from(Fork::LStar), "LStar");

        let mut cfg = ChainConfig {
            lstar_time: Some(100),
            ..Default::default()
        };
        assert!(!cfg.is_lstar_activated(99));
        assert!(cfg.is_lstar_activated(100));
        assert!(cfg.is_lstar_activated(101));

        cfg.lstar_time = None;
        assert!(!cfg.is_lstar_activated(u64::MAX));
    }

    #[test]
    fn native_l2_genesis_activates_amsterdam() {
        let file = File::open("../../fixtures/genesis/native_l2.json")
            .expect("Failed to open native_l2.json");
        let reader = BufReader::new(file);
        let genesis: Genesis =
            serde_json::from_reader(reader).expect("Failed to deserialize native_l2.json");
        assert_eq!(
            genesis.config.get_fork(0),
            Fork::Amsterdam,
            "native_l2.json genesis should activate Amsterdam at timestamp 0"
        );
        // Confirm blobSchedule falls back to bpo2 (no explicit amsterdam entry).
        let bs = genesis
            .config
            .get_fork_blob_schedule(0)
            .expect("Amsterdam implies bpo2 blob schedule");
        assert_eq!(bs.max, 21, "Amsterdam should inherit bpo2 max=21");
    }

    #[test]
    fn lstar_fork_resolution() {
        // Genesis-activated Amsterdam + LStar (LStar at a later time).
        let cfg = ChainConfig {
            cancun_time: Some(0),
            prague_time: Some(0),
            amsterdam_time: Some(0),
            lstar_time: Some(1000),
            ..Default::default()
        };

        // Before LStar: highest active fork is Amsterdam.
        assert_eq!(cfg.get_fork(999), Fork::Amsterdam);
        // At/after LStar: highest active fork is LStar.
        assert_eq!(cfg.get_fork(1000), Fork::LStar);

        // next_fork: at Amsterdam (pre-LStar) the next scheduled fork is LStar; at LStar there is none.
        assert_eq!(cfg.next_fork(999), Some(Fork::LStar));
        assert_eq!(cfg.next_fork(1000), None);

        // get_last_scheduled_fork reflects LStar once scheduled.
        assert_eq!(cfg.get_last_scheduled_fork(), Fork::LStar);

        // Activation timestamp round-trips.
        assert_eq!(
            cfg.get_activation_timestamp_for_fork(Fork::LStar),
            Some(1000)
        );

        // Blob schedule at LStar inherits Amsterdam's (which inherits bpo2, max=9 default).
        let sched_lstar = cfg
            .get_fork_blob_schedule(1000)
            .expect("lstar blob schedule");
        let sched_amsterdam = cfg
            .get_fork_blob_schedule(999)
            .expect("amsterdam blob schedule");
        assert_eq!(sched_lstar.max, sched_amsterdam.max);
    }

    #[test]
    fn test_hegota_after_amsterdam() {
        // Discriminant ordering: Hegota strictly follows Amsterdam.
        assert!(Fork::Hegota > Fork::Amsterdam);
        assert_eq!(Fork::Hegota as u8, 26);
        assert_eq!(Fork::Amsterdam as u8, 25);

        // String conversion.
        let hegota_str: &str = Fork::Hegota.into();
        assert_eq!(hegota_str, "Hegota");

        // Activation predicate boundary behavior.
        let mut config = ChainConfig {
            chain_id: 1,
            deposit_contract_address: Address::default(),
            ..Default::default()
        };
        config.hegota_time = Some(1000);
        assert!(!config.is_hegota_activated(999));
        assert!(config.is_hegota_activated(1000));
        assert!(config.is_hegota_activated(1001));

        // None means inactive.
        config.hegota_time = None;
        assert!(!config.is_hegota_activated(0));
        assert!(!config.is_hegota_activated(u64::MAX));

        // get_fork returns Hegota when both Amsterdam and Hegota are active.
        let mut config = ChainConfig {
            chain_id: 1,
            deposit_contract_address: Address::default(),
            ..Default::default()
        };
        config.amsterdam_time = Some(500);
        config.hegota_time = Some(1000);
        assert_eq!(config.get_fork(499), Fork::Paris);
        assert_eq!(config.get_fork(500), Fork::Amsterdam);
        assert_eq!(config.get_fork(999), Fork::Amsterdam);
        assert_eq!(config.get_fork(1000), Fork::Hegota);
        assert_eq!(config.get_fork(2000), Fork::Hegota);

        // next_fork transitions correctly.
        assert_eq!(config.next_fork(500), Some(Fork::Hegota));
        assert_eq!(config.next_fork(1000), None);

        // get_last_scheduled_fork picks Hegota when scheduled.
        assert_eq!(config.get_last_scheduled_fork(), Fork::Hegota);

        // get_activation_timestamp_for_fork returns the right value.
        assert_eq!(
            config.get_activation_timestamp_for_fork(Fork::Hegota),
            Some(1000)
        );
    }

    #[test]
    fn chain_config_accepts_heze_and_bogota_aliases_for_hegota_time() {
        for key in [
            "hegotaTime",
            "hezeTime",
            "heze_time",
            "bogotaTime",
            "bogota_time",
        ] {
            let json = format!(
                r#"{{
                    "chainId": 1,
                    "depositContractAddress": "0x0000000000000000000000000000000000000000",
                    "{key}": 1700000000
                }}"#
            );
            let cfg: ChainConfig = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("alias {key} must deserialize: {e}"));
            assert_eq!(cfg.hegota_time, Some(1_700_000_000), "alias {key}");
            assert_eq!(cfg.fork(1_700_000_000), Fork::Hegota, "alias {key}");
            assert!(cfg.fork(1_699_999_999) < Fork::Hegota, "alias {key}");
        }
    }

    /// The names of `hegotaTime` on input.
    const HEGOTA_TIME_NAMES: [&str; 5] = [
        "hegotaTime",
        "hezeTime",
        "heze_time",
        "bogotaTime",
        "bogota_time",
    ];

    /// Reads the text of a config with `entries`, and the `Value` it parses to.
    fn config_with(entries: &[(&str, &str)]) -> [Result<ChainConfig, serde_json::Error>; 2] {
        let entries: String = entries
            .iter()
            .map(|(name, value)| format!(r#""{name}": {value}, "#))
            .collect();
        let address = Address::zero();
        let json =
            format!(r#"{{{entries}"chainId": 1, "depositContractAddress": "{address:#x}"}}"#);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        [serde_json::from_str(&json), serde_json::from_value(value)]
    }

    /// Geth-style genesis files write `null` for a fork that is not scheduled, so a name with
    /// `null` is as good as absent, before or after the name that has the time.
    #[test]
    fn hegota_time_is_the_one_time_among_its_names() {
        let all_null = HEGOTA_TIME_NAMES.map(|name| (name, "null"));
        for entries in [&[][..], &all_null[..1], &all_null[1..4], &all_null] {
            for config in config_with(entries) {
                assert_eq!(config.unwrap().hegota_time, None, "{entries:?}");
            }
        }
        for time in [0, 15_000, u64::MAX] {
            let text = time.to_string();
            for with_time in 0..HEGOTA_TIME_NAMES.len() {
                let mut entries = all_null;
                entries[with_time].1 = &text;
                for entries in [&entries[..], &entries[with_time..=with_time]] {
                    for config in config_with(entries) {
                        assert_eq!(config.unwrap().hegota_time, Some(time), "{entries:?}");
                    }
                }
            }
        }
    }

    /// Two times are rejected even if they agree: upstream, Heze and Bogota are two forks, and
    /// a chain with both does not run on Heze's rules alone.
    #[test]
    fn two_hegota_times_are_rejected() {
        for (i, first) in HEGOTA_TIME_NAMES.into_iter().enumerate() {
            for second in &HEGOTA_TIME_NAMES[i + 1..] {
                for (time, other) in [("0", "15000"), ("0", "0"), ("200", "100")] {
                    let entries = [(first, time), ("lstarTime", "null"), (second, other)];
                    // A parsed `Value` holds its keys in an order of its own.
                    for config in config_with(&entries) {
                        let error = config.expect_err("two times").to_string();
                        for name in [first, second] {
                            assert!(error.contains(&format!("`{name}`")), "{error}");
                        }
                        assert!(error.contains("both have a value"), "{error}");
                    }
                }
            }
        }
    }

    /// The other names change neither what a wrong value for the field is, nor how the rest
    /// of the config is read.
    #[test]
    fn a_config_with_a_wrong_field_is_rejected() {
        for (entry, expected) in [
            (
                ("hezeTime", r#""0x10""#),
                "`hegotaTime`: invalid type: string",
            ),
            (("hezeTime", "-1"), "`hegotaTime`: invalid value"),
            (("hezeTime", "1.5"), "`hegotaTime`: invalid type"),
            (("osakaTime", r#""0x10""#), "invalid type: string"),
            (("chainId", "2"), "duplicate field `chainId`"),
        ] {
            let [from_text, _] = config_with(&[entry]);
            let error = from_text.expect_err("a wrong field").to_string();
            assert!(error.contains(expected), "{entry:?}: {error}");
        }
        let error = serde_json::from_str::<ChainConfig>("[]").unwrap_err();
        assert!(error.to_string().contains("struct ChainConfig"), "{error}");
        let error = serde_json::from_str::<ChainConfig>("{}").unwrap_err();
        assert!(
            error.to_string().contains("missing field `chainId`"),
            "{error}"
        );
    }

    /// What [`config_with_distinct_fields`] was written as before `hegotaTime` and
    /// `blobSchedule` were read with their other names. Stored configs, `admin_nodeInfo` and
    /// `debug_chainConfig` have this form.
    const JSON_OF_DISTINCT_FIELDS: &str = "\
        {\"chainId\":257,\"homesteadBlock\":513,\"daoForkBlock\":514,\"daoForkSupport\":true,\
        \"eip150Block\":515,\"eip155Block\":516,\"eip158Block\":517,\"byzantiumBlock\":518,\
        \"constantinopleBlock\":519,\"petersburgBlock\":520,\"istanbulBlock\":521,\
        \"muirGlacierBlock\":522,\"berlinBlock\":523,\"londonBlock\":524,\"arrowGlacierBlock\":525,\
        \"grayGlacierBlock\":526,\"mergeNetsplitBlock\":527,\"shanghaiTime\":769,\"cancunTime\":770,\
        \"pragueTime\":771,\"verkleTime\":null,\"osakaTime\":772,\"bpo1Time\":773,\"bpo2Time\":774,\
        \"bpo3Time\":null,\"bpo4Time\":null,\"bpo5Time\":null,\"amsterdamTime\":775,\"hegotaTime\":null,\
        \"lstarTime\":null,\"terminalTotalDifficulty\":\"0xc70d808a128d7380000\",\
        \"terminalTotalDifficultyPassed\":true,\
        \"blobSchedule\":{\"cancun\":{\"baseFeeUpdateFraction\":3338477,\"max\":6,\"target\":3},\
        \"prague\":{\"baseFeeUpdateFraction\":5007716,\"max\":9,\"target\":6},\
        \"osaka\":{\"baseFeeUpdateFraction\":5007716,\"max\":9,\"target\":6},\
        \"bpo1\":{\"baseFeeUpdateFraction\":8346193,\"max\":15,\"target\":10},\
        \"bpo2\":{\"baseFeeUpdateFraction\":11684671,\"max\":21,\"target\":14},\
        \"bpo3\":{\"baseFeeUpdateFraction\":1027,\"max\":1026,\"target\":1025}},\
        \"depositContractAddress\":\"0xdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdc\",\
        \"enableVerkleAtGenesis\":true}";

    #[test]
    fn a_config_keeps_its_json_form() {
        let mut config = config_with_distinct_fields();
        assert_eq!(
            serde_json::to_string(&config).unwrap(),
            JSON_OF_DISTINCT_FIELDS
        );
        assert_eq!(
            serde_json::from_str::<ChainConfig>(JSON_OF_DISTINCT_FIELDS).unwrap(),
            config
        );

        // A Hegota time and blob schedule are written under those names only.
        let schedule = default_bpo2_schedule();
        config.hegota_time = Some(0x0308);
        config.blob_schedule.hegota = Some(schedule);
        let json = serde_json::to_value(config).unwrap();
        assert_eq!(json["hegotaTime"], 0x0308);
        assert_eq!(
            json["blobSchedule"]["hegota"],
            serde_json::to_value(schedule).unwrap()
        );
        for other_name in ["hezeTime", "heze_time", "bogotaTime", "bogota_time"] {
            assert_eq!(json.get(other_name), None);
        }
        assert_eq!(serde_json::from_value::<ChainConfig>(json).unwrap(), config);
    }

    #[test]
    fn a_blob_schedule_reads_the_hegota_entry_under_any_of_its_names() {
        let read = |entries: &str| serde_json::from_str::<BlobSchedule>(&format!("{{{entries}}}"));
        let entry = r#"{"target": 20, "max": 30, "baseFeeUpdateFraction": 123}"#;
        let hegota = ForkBlobSchedule {
            target: 20,
            max: 30,
            base_fee_update_fraction: 123,
        };
        for entries in ["", r#""heze": null"#, r#""hegota": null, "heze": null"#] {
            assert_eq!(read(entries).unwrap(), BlobSchedule::default(), "{entries}");
        }
        for name in ["hegota", "heze", "bogota"] {
            let schedule = read(&format!(r#""{name}": {entry}"#)).unwrap();
            assert_eq!(schedule.hegota, Some(hegota), "{name}");
            assert_eq!(schedule.amsterdam, None, "{name}");
        }
        let one_value = format!(r#""hegota": null, "heze": {entry}, "bogota": null"#);
        assert_eq!(read(&one_value).unwrap().hegota, Some(hegota));
        for (first, second) in [("heze", "bogota"), ("hegota", "heze"), ("bogota", "hegota")] {
            let two_values = format!(r#""{first}": {entry}, "{second}": {entry}"#);
            let error = read(&two_values).expect_err("two entries").to_string();
            let expected = format!("`{first}` and `{second}` both have a value");
            assert!(error.contains(&expected), "{error}");
        }
    }

    /// A Hegota entry takes over from any earlier one when Hegota activates, or LStar without
    /// it, and gives way to BPO3 and later from the same timestamp on. Without the entry the
    /// one in force before the fork stays.
    #[test]
    fn a_hegota_blob_entry_applies_from_the_fork_on() {
        let blobs = |target| ForkBlobSchedule {
            target,
            max: target + 10,
            base_fee_update_fraction: 1_000,
        };
        let (amsterdam, hegota, bpo3) = (blobs(16), blobs(18), blobs(20));
        let mut config = ChainConfig {
            osaka_time: Some(0),
            bpo1_time: Some(0),
            bpo2_time: Some(50),
            amsterdam_time: Some(100),
            hegota_time: Some(200),
            ..Default::default()
        };
        let at = |config: &ChainConfig, time| config.get_fork_blob_schedule(time).unwrap();

        // EIP-7892: a named fork without an entry inherits the one in force.
        assert_eq!(at(&config, 200), default_bpo2_schedule());
        config.blob_schedule.amsterdam = Some(amsterdam);
        assert_eq!(at(&config, 199), amsterdam);
        assert_eq!(at(&config, 200), amsterdam);

        config.blob_schedule.hegota = Some(hegota);
        assert_eq!(at(&config, 199), amsterdam);
        assert_eq!(at(&config, 200), hegota);
        assert_eq!(
            config.get_blob_schedule_for_fork(Fork::Hegota),
            Some(hegota)
        );

        config.blob_schedule.bpo3 = Some(bpo3);
        for (bpo3_time, before) in [(200, amsterdam), (300, hegota)] {
            config.bpo3_time = Some(bpo3_time);
            assert_eq!(at(&config, bpo3_time - 1), before);
            assert_eq!(at(&config, bpo3_time), bpo3);
        }

        config.bpo3_time = None;
        config.hegota_time = None;
        assert_eq!(at(&config, 1_000), amsterdam);
        config.lstar_time = Some(400);
        assert_eq!(at(&config, 399), amsterdam);
        assert_eq!(at(&config, 400), hegota);
    }

    #[test]
    fn next_fork_skips_unscheduled_intermediate_forks() {
        // bal-devnet-7 layout: every post-merge fork up to Osaka at t=0, Amsterdam
        // scheduled later, no BPOs scheduled. `next_fork` must return Amsterdam
        // even though the BPO chain between Osaka and Amsterdam is empty.
        let config = ChainConfig {
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            osaka_time: Some(0),
            amsterdam_time: Some(1_779_098_127),
            ..Default::default()
        };
        assert_eq!(config.next_fork(0), Some(Fork::Amsterdam));
        assert_eq!(config.next_fork(1_779_098_126), Some(Fork::Amsterdam));
        assert_eq!(config.next_fork(1_779_098_127), None);
    }

    #[test]
    fn next_fork_picks_earliest_scheduled() {
        // Contiguous schedule: at Cancun, next should be Prague (not Osaka).
        let config = ChainConfig {
            shanghai_time: Some(0),
            cancun_time: Some(100),
            prague_time: Some(200),
            osaka_time: Some(300),
            ..Default::default()
        };
        assert_eq!(config.next_fork(150), Some(Fork::Prague));
        assert_eq!(config.next_fork(250), Some(Fork::Osaka));
        assert_eq!(config.next_fork(300), None);
    }

    #[test]
    fn next_fork_returns_none_when_at_last_scheduled() {
        let config = ChainConfig {
            shanghai_time: Some(0),
            cancun_time: Some(0),
            ..Default::default()
        };
        assert_eq!(config.next_fork(0), None);
    }

    #[test]
    fn block_number_forks_have_no_activation_timestamp() {
        let config = ChainConfig {
            london_block: Some(5),
            merge_netsplit_block: Some(7),
            shanghai_time: Some(100),
            ..Default::default()
        };
        assert_eq!(config.get_activation_timestamp_for_fork(Fork::London), None);
        assert_eq!(config.get_activation_timestamp_for_fork(Fork::Paris), None);
        assert_eq!(
            config.get_activation_timestamp_for_fork(Fork::Shanghai),
            Some(100)
        );
    }

    #[test]
    fn next_fork_at_a_shared_timestamp_is_the_later_one() {
        let config = ChainConfig {
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(200),
            osaka_time: Some(200),
            ..Default::default()
        };
        assert_eq!(config.next_fork(100), Some(Fork::Osaka));
    }

    /// The rules at a BPO fork without Osaka are those of the fork before it, with the BPO
    /// fork's blob parameters.
    #[test]
    fn bpo_fork_without_osaka_keeps_the_rules_before_it() {
        let bpo3 = ForkBlobSchedule {
            target: 20,
            max: 30,
            base_fee_update_fraction: 12_345_678,
        };
        let mut config = ChainConfig {
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            bpo3_time: Some(2000),
            ..Default::default()
        };
        config.blob_schedule.bpo3 = Some(bpo3);
        assert_eq!(config.get_fork(1999), Fork::Prague);
        assert_eq!(config.get_fork(2000), Fork::Prague);
        assert_eq!(config.get_fork_blob_schedule(2000), Some(bpo3));

        // Osaka after it brings its own rules, and the BPO fork is then on top of it.
        config.osaka_time = Some(3000);
        config.amsterdam_time = Some(4000);
        assert_eq!(config.get_fork(2999), Fork::Prague);
        assert_eq!(config.get_fork(3000), Fork::BPO3);
        assert_eq!(config.get_fork(4000), Fork::Amsterdam);
    }

    /// The fork id folds in every fork scheduled by timestamp, `verkle_time` included.
    #[test]
    fn fork_id_forks_hold_every_timestamp_fork() {
        let config = ChainConfig {
            shanghai_time: Some(1),
            cancun_time: Some(2),
            prague_time: Some(3),
            osaka_time: Some(4),
            bpo1_time: Some(5),
            bpo2_time: Some(6),
            bpo3_time: Some(7),
            bpo4_time: Some(8),
            bpo5_time: Some(9),
            amsterdam_time: Some(10),
            hegota_time: Some(11),
            lstar_time: Some(12),
            verkle_time: Some(13),
            ..Default::default()
        };
        let (_, timestamp_forks) = config.gather_forks(BlockHeader::default());
        let scheduled = TIMESTAMP_SCHEDULED_FORKS
            .map(|fork| config.get_activation_timestamp_for_fork(fork).unwrap());
        assert_eq!(timestamp_forks, [&scheduled[..], &[13]].concat());
    }

    #[test]
    fn amsterdam_inherits_highest_activated_bpo_schedule() {
        // EIP-7892: Amsterdam declares no blob params of its own, so a genesis that
        // schedules BPO1 and then Amsterdam keeps BPO1's target and max across the
        // Amsterdam boundary. An unscheduled BPO2 must never contribute its schedule.
        let config: ChainConfig = serde_json::from_str(
            r#"{
                "chainId": 1,
                "depositContractAddress": "0x00000000219ab540356cbb839cbe05303d7705fa",
                "osakaTime": 0,
                "bpo1Time": 0,
                "amsterdamTime": 100,
                "blobSchedule": {
                    "cancun": {"target": 3, "max": 6, "baseFeeUpdateFraction": 3338477},
                    "prague": {"target": 6, "max": 9, "baseFeeUpdateFraction": 5007716},
                    "bpo1": {"target": 10, "max": 15, "baseFeeUpdateFraction": 8346193}
                }
            }"#,
        )
        .expect("genesis should parse");

        let bpo1 = ForkBlobSchedule {
            target: 10,
            max: 15,
            base_fee_update_fraction: 8346193,
        };
        assert_eq!(config.get_fork_blob_schedule(99), Some(bpo1));
        assert_eq!(config.get_fork_blob_schedule(100), Some(bpo1));
    }

    #[test]
    fn blob_schedule_for_fork_reports_the_inherited_entry() {
        // `eth_config` (EIP-7910) must report the blob params actually in force at a
        // fork's activation, which for Amsterdam is the highest activated BPO entry.
        let config = ChainConfig {
            osaka_time: Some(0),
            bpo1_time: Some(0),
            amsterdam_time: Some(100),
            ..Default::default()
        };

        let schedule = config
            .get_blob_schedule_for_fork(Fork::Amsterdam)
            .expect("Amsterdam must report a blob schedule");
        assert_eq!((schedule.target, schedule.max), (10, 15));

        // Forks that were never scheduled have nothing to report, and pre-Cancun forks
        // are activated by block number rather than timestamp.
        assert_eq!(config.get_blob_schedule_for_fork(Fork::BPO2), None);
        assert_eq!(config.get_blob_schedule_for_fork(Fork::London), None);
    }

    #[test]
    fn amsterdam_prefers_explicitly_pinned_schedule() {
        let mut config = ChainConfig {
            osaka_time: Some(0),
            bpo1_time: Some(0),
            bpo2_time: Some(50),
            amsterdam_time: Some(100),
            ..Default::default()
        };
        assert_eq!(
            config.get_fork_blob_schedule(100),
            Some(default_bpo2_schedule())
        );

        let pinned = ForkBlobSchedule {
            target: 16,
            max: 24,
            base_fee_update_fraction: 13353910,
        };
        config.blob_schedule.amsterdam = Some(pinned);
        assert_eq!(config.get_fork_blob_schedule(100), Some(pinned));
    }

    #[test]
    fn bpo3_after_amsterdam_replaces_its_schedule() {
        // tests@v21.0.2 schedules BPO3 after Amsterdam (`AmsterdamBPOIncrease`), with
        // the Amsterdam entry pinned to the BPO2 values. BPO3 must take over from its
        // activation on, including when both activate at the same timestamp.
        let bpo3 = ForkBlobSchedule {
            target: 21,
            max: 32,
            base_fee_update_fraction: 17527006,
        };
        let mut config = ChainConfig {
            osaka_time: Some(0),
            bpo1_time: Some(0),
            bpo2_time: Some(0),
            amsterdam_time: Some(0),
            bpo3_time: Some(15_000),
            ..Default::default()
        };
        config.blob_schedule.amsterdam = Some(default_bpo2_schedule());
        config.blob_schedule.bpo3 = Some(bpo3);

        assert_eq!(
            config.get_fork_blob_schedule(14_999),
            Some(default_bpo2_schedule())
        );
        assert_eq!(config.get_fork_blob_schedule(15_000), Some(bpo3));

        config.bpo3_time = Some(0);
        assert_eq!(config.get_fork_blob_schedule(0), Some(bpo3));
    }
}
