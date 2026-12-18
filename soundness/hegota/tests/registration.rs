//! EIP-8483 contracts and the EIP-7928 block access list allowance (invariants
//! `PQ-*`, `BAL-*`).

use ethrex_common::{
    Address, H160, U256,
    types::{
        BlockHeader, ChainConfig, Genesis,
        block_access_list::{AccountChanges, BlockAccessList},
    },
    validation::{validate_block_access_list_hash, validate_block_access_list_size},
};
use ethrex_crypto::NativeCrypto;
use ethrex_soundness_hegota::create2_address;
use ethrex_vm::system_contracts::{
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, HEGOTA_REQUEST_PREDEPLOYS,
    LEANXMSS_VERIFIER_ADDRESS, SYSTEM_CONTRACTS,
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
};

const HEGOTA_GENESIS: &str = include_str!("../../../fixtures/genesis/l1-hegota.json");
/// The EIP-7997 deterministic deployment factory.
const FACTORY: [u8; 20] = [
    0x4e, 0x59, 0xb4, 0x48, 0x47, 0xb3, 0x79, 0x57, 0x85, 0x88, 0x92, 0x0c, 0xa7, 0x8f, 0xbf, 0x26,
    0xc0, 0xb4, 0x95, 0x6c,
];

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2).expect("two digits"), 16).expect("hex"))
        .collect()
}

/// The three contracts as EIP-8483 fixes them: address, salt, constructor,
/// runtime length and runtime keccak.
fn contracts() -> [(Address, u64, Vec<u8>, usize, &'static str); 3] {
    [
        (
            H160::from_slice(&hex("8874c93c00294137fc7f76089058d1cdf40a8483")),
            20_016_546,
            hex("61023a80600a5f395ff3"),
            570,
            "24e33823ffd7e6de6b25fcfb75d6d47636953f1ddb3a1b4cb4986cdb3589b05b",
        ),
        (
            H160::from_slice(&hex("b02e5e352e1abbd14ebb6968110cac90270b8483")),
            11_116_990,
            hex("6101f880600a5f395ff3"),
            504,
            "dbdd2675b1729e4277b58dffda3a9f25bb836da5e583ab6a34f470802f2e8b26",
        ),
        (
            H160::from_slice(&hex("0435cdb9d078c10dd7bf49838f916c1a260c8483")),
            5_845_599,
            hex("34600e5761038c8060125f395ff35b5f5ffd"),
            908,
            "34334d08c800f1af261fec61ad580792487f1113de46147bb9c4587a167972ac",
        ),
    ]
}

#[test]
fn pq_runtime_hashes_and_create2_addresses_match() {
    let [validator, builder, verifier] = contracts();
    assert_eq!(
        VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address, validator.0,
        "PQ-001 validator queue address"
    );
    assert_eq!(
        BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address, builder.0,
        "PQ-001 builder queue address"
    );
    assert_eq!(
        LEANXMSS_VERIFIER_ADDRESS, verifier.0,
        "PQ-001 verifier address"
    );
    // Only the two queues are called by the system, and the verifier is no
    // system contract.
    let predeploys: Vec<Address> = HEGOTA_REQUEST_PREDEPLOYS
        .iter()
        .map(|c| c.address)
        .collect();
    assert_eq!(predeploys, vec![validator.0, builder.0]);
    assert!(SYSTEM_CONTRACTS.iter().all(|c| c.address != verifier.0));

    let genesis: Genesis = serde_json::from_str(HEGOTA_GENESIS).expect("the Hegota genesis");
    for (address, salt, constructor, length, hash) in contracts() {
        let account = genesis.alloc.get(&address).expect("allocated");
        assert_eq!(
            account.code.len(),
            length,
            "PQ-001 {address:#x} runtime length"
        );
        assert_eq!(
            ethrex_crypto::keccak::keccak_hash(&account.code).to_vec(),
            hex(hash),
            "PQ-001 {address:#x} runtime hash"
        );
        assert_eq!(account.nonce, 1);
        assert!(account.storage.is_empty(), "PQ-001 {address:#x} storage");
        let initcode = [constructor.as_slice(), &account.code].concat();
        assert_eq!(
            create2_address(H160(FACTORY), U256::from(salt), &initcode),
            address,
            "PQ-001 {address:#x} CREATE2 derivation"
        );
    }
}

/// A block access list of exactly `items` items: one account reading
/// `items - 1` slots.
fn bal_with_items(items: u64) -> BlockAccessList {
    let reads = (0..items - 1).map(U256::from).collect();
    let bal = BlockAccessList::from_accounts(vec![
        AccountChanges::new(Address::repeat_byte(0x01)).with_storage_reads(reads),
    ]);
    assert_eq!(bal.item_count(), items);
    bal
}

fn config(hegota: bool) -> ChainConfig {
    ChainConfig {
        amsterdam_time: Some(0),
        hegota_time: hegota.then_some(0),
        ..Default::default()
    }
}

/// Whether each of the two validators accepts `items` items at `gas_limit`.
fn accepted(hegota: bool, gas_limit: u64, items: u64) -> [bool; 2] {
    let bal = bal_with_items(items);
    let header = BlockHeader {
        gas_limit,
        block_access_list_hash: Some(bal.compute_hash(&NativeCrypto)),
        ..Default::default()
    };
    let config = config(hegota);
    [
        validate_block_access_list_size(&header, &config, &bal).is_ok(),
        validate_block_access_list_hash(&header, &config, &bal, 0, &NativeCrypto).is_ok(),
    ]
}

#[test]
fn hegota_bal_boundary_matches_both_validators() {
    // 300M gas: 150,000 paid items plus the 12,000 system items.
    assert_eq!(
        accepted(true, 300_000_000, 162_000),
        [true, true],
        "BAL-001 the Hegota allowance is missing from a validator"
    );
    assert_eq!(
        accepted(true, 300_000_000, 162_001),
        [false, false],
        "BAL-001 a validator took more than the Hegota allowance"
    );
    // Two full dequeues (9,224 items) fit even a block of no paid items.
    assert_eq!(
        accepted(true, 1_999, 12_000),
        [true, true],
        "BAL-001 the system allowance needs paid items"
    );
    assert_eq!(
        accepted(true, 1_999, 12_001),
        [false, false],
        "BAL-001 a validator took more than the system allowance"
    );
}

#[test]
fn amsterdam_has_no_system_item_allowance() {
    assert_eq!(
        accepted(false, 300_000_000, 150_000),
        [true, true],
        "BAL-002 Amsterdam lost paid items"
    );
    assert_eq!(
        accepted(false, 300_000_000, 150_001),
        [false, false],
        "BAL-002 Amsterdam took the Hegota allowance"
    );
    assert_eq!(
        accepted(false, 60_000, 31),
        [false, false],
        "BAL-002 Amsterdam took the Hegota allowance"
    );
}
