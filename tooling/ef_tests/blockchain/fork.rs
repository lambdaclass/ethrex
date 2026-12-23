use ethrex_common::{H160, U256, types::ChainConfig};
use lazy_static::lazy_static;
use serde::Deserialize;
use std::str::FromStr;

// Chain config for different forks as defined on https://ethereum.github.io/execution-spec-tests/v3.0.0/consuming_tests/common_types/#fork
lazy_static! {
    // The forks before the Merge, each on from genesis. None has a terminal total difficulty,
    // so every block of theirs is a proof-of-work block.
    pub static ref FRONTIER_CONFIG: ChainConfig = ChainConfig {
        chain_id: 1_u64,
        ..Default::default()
    };
    pub static ref HOMESTEAD_CONFIG: ChainConfig = ChainConfig {
        homestead_block: Some(0),
        ..*FRONTIER_CONFIG
    };
    pub static ref EIP150_CONFIG: ChainConfig = ChainConfig {
        eip150_block: Some(0),
        ..*HOMESTEAD_CONFIG
    };
    pub static ref EIP158_CONFIG: ChainConfig = ChainConfig {
        eip155_block: Some(0),
        eip158_block: Some(0),
        ..*EIP150_CONFIG
    };
    pub static ref BYZANTIUM_CONFIG: ChainConfig = ChainConfig {
        byzantium_block: Some(0),
        ..*EIP158_CONFIG
    };
    pub static ref CONSTANTINOPLE_CONFIG: ChainConfig = ChainConfig {
        constantinople_block: Some(0),
        ..*BYZANTIUM_CONFIG
    };
    pub static ref CONSTANTINOPLE_FIX_CONFIG: ChainConfig = ChainConfig {
        petersburg_block: Some(0),
        ..*CONSTANTINOPLE_CONFIG
    };
    pub static ref ISTANBUL_CONFIG: ChainConfig = ChainConfig {
        istanbul_block: Some(0),
        ..*CONSTANTINOPLE_FIX_CONFIG
    };
    pub static ref BERLIN_CONFIG: ChainConfig = ChainConfig {
        muir_glacier_block: Some(0),
        berlin_block: Some(0),
        ..*ISTANBUL_CONFIG
    };
    pub static ref LONDON_CONFIG: ChainConfig = ChainConfig {
        london_block: Some(0),
        ..*BERLIN_CONFIG
    };
    pub static ref FRONTIER_TO_HOMESTEAD_AT_5_CONFIG: ChainConfig = ChainConfig {
        homestead_block: Some(5),
        ..*FRONTIER_CONFIG
    };
    pub static ref HOMESTEAD_TO_DAO_AT_5_CONFIG: ChainConfig = ChainConfig {
        dao_fork_block: Some(5),
        dao_fork_support: true,
        ..*HOMESTEAD_CONFIG
    };
    pub static ref HOMESTEAD_TO_EIP150_AT_5_CONFIG: ChainConfig = ChainConfig {
        eip150_block: Some(5),
        ..*HOMESTEAD_CONFIG
    };
    pub static ref EIP158_TO_BYZANTIUM_AT_5_CONFIG: ChainConfig = ChainConfig {
        byzantium_block: Some(5),
        ..*EIP158_CONFIG
    };
    pub static ref BYZANTIUM_TO_CONSTANTINOPLE_FIX_AT_5_CONFIG: ChainConfig = ChainConfig {
        constantinople_block: Some(5),
        petersburg_block: Some(5),
        ..*BYZANTIUM_CONFIG
    };
    pub static ref BERLIN_TO_LONDON_AT_5_CONFIG: ChainConfig = ChainConfig {
        london_block: Some(5),
        ..*BERLIN_CONFIG
    };
    pub static ref ARROW_GLACIER_TO_PARIS_AT_DIFF_C0000_CONFIG: ChainConfig = ChainConfig {
        arrow_glacier_block: Some(0),
        terminal_total_difficulty: Some(U256::from(0xC0000)),
        ..*LONDON_CONFIG
    };
    pub static ref MERGE_CONFIG: ChainConfig = ChainConfig {
        chain_id: 1_u64,
        homestead_block: Some(0),
        dao_fork_block: Some(0),
        dao_fork_support: true,
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        muir_glacier_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        arrow_glacier_block: Some(0),
        gray_glacier_block: Some(0),
        merge_netsplit_block: Some(0),
        terminal_total_difficulty: Some(U256::zero()),
        ..Default::default()
    };
    pub static ref MERGE_TO_SHANGHAI_AT_15K_CONFIG: ChainConfig = ChainConfig {
        shanghai_time: Some(0x3a98),
        ..*MERGE_CONFIG
    };
    pub static ref SHANGHAI_CONFIG: ChainConfig = ChainConfig {
        shanghai_time: Some(0),
        ..*MERGE_CONFIG
    };
    pub static ref SHANGHAI_TO_CANCUN_AT_15K_CONFIG: ChainConfig = ChainConfig {
        cancun_time: Some(0x3a98),
        ..*SHANGHAI_CONFIG
    };
    pub static ref CANCUN_CONFIG: ChainConfig = ChainConfig {
        cancun_time: Some(0),
        ..*SHANGHAI_CONFIG
    };
    pub static ref CANCUN_TO_PRAGUE_AT_15K_CONFIG: ChainConfig = ChainConfig {
        prague_time: Some(0x3a98),
        // Mainnet address
        deposit_contract_address: H160::from_str("0x00000000219ab540356cbb839cbe05303d7705fa")
            .unwrap(),
        ..*CANCUN_CONFIG
    };
    pub static ref PRAGUE_CONFIG: ChainConfig = ChainConfig {
        prague_time: Some(0),
        ..*CANCUN_TO_PRAGUE_AT_15K_CONFIG
    };

    pub static ref PRAGUE_TO_OSAKA_AT_15K_CONFIG: ChainConfig = ChainConfig {
        osaka_time: Some(0x3a98),
        ..*PRAGUE_CONFIG

    };

    pub static ref OSAKA_CONFIG: ChainConfig = ChainConfig {
        osaka_time: Some(0),
        ..*PRAGUE_CONFIG
    };

    pub static ref OSAKA_TO_BPO1_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo1_time: Some(0x3a98),
        ..*OSAKA_CONFIG
    };

    pub static ref BPO1_TO_BPO2_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo1_time: Some(0),
        bpo2_time: Some(0x3a98),
        ..*OSAKA_CONFIG
    };

    pub static ref BPO2_TO_BPO3_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo2_time: Some(0),
        bpo3_time: Some(0x3a98),
        ..*OSAKA_CONFIG
    };
    pub static ref BPO3_TO_BPO4_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0),
        bpo4_time: Some(0x3a98),
        ..*OSAKA_CONFIG
    };
    pub static ref BPO4_TO_BPO5_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo4_time: Some(0),
        bpo5_time: Some(0x3a98),
        ..*OSAKA_CONFIG
    };

    pub static ref BPO1_CONFIG: ChainConfig = ChainConfig {
        bpo1_time: Some(0),
        ..*OSAKA_CONFIG
    };

    pub static ref BPO2_CONFIG: ChainConfig = ChainConfig {
        bpo1_time: Some(0),
        bpo2_time: Some(0),
        ..*OSAKA_CONFIG
    };

    pub static ref BPO2_TO_AMSTERDAM_AT_15K_CONFIG: ChainConfig = ChainConfig {
        amsterdam_time: Some(0x3a98),
        ..*BPO2_CONFIG
    };

    pub static ref AMSTERDAM_CONFIG: ChainConfig = ChainConfig {
        amsterdam_time: Some(0),
        ..*BPO2_TO_AMSTERDAM_AT_15K_CONFIG
    };

    // The test-only BPO forks after Amsterdam (`AmsterdamBPOIncrease` and
    // `AmsterdamBPODecrease`, tests@v21.0.2) take the next free BPO slot, BPO3.
    // Their blob parameters come from the fixture's `blobSchedule`.
    pub static ref AMSTERDAM_TO_BPO_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0x3a98),
        ..*AMSTERDAM_CONFIG
    };

    pub static ref AMSTERDAM_BPO_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0),
        ..*AMSTERDAM_CONFIG
    };

}

