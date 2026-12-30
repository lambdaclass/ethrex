#![forbid(unsafe_code)]

use bytes::Bytes;
use ethrex_common::{Address, U256, types::ChainConfig};

use crate::error::ForkError;

/// Arachnid's Deterministic Deployment Proxy (`0x4e59b44847b379578588920cA78FbF26c0B4956C`).
pub const CREATE2_DEPLOYER_ADDRESS: [u8; 20] = [
    0x4e, 0x59, 0xb4, 0x48, 0x47, 0xb3, 0x79, 0x57, 0x85, 0x88, 0x92, 0x0c, 0xa7, 0x8f, 0xbf, 0x26,
    0xc0, 0xb4, 0x95, 0x6c,
];

pub const CREATE2_DEPLOYER_BYTECODE: &[u8] = &[
    0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xe0, 0x36, 0x01, 0x60, 0x00, 0x81, 0x60, 0x20, 0x82, 0x37, 0x80, 0x35, 0x82, 0x82, 0x34, 0xf5,
    0x80, 0x15, 0x15, 0x60, 0x39, 0x57, 0x81, 0x82, 0xfd, 0x5b, 0x80, 0x82, 0x52, 0x50, 0x50, 0x50,
    0x60, 0x14, 0x60, 0x0c, 0xf3,
];

/// Multicall3 (`0xcA11bde05977b3631167028862bE2a173976CA11`), pre-deployed in Genesis mode so
/// Viem, Wagmi, and Foundry scripts work out of the box.
pub const MULTICALL3_ADDRESS: [u8; 20] = [
    0xca, 0x11, 0xbd, 0xe0, 0x59, 0x77, 0xb3, 0x63, 0x11, 0x67, 0x02, 0x88, 0x62, 0xbe, 0x2a, 0x17,
    0x39, 0x76, 0xca, 0x11,
];

pub const MULTICALL3_BYTECODE: &[u8] = include_bytes!("multicall3.bytecode");

/// EIP-4788 Beacon Block Root Contract (`0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02`).
pub const BEACON_ROOTS_ADDRESS: [u8; 20] = [
    0x00, 0x0f, 0x3d, 0xf6, 0xd7, 0x32, 0x80, 0x7e, 0xf1, 0x31, 0x9f, 0xb7, 0xb8, 0xbb, 0x85, 0x22,
    0xd0, 0xbe, 0xac, 0x02,
];

pub const BEACON_ROOTS_BYTECODE: &[u8] = &[
    0x33, 0x73, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0x14, 0x60, 0x4d, 0x57, 0x60, 0x20, 0x36, 0x14, 0x60, 0x24,
    0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x5f, 0x35, 0x80, 0x15, 0x60, 0x49, 0x57, 0x62, 0x00, 0x1f, 0xff,
    0x81, 0x06, 0x90, 0x81, 0x54, 0x14, 0x60, 0x3c, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x62, 0x00, 0x1f,
    0xff, 0x01, 0x54, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3, 0x5b, 0x5f, 0x5f, 0xfd, 0x5b, 0x62, 0x00,
    0x1f, 0xff, 0x42, 0x06, 0x42, 0x81, 0x55, 0x5f, 0x35, 0x90, 0x62, 0x00, 0x1f, 0xff, 0x01, 0x55,
    0x00,
];

/// EIP-2935 Historical Block Hash Contract (`0x0000F90827F1C53a10cb7A02335B175320002935`).
pub const HISTORY_STORAGE_ADDRESS: [u8; 20] = [
    0x00, 0x00, 0xf9, 0x08, 0x27, 0xf1, 0xc5, 0x3a, 0x10, 0xcb, 0x7a, 0x02, 0x33, 0x5b, 0x17, 0x53,
    0x20, 0x00, 0x29, 0x35,
];

pub const HISTORY_STORAGE_BYTECODE: &[u8] = &[
    0x33, 0x73, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0x14, 0x60, 0x46, 0x57, 0x60, 0x20, 0x36, 0x03, 0x60, 0x42,
    0x57, 0x5f, 0x35, 0x60, 0x01, 0x43, 0x03, 0x81, 0x11, 0x60, 0x42, 0x57, 0x61, 0x1f, 0xff, 0x81,
    0x43, 0x03, 0x11, 0x60, 0x42, 0x57, 0x61, 0x1f, 0xff, 0x90, 0x06, 0x54, 0x5f, 0x52, 0x60, 0x20,
    0x5f, 0xf3, 0x5b, 0x5f, 0x5f, 0xfd, 0x5b, 0x5f, 0x35, 0x61, 0x1f, 0xff, 0x60, 0x01, 0x43, 0x03,
    0x06, 0x55, 0x00,
];

