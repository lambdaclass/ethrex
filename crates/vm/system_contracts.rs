use ethrex_common::{H160, types::Fork, types::Fork::*};

pub use ethrex_common::constants::SYSTEM_ADDRESS;

pub struct SystemContract {
    pub address: H160,
    pub name: &'static str,
    pub active_since_fork: Fork,
}

/// The deposit contract (EIP-6110). Each chain sets its own address in
/// `ChainConfig::deposit_contract_address`; this constant holds mainnet's.
pub const DEPOSIT_CONTRACT_ADDRESS: SystemContract = SystemContract {
    address: ethrex_common::constants::MAINNET_DEPOSIT_CONTRACT_ADDRESS,
    name: "DEPOSIT_CONTRACT_ADDRESS",
    active_since_fork: Prague,
};

/// The beacon block root contract, deployed with Cancun (EIP-4788).
pub const BEACON_ROOTS_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x0F, 0x3D, 0xF6, 0xD7, 0x32, 0x80, 0x7E, 0xF1, 0x31, 0x9F, 0xB7, 0xB8, 0xBB, 0x85,
        0x22, 0xD0, 0xBE, 0xAC, 0x02,
    ]),
    name: "BEACON_ROOTS_ADDRESS",
    active_since_fork: Cancun,
};

pub const HISTORY_STORAGE_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0xF9, 0x08, 0x27, 0xF1, 0xC5, 0x3A, 0x10, 0xCB, 0x7A, 0x02, 0x33, 0x5B, 0x17,
        0x53, 0x20, 0x00, 0x29, 0x35,
    ]),
    name: "HISTORY_STORAGE_ADDRESS",
    active_since_fork: Prague,
};

pub const WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0x09, 0x61, 0xEF, 0x48, 0x0E, 0xB5, 0x5E, 0x80, 0xD1, 0x9A, 0xD8, 0x35, 0x79,
        0xA6, 0x4C, 0x00, 0x70, 0x02,
    ]),
    name: "WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Prague,
};

pub const CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0xBB, 0xDD, 0xC7, 0xCE, 0x48, 0x86, 0x42, 0xFB, 0x57, 0x9F, 0x8B, 0x00, 0xF3,
        0xA5, 0x90, 0x00, 0x72, 0x51,
    ]),
    name: "CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Prague,
};

// EIP-8282 builder deposit predeploy — Nick's-method address
// (0x0000BFF46984E3725691FA540A8C7589300D8282).
pub const BUILDER_DEPOSIT_CONTRACT_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0xBF, 0xF4, 0x69, 0x84, 0xE3, 0x72, 0x56, 0x91, 0xFA, 0x54, 0x0A, 0x8C, 0x75,
        0x89, 0x30, 0x0D, 0x82, 0x82,
    ]),
    name: "BUILDER_DEPOSIT_CONTRACT_ADDRESS",
    active_since_fork: Amsterdam,
};

// EIP-8282 builder exit predeploy — Nick's-method address
// (0x000064D678505AD48F8CCB093BC65613800E8282).
pub const BUILDER_EXIT_CONTRACT_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0x64, 0xD6, 0x78, 0x50, 0x5A, 0xD4, 0x8F, 0x8C, 0xCB, 0x09, 0x3B, 0xC6, 0x56,
        0x13, 0x80, 0x0E, 0x82, 0x82,
    ]),
    name: "BUILDER_EXIT_CONTRACT_ADDRESS",
    active_since_fork: Amsterdam,
};

// EIP-8483 post-quantum registration request predeploys, at the addresses at
// which the EIP-7997 factory deploys their initialization code with the salts
// the EIP sets (79058036 for validators, 58387999 for builders).
pub const VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x49, 0x71, 0x2D, 0x0F, 0x0E, 0xB4, 0x92, 0x56, 0xE4, 0x52, 0x99, 0xF9, 0xB5, 0x0F, 0x1D,
        0xF6, 0x08, 0x0A, 0x84, 0x83,
    ]),
    name: "VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Hegota,
};

pub const BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x63, 0x14, 0xE4, 0x99, 0x44, 0x50, 0x33, 0xFC, 0x9C, 0xD5, 0xFA, 0xCD, 0xDE, 0x35, 0x27,
        0x5E, 0x55, 0x0B, 0x84, 0x83,
    ]),
    name: "BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Hegota,
};

pub const SYSTEM_CONTRACTS: [SystemContract; 9] = [
    BEACON_ROOTS_ADDRESS,
    HISTORY_STORAGE_ADDRESS,
    DEPOSIT_CONTRACT_ADDRESS,
    WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    BUILDER_DEPOSIT_CONTRACT_ADDRESS,
    BUILDER_EXIT_CONTRACT_ADDRESS,
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
];

