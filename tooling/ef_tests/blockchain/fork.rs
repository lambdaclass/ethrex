use ethrex_common::{H160, U256, types::ChainConfig};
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

    // The fixtures' `Heze` is ethrex's Hegota.
    pub static ref AMSTERDAM_TO_HEZE_AT_15K_CONFIG: ChainConfig = ChainConfig {
        hegota_time: Some(0x3a98),
        ..*AMSTERDAM_CONFIG
    };

    pub static ref HEZE_CONFIG: ChainConfig = ChainConfig {
        hegota_time: Some(0),
        ..*AMSTERDAM_CONFIG
    };

    // The test-only BPO forks after Heze take the BPO3 slot too, as those after Amsterdam.
    pub static ref HEZE_TO_BPO_AT_15K_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0x3a98),
        ..*HEZE_CONFIG
    };

    pub static ref HEZE_BPO_CONFIG: ChainConfig = ChainConfig {
        bpo3_time: Some(0),
        ..*HEZE_CONFIG
    };
}

/// Most of the fork variants are just for parsing the tests
/// It's important for the pre-merge forks to be before Paris because we make a comparison for executing post-merge forks only.
/// Likewise, the networks that start at Amsterdam or later are the ones from `Amsterdam` on: all their blocks have an access list.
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
    AmsterdamToHezeAtTime15k,
    Heze,
    HezeToBPOIncreaseAtTime15k,
    HezeToBPODecreaseAtTime15k,
    HezeBPOIncrease,
    HezeBPODecrease,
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
            Fork::AmsterdamToHezeAtTime15k => &AMSTERDAM_TO_HEZE_AT_15K_CONFIG,
            Fork::Heze => &HEZE_CONFIG,
            Fork::HezeToBPOIncreaseAtTime15k | Fork::HezeToBPODecreaseAtTime15k => {
                &HEZE_TO_BPO_AT_15K_CONFIG
            }
            Fork::HezeBPOIncrease | Fork::HezeBPODecrease => &HEZE_BPO_CONFIG,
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
    use ethrex_common::types::Fork as CoreFork;

    fn blobs(max: &str) -> serde_json::Value {
        serde_json::json!({"target": "0x01", "max": max, "baseFeeUpdateFraction": "0x01"})
    }

    /// The rules and the blob maximum at `timestamp` of the chain a fixture of `network`
    /// runs on, with the blob schedule such a fixture carries but for `Heze`, whose entry has
    /// the values of `Amsterdam` in the fixtures: with others, the result shows which is read.
    fn rules_and_max_blobs(network: &str, timestamp: u64) -> (CoreFork, u32) {
        let fork: Fork = serde_json::from_value(network.into()).expect("a known network");
        assert!(fork >= Fork::Amsterdam, "{network} has access lists");
        let mut schedule = serde_json::json!({
            "BPO2": blobs("0x15"), "Amsterdam": blobs("0x15"), "Heze": blobs("0x18"),
        });
        if network.contains("BPOIncrease") {
            schedule["HezeBPOIncrease"] = blobs("0x20");
        } else if network.contains("BPODecrease") {
            schedule["HezeBPODecrease"] = blobs("0x0e");
        }
        let schedule: BlobSchedule = serde_json::from_value(schedule).expect("a blob schedule");
        let config = ChainConfig {
            blob_schedule: schedule.into(),
            ..*fork.chain_config()
        };
        let blobs = config.get_fork_blob_schedule(timestamp).expect("has blobs");
        (config.fork(timestamp), blobs.max)
    }

    #[test]
    fn heze_networks_run_hegota_rules_with_their_blob_schedule() {
        for (network, before, from_15k) in [
            ("Heze", (CoreFork::Hegota, 24), (CoreFork::Hegota, 24)),
            (
                "AmsterdamToHezeAtTime15k",
                (CoreFork::Amsterdam, 21),
                (CoreFork::Hegota, 24),
            ),
            (
                "HezeBPOIncrease",
                (CoreFork::Hegota, 32),
                (CoreFork::Hegota, 32),
            ),
            (
                "HezeBPODecrease",
                (CoreFork::Hegota, 14),
                (CoreFork::Hegota, 14),
            ),
            (
                "HezeToBPOIncreaseAtTime15k",
                (CoreFork::Hegota, 24),
                (CoreFork::Hegota, 32),
            ),
            (
                "HezeToBPODecreaseAtTime15k",
                (CoreFork::Hegota, 24),
                (CoreFork::Hegota, 14),
            ),
        ] {
            assert_eq!(rules_and_max_blobs(network, 0), before, "{network}");
            assert_eq!(rules_and_max_blobs(network, 14_999), before, "{network}");
            assert_eq!(rules_and_max_blobs(network, 15_000), from_15k, "{network}");
        }
    }
}