/// Standard pre-deployed contracts installed in Genesis devnet mode (plus active system contracts).
pub fn genesis_predeploys(chain_config: &ChainConfig, timestamp: u64) -> Vec<(Address, Bytes)> {
    let mut out = vec![
        (
            Address::from(CREATE2_DEPLOYER_ADDRESS),
            Bytes::from_static(CREATE2_DEPLOYER_BYTECODE),
        ),
        (
            Address::from(MULTICALL3_ADDRESS),
            Bytes::from_static(MULTICALL3_BYTECODE),
        ),
    ];
    if chain_config.is_cancun_activated(timestamp) {
        out.push((
            Address::from(BEACON_ROOTS_ADDRESS),
            Bytes::from_static(BEACON_ROOTS_BYTECODE),
        ));
    }
    if chain_config.is_prague_activated(timestamp) {
        out.push((
            Address::from(HISTORY_STORAGE_ADDRESS),
            Bytes::from_static(HISTORY_STORAGE_BYTECODE),
        ));
    }
    out
}

/// Build a [`ChainConfig`] activated at timestamp 0 for the requested hardfork name.
pub fn chain_config_for_hardfork(chain_id: u64, hardfork: &str) -> Result<ChainConfig, ForkError> {
    let mut cfg = ChainConfig {
        chain_id,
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
        terminal_total_difficulty_passed: true,
        ..Default::default()
    };

    match hardfork.to_ascii_lowercase().as_str() {
        "london" => {
            cfg.merge_netsplit_block = None;
            cfg.terminal_total_difficulty = None;
            cfg.terminal_total_difficulty_passed = false;
        }
        "paris" | "merge" => {}
        "shanghai" => {
            cfg.shanghai_time = Some(0);
        }
        "cancun" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
        }
        "prague" | "pectra" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
            cfg.prague_time = Some(0);
        }
        "osaka" | "fusaka" | "latest" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
            cfg.prague_time = Some(0);
            cfg.osaka_time = Some(0);
        }
        "amsterdam" | "glamsterdam" => {
            cfg.shanghai_time = Some(0);
            cfg.cancun_time = Some(0);
            cfg.prague_time = Some(0);
            cfg.osaka_time = Some(0);
            cfg.amsterdam_time = Some(0);
        }
        other => {
            return Err(ForkError::InvalidParams(format!(
                "unsupported hardfork '{other}'; expected one of: london, paris, shanghai, cancun, prague, osaka, amsterdam, latest"
            )));
        }
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_crypto::keccak::keccak_hash;

    #[test]
    fn canonical_predeploy_bytecodes_match_pinned_keccak256_digests() {
        // Arachnid deterministic CREATE2 proxy
        assert_eq!(CREATE2_DEPLOYER_BYTECODE.len(), 69);
        assert_eq!(
            hex::encode(keccak_hash(CREATE2_DEPLOYER_BYTECODE)),
            "2fa86add0aed31f33a762c9d88e807c475bd51d0f52bd0955754b2608f7e4989"
        );
        // EIP-4788 Beacon Roots contract
        assert_eq!(BEACON_ROOTS_BYTECODE.len(), 97);
        assert_eq!(
            hex::encode(keccak_hash(BEACON_ROOTS_BYTECODE)),
            "f57acd40259872606d76197ef052f3d35588dadf919ee1f0e3cb9b62d3f4b02c"
        );
        // EIP-2935 History Storage contract
        assert_eq!(HISTORY_STORAGE_BYTECODE.len(), 83);
        assert_eq!(
            hex::encode(keccak_hash(HISTORY_STORAGE_BYTECODE)),
            "6e49e66782037c0555897870e29fa5e552daf4719552131a0abce779daec0a5d"
        );
        // Solc-compiled Multicall3 runtime bytecode
        assert_eq!(MULTICALL3_BYTECODE.len(), 3817);
        assert_eq!(
            hex::encode(keccak_hash(MULTICALL3_BYTECODE)),
            "af9e5e39fb3731791a2f047dccfecb9ae0cabadd4ec31b187430e546573f5e09"
        );
    }
}