/// The forks a fixture can run on. Those before the Merge come first, as code that treats
/// proof-of-work chains apart compares against [`Fork::Merge`].
#[derive(Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fork {
    Constantinople,
    #[serde(alias = "TangerineWhistle")]
    EIP150,
    #[serde(alias = "SpuriousDragon")]
    EIP158,
    EIP158ToByzantiumAt5,
    ArrowGlacierToParisAtDiffC0000,
    BerlinToLondonAt5,
    ByzantiumToConstantinopleFixAt5,
    FrontierToHomesteadAt5,
    HomesteadToDaoAt5,
    HomesteadToEIP150At5,
    Frontier,
    Homestead,
    ConstantinopleFix,
    Istanbul,
    Byzantium,
    London,
    Berlin,
    #[serde(alias = "Paris")]
    Merge,
    #[serde(alias = "ParisToShanghaiAtTime15k")]
    MergeToShanghaiAtTime15k,
    Shanghai,
    ShanghaiToCancunAtTime15k,
    Cancun,
    CancunToPragueAtTime15k,
    Prague,
    PragueToOsakaAtTime15k,
    Osaka,
    OsakaToBPO1AtTime15k,
    BPO1,
    BPO1ToBPO2AtTime15k,
    BPO2,
    BPO2ToBPO3AtTime15k,
    BPO3ToBPO4AtTime15k,
    BPO4ToBPO5AtTime15k,
    BPO2ToAmsterdamAtTime15k,
    Amsterdam,
    AmsterdamToBPOIncreaseAtTime15k,
    AmsterdamToBPODecreaseAtTime15k,
    AmsterdamBPOIncrease,
    AmsterdamBPODecrease,
}

