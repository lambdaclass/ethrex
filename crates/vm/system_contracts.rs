use ethrex_common::{H160, types::Fork, types::Fork::*};

pub use ethrex_common::constants::SYSTEM_ADDRESS;

pub struct SystemContract {
    pub address: H160,
    pub name: &'static str,
    pub active_since_fork: Fork,
}

pub const DEPOSIT_CONTRACT_ADDRESS: SystemContract = SystemContract {
    address: ethrex_common::constants::MAINNET_DEPOSIT_CONTRACT_ADDRESS,
    name: "DEPOSIT_CONTRACT_ADDRESS",
    active_since_fork: Prague,
};

pub const BEACON_ROOTS_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x0F, 0x3D, 0xF6, 0xD7, 0x32, 0x80, 0x7E, 0xF1, 0x31, 0x9F, 0xB7, 0xB8, 0xBB, 0x85,
        0x22, 0xD0, 0xBE, 0xAC, 0x02,
    ]),
    name: "BEACON_ROOTS_ADDRESS",
    active_since_fork: Paris,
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

// EIP-8483 post-quantum registration request predeploys. The EIP sets no
// addresses yet: these are provisional, the addresses at which the EIP-7997
// factory deploys the contracts' current initialization code.
pub const VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0xA0, 0x87, 0xE1, 0x82, 0x01, 0xAD, 0xFA, 0xB5, 0xF0, 0x3B, 0x33, 0xCB, 0x57,
        0x1F, 0x7E, 0x15, 0x83, 0x44,
    ]),
    name: "VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Hegota,
};

pub const BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0x1D, 0x22, 0x5E, 0x8C, 0x11, 0x48, 0xB8, 0xF9, 0xC4, 0x12, 0xA5, 0x14, 0x72,
        0x7F, 0x98, 0x08, 0xEE, 0x20,
    ]),
    name: "BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Hegota,
};

// EIP-8148 set sweep threshold request predeploy. The EIP sets no address
// yet: this one is provisional, the address of the predeploy in the Hegota
// devnet genesis.
pub const SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS: SystemContract = SystemContract {
    address: H160([
        0x00, 0x00, 0x35, 0x60, 0xFC, 0x19, 0x18, 0x1E, 0xD4, 0x57, 0x6A, 0x69, 0x0F, 0x3E, 0x63,
        0x27, 0x1F, 0x00, 0x81, 0x48,
    ]),
    name: "SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS",
    active_since_fork: Hegota,
};

pub const SYSTEM_CONTRACTS: [SystemContract; 10] = [
    BEACON_ROOTS_ADDRESS,
    HISTORY_STORAGE_ADDRESS,
    DEPOSIT_CONTRACT_ADDRESS,
    WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    BUILDER_DEPOSIT_CONTRACT_ADDRESS,
    BUILDER_EXIT_CONTRACT_ADDRESS,
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS,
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

// EIP-8483 and EIP-8148 request predeploys, active from Hegota, under the same
// rule: empty code at any of these addresses on a Hegota+ block invalidates the
// block.
pub const HEGOTA_REQUEST_PREDEPLOYS: [SystemContract; 3] = [
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS,
];

// The EIP-8141 expiry verifier is an ordinary contract, created by a keyless
// deployment transaction at `ethrex_common::types::FRAME_TX_EXPIRY_VERIFIER`. The
// protocol does not install it at activation, so it is not a system contract; only
// its runtime code is kept here, for the mempool's code check and for tests.

/// Canonical runtime bytecode of the EIP-8141 expiry verifier: reverts unless
/// calldata is exactly 8 bytes and the 8-byte BE deadline is >= block.timestamp.
pub const EXPIRY_VERIFIER_RUNTIME_BYTECODE: [u8; 26] = [
    0x60, 0x08, 0x36, 0x14, 0x60, 0x0a, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x5f, 0x35, 0x60, 0xc0, 0x1c,
    0x42, 0x11, 0x60, 0x16, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hegota_adds_the_request_predeploys_to_the_system_contracts() {
        let address = |hex: &str| hex.parse::<H160>().expect("an address");
        assert_eq!(system_contracts_for_fork(Fork::Amsterdam).count(), 7);
        let hegota: Vec<SystemContract> = system_contracts_for_fork(Fork::Hegota).collect();
        assert_eq!(hegota.len(), 10);
        assert!(hegota.iter().any(|contract| {
            contract.name == "VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS"
                && contract.address == address("0000A087e18201ADFAb5f03b33Cb571F7E158344")
        }));
        assert!(hegota.iter().any(|contract| {
            contract.name == "BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS"
                && contract.address == address("00001d225e8c1148b8f9C412a514727f9808ee20")
        }));
        assert!(hegota.iter().any(|contract| {
            contract.name == "SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS"
                && contract.address == address("00003560fC19181eD4576a690F3e63271f008148")
        }));
    }
}