pub fn system_contracts_for_fork(fork: Fork) -> impl Iterator<Item = SystemContract> {
    SYSTEM_CONTRACTS
        .into_iter()
        .filter(move |system_contract| system_contract.active_since_fork <= fork)
}

pub const PRAGUE_SYSTEM_CONTRACTS: [SystemContract; 2] = [
    WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
];

// EIP-8282 request predeploys (builder deposit/exit). Active from Amsterdam.
// Empty code at these addresses on an Amsterdam+ block invalidates the block,
// mirroring the PRAGUE_SYSTEM_CONTRACTS empty-code-failure rule.
pub const AMSTERDAM_REQUEST_PREDEPLOYS: [SystemContract; 2] = [
    BUILDER_DEPOSIT_CONTRACT_ADDRESS,
    BUILDER_EXIT_CONTRACT_ADDRESS,
];

// EIP-8483 request predeploys, active from Hegota, under the same rule: empty
// code at either address on a Hegota+ block invalidates the block.
pub const HEGOTA_REQUEST_PREDEPLOYS: [SystemContract; 2] = [
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
];

/// EIP-8483's standalone leanXMSS verifier, which both registration predeploys
/// `STATICCALL` to check a registration's proof of possession. It is the
/// EIP-7997 factory's address for the verifier's initialization code with salt
/// 8465200. The execution layer makes no system call to it, so it is not a
/// system contract: missing code there does not invalidate a block, it makes
/// every registration revert.
pub const LEANXMSS_VERIFIER_ADDRESS: H160 = H160([
    0xF6, 0xCC, 0x80, 0x90, 0x47, 0x68, 0x9A, 0x1A, 0xDF, 0x3C, 0xEE, 0x4F, 0x53, 0xD6, 0xF1, 0xAA,
    0x98, 0x0C, 0x84, 0x83,
]);

/// The EIP-8141 expiry verifier. No fork activates EIP-8141, so no block installs it and
/// it is not in `SYSTEM_CONTRACTS`.
pub const EXPIRY_VERIFIER_PREDEPLOY: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x81, 0x41,
    ]),
    name: "EXPIRY_VERIFIER_PREDEPLOY",
    active_since_fork: Hegota,
};

/// Canonical runtime bytecode of the EIP-8141 expiry verifier: reverts unless
/// calldata is exactly 8 bytes and the 8-byte BE deadline is >= block.timestamp.
pub const EXPIRY_VERIFIER_RUNTIME_BYTECODE: [u8; 26] = [
    0x60, 0x08, 0x36, 0x14, 0x60, 0x0a, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x5f, 0x35, 0x60, 0xc0, 0x1c,
    0x42, 0x11, 0x60, 0x16, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd,
];

#[cfg(test)]
mod tests {
    use super::*;

    fn names(fork: Fork) -> Vec<&'static str> {
        system_contracts_for_fork(fork)
            .map(|contract| contract.name)
            .collect()
    }

    #[test]
    fn beacon_roots_contract_is_active_from_cancun() {
        assert!(names(Paris).is_empty());
        assert!(names(Shanghai).is_empty());
        assert_eq!(names(Cancun), vec!["BEACON_ROOTS_ADDRESS"]);
        assert!(names(Prague).contains(&"BEACON_ROOTS_ADDRESS"));
    }

    #[test]
    fn hegota_adds_the_pq_registration_predeploys_to_the_system_contracts() {
        let address = |hex: &str| hex.parse::<H160>().expect("an address");
        assert_eq!(system_contracts_for_fork(Fork::Amsterdam).count(), 7);
        let hegota: Vec<SystemContract> = system_contracts_for_fork(Fork::Hegota).collect();
        assert_eq!(hegota.len(), 9);
        assert!(hegota.iter().any(|contract| {
            contract.name == "VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS"
                && contract.address == address("49712d0f0EB49256e45299F9b50F1Df6080A8483")
        }));
        assert!(hegota.iter().any(|contract| {
            contract.name == "BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS"
                && contract.address == address("6314E499445033fc9Cd5facdde35275e550B8483")
        }));
    }

    /// The leanXMSS verifier is neither a system contract nor a request predeploy:
    /// no system call reaches it, so its code is not checked at block level.
    #[test]
    fn the_leanxmss_verifier_is_not_a_system_contract() {
        assert_eq!(
            LEANXMSS_VERIFIER_ADDRESS,
            "F6CC809047689a1aDf3cee4F53D6F1aA980c8483"
                .parse::<H160>()
                .expect("an address")
        );
        for fork in [Fork::Hegota, Fork::LStar] {
            assert!(
                system_contracts_for_fork(fork)
                    .all(|contract| contract.address != LEANXMSS_VERIFIER_ADDRESS)
            );
        }
        assert!(
            HEGOTA_REQUEST_PREDEPLOYS
                .iter()
                .all(|contract| contract.address != LEANXMSS_VERIFIER_ADDRESS)
        );
    }
}