impl Fork {
    pub fn chain_config(&self) -> &ChainConfig {
        match self {
            Fork::Frontier => &FRONTIER_CONFIG,
            Fork::FrontierToHomesteadAt5 => &FRONTIER_TO_HOMESTEAD_AT_5_CONFIG,
            Fork::Homestead => &HOMESTEAD_CONFIG,
            Fork::HomesteadToDaoAt5 => &HOMESTEAD_TO_DAO_AT_5_CONFIG,
            Fork::HomesteadToEIP150At5 => &HOMESTEAD_TO_EIP150_AT_5_CONFIG,
            Fork::EIP150 => &EIP150_CONFIG,
            Fork::EIP158 => &EIP158_CONFIG,
            Fork::EIP158ToByzantiumAt5 => &EIP158_TO_BYZANTIUM_AT_5_CONFIG,
            Fork::Byzantium => &BYZANTIUM_CONFIG,
            Fork::ByzantiumToConstantinopleFixAt5 => &BYZANTIUM_TO_CONSTANTINOPLE_FIX_AT_5_CONFIG,
            Fork::Constantinople => &CONSTANTINOPLE_CONFIG,
            Fork::ConstantinopleFix => &CONSTANTINOPLE_FIX_CONFIG,
            Fork::Istanbul => &ISTANBUL_CONFIG,
            Fork::Berlin => &BERLIN_CONFIG,
            Fork::BerlinToLondonAt5 => &BERLIN_TO_LONDON_AT_5_CONFIG,
            Fork::London => &LONDON_CONFIG,
            Fork::ArrowGlacierToParisAtDiffC0000 => &ARROW_GLACIER_TO_PARIS_AT_DIFF_C0000_CONFIG,
            Fork::Merge => &MERGE_CONFIG,
            Fork::MergeToShanghaiAtTime15k => &MERGE_TO_SHANGHAI_AT_15K_CONFIG,
            Fork::Shanghai => &SHANGHAI_CONFIG,
            Fork::ShanghaiToCancunAtTime15k => &SHANGHAI_TO_CANCUN_AT_15K_CONFIG,
            Fork::Cancun => &CANCUN_CONFIG,
            Fork::CancunToPragueAtTime15k => &CANCUN_TO_PRAGUE_AT_15K_CONFIG,
            Fork::Prague => &PRAGUE_CONFIG,
            Fork::PragueToOsakaAtTime15k => &PRAGUE_TO_OSAKA_AT_15K_CONFIG,
            Fork::Osaka => &OSAKA_CONFIG,
            Fork::OsakaToBPO1AtTime15k => &OSAKA_TO_BPO1_AT_15K_CONFIG,
            Fork::BPO1 => &BPO1_CONFIG,
            Fork::BPO1ToBPO2AtTime15k => &BPO1_TO_BPO2_AT_15K_CONFIG,
            Fork::BPO2 => &BPO2_CONFIG,
            Fork::BPO2ToBPO3AtTime15k => &BPO2_TO_BPO3_AT_15K_CONFIG,
            Fork::BPO3ToBPO4AtTime15k => &BPO3_TO_BPO4_AT_15K_CONFIG,
            Fork::BPO4ToBPO5AtTime15k => &BPO4_TO_BPO5_AT_15K_CONFIG,
            Fork::BPO2ToAmsterdamAtTime15k => &BPO2_TO_AMSTERDAM_AT_15K_CONFIG,
            Fork::Amsterdam => &AMSTERDAM_CONFIG,
            Fork::AmsterdamToBPOIncreaseAtTime15k | Fork::AmsterdamToBPODecreaseAtTime15k => {
                &AMSTERDAM_TO_BPO_AT_15K_CONFIG
            }
            Fork::AmsterdamBPOIncrease | Fork::AmsterdamBPODecrease => &AMSTERDAM_BPO_CONFIG,
        }
    }
}
