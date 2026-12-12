use ethrex_common::{H160, types::ChainConfig};
use lazy_static::lazy_static;
use serde::Deserialize;
use std::str::FromStr;

// Chain config for different forks as defined on https://ethereum.github.io/execution-spec-tests/v3.0.0/consuming_tests/common_types/#fork
lazy_static! {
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
        terminal_total_difficulty: Some(0),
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

    /// `Bogota` is the pseudo-fork the EIP-8141 fixtures are labelled with:
    /// Amsterdam plus frame transactions. EELS prototypes the EIP inside its
    /// Amsterdam module and fills with `--fork Bogota`; ethrex gates frame
    /// transactions on Hegota, which is the same fork under its ethrex name.
    pub static ref BOGOTA_CONFIG: ChainConfig = ChainConfig {
        hegota_time: Some(0),
        ..*AMSTERDAM_CONFIG
    };

    /// Amsterdam at genesis, Bogota (ethrex's Hegota) at timestamp 15000.
    pub static ref AMSTERDAM_TO_BOGOTA_AT_15K_CONFIG: ChainConfig = ChainConfig {
        hegota_time: Some(0x3a98),
        ..*AMSTERDAM_CONFIG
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

    // The test-only BPO forks after Bogota (`BogotaBPOIncrease` and `BogotaBPODecrease`)
    // take the same BPO3 slot, on top of Bogota. Their blob parameters come from the
    // fixture's `blobSchedule`.
    pub static ref BOGOTA_TO_BPO_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0x3a98),
        ..*BOGOTA_CONFIG
    };

    pub static ref BOGOTA_BPO_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0),
        ..*BOGOTA_CONFIG
    };

}

/// Most of the fork variants are just for parsing the tests
/// It's important for the pre-merge forks to be before Paris because we make a comparison for executing post-merge forks only.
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
    /// EELS's pseudo-fork for EIP-8141 fixtures: Amsterdam + frame transactions.
    /// Named `Hegota` inside ethrex.
    #[serde(alias = "Hegota")]
    Bogota,
    #[serde(alias = "AmsterdamToHegotaAtTime15k")]
    AmsterdamToBogotaAtTime15k,
    BogotaToBPOIncreaseAtTime15k,
    BogotaToBPODecreaseAtTime15k,
    BogotaBPOIncrease,
    BogotaBPODecrease,
}

impl Fork {
    pub fn chain_config(&self) -> &ChainConfig {
        match self {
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
            Fork::Bogota => &BOGOTA_CONFIG,
            Fork::AmsterdamToBogotaAtTime15k => &AMSTERDAM_TO_BOGOTA_AT_15K_CONFIG,
            Fork::BogotaToBPOIncreaseAtTime15k | Fork::BogotaToBPODecreaseAtTime15k => {
                &BOGOTA_TO_BPO_AT_15K_CONFIG
            }
            Fork::BogotaBPOIncrease | Fork::BogotaBPODecrease => &BOGOTA_BPO_CONFIG,
            _ => {
                panic!("Ethrex doesn't support pre-Merge forks: {self:?}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BlobSchedule;

    /// The chain config a fixture network resolves to, with the blob schedule a
    /// Bogota BPO fixture carries, as `TestUnit::get_genesis` assembles it.
    fn chain_config_with_bogota_bpo_schedule(network: &str) -> ChainConfig {
        let fork: Fork = serde_json::from_value(serde_json::json!(network)).expect("known network");
        let schedule: BlobSchedule = serde_json::from_value(serde_json::json!({
            "Amsterdam": {"target": "0x0e", "max": "0x15", "baseFeeUpdateFraction": "0xb24b3f"},
            "Bogota": {"target": "0x0e", "max": "0x15", "baseFeeUpdateFraction": "0xb24b3f"},
            "BogotaBPODecrease": {"target": "0x09", "max": "0x0e", "baseFeeUpdateFraction": "0x729e16"},
        }))
        .expect("valid blob schedule");
        let mut config = *fork.chain_config();
        config.blob_schedule = schedule.into();
        config
    }

    #[test]
    fn bpo_fork_after_bogota_runs_on_hegota_from_genesis() {
        let config = chain_config_with_bogota_bpo_schedule("BogotaBPODecrease");
        assert_eq!(config.hegota_time, Some(0));
        assert_eq!(config.bpo3_time, Some(0));
        assert_eq!(config.get_fork(0), ethrex_common::types::Fork::Hegota);
        assert_eq!(config.get_fork_blob_schedule(0).map(|s| s.max), Some(14));
    }

    #[test]
    fn bpo_transition_after_bogota_keeps_hegota_active() {
        let config = chain_config_with_bogota_bpo_schedule("BogotaToBPODecreaseAtTime15k");
        assert_eq!(config.hegota_time, Some(0));
        assert_eq!(config.bpo3_time, Some(15_000));
        assert_eq!(config.get_fork(0), ethrex_common::types::Fork::Hegota);
        assert_eq!(config.get_fork(15_000), ethrex_common::types::Fork::Hegota);
        assert_eq!(
            config.get_fork_blob_schedule(14_999).map(|s| s.max),
            Some(21)
        );
        assert_eq!(
            config.get_fork_blob_schedule(15_000).map(|s| s.max),
            Some(14)
        );
    }
}
