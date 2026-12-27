//! What the canonical system contracts do in a block's system calls, applied to the database
//! without interpreting their code: EIP-4788 stores the parent's beacon root, EIP-2935 the
//! parent's hash, and EIP-7002 and EIP-7251 hand over requests, none when their queue is empty.
//!
//! Only for simulations, which opt in through [`GeneralizedDatabase::native_system_contracts`].
//! Each function answers `false`, having changed nothing, unless the interpreter would certainly
//! reach the same state and output, and the caller then runs the contract:
//! - The account's code is the canonical one, by hash: a state override may replace it.
//! - No precompile was moved to its address, which a call to it would run instead.
//! - The fork is one from Cancun, whose opcodes the code needs, to before Amsterdam, which
//!   charges state gas; and no block access list records what the calls touch.
//! - The block's blob schedule gives a blob base fee: the call fails otherwise. One past 256
//!   bits is fine, as the canonical code never reads it.
//!
//! The calls have 30 million gas, more than any of these paths can use.

use ethrex_common::{Address, H256, U256, types::BlockHeader, types::Fork};
use ethrex_levm::{
    EVMConfig, db::gen_db::GeneralizedDatabase, utils::get_base_fee_per_blob_gas, vm::VMType,
};

use crate::{
    EvmError,
    backends::ParentHashWrite,
    system_contracts::{
        BEACON_ROOTS_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, HISTORY_STORAGE_ADDRESS,
        WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    },
};

/// The hashes of the contracts' canonical runtime code.
const BEACON_ROOTS_CODE_HASH: H256 = H256([
    0xf5, 0x7a, 0xcd, 0x40, 0x25, 0x98, 0x72, 0x60, 0x6d, 0x76, 0x19, 0x7e, 0xf0, 0x52, 0xf3, 0xd3,
    0x55, 0x88, 0xda, 0xdf, 0x91, 0x9e, 0xe1, 0xf0, 0xe3, 0xcb, 0x9b, 0x62, 0xd3, 0xf4, 0xb0, 0x2c,
]);
const HISTORY_STORAGE_CODE_HASH: H256 = H256([
    0x6e, 0x49, 0xe6, 0x67, 0x82, 0x03, 0x7c, 0x05, 0x55, 0x89, 0x78, 0x70, 0xe2, 0x9f, 0xa5, 0xe5,
    0x52, 0xda, 0xf4, 0x71, 0x95, 0x52, 0x13, 0x1a, 0x0a, 0xbc, 0xe7, 0x79, 0xda, 0xec, 0x0a, 0x5d,
]);
const WITHDRAWAL_REQUEST_CODE_HASH: H256 = H256([
    0x03, 0x45, 0xa3, 0x65, 0xd2, 0xf4, 0xc5, 0x97, 0x5b, 0x9f, 0x15, 0x99, 0xab, 0xe0, 0xa2, 0xee,
    0x76, 0xb7, 0xa3, 0xa7, 0x31, 0xbc, 0x68, 0x78, 0x1b, 0xd0, 0x4c, 0x84, 0xe4, 0x85, 0x8f, 0x50,
]);
const CONSOLIDATION_REQUEST_CODE_HASH: H256 = H256([
    0x78, 0xc6, 0xcb, 0x52, 0x02, 0x68, 0x52, 0x28, 0xbb, 0xcb, 0xfb, 0x99, 0x2b, 0x1c, 0x4e, 0x11,
    0x6c, 0x7e, 0xc5, 0xef, 0x11, 0xe2, 0x5b, 0x8e, 0x92, 0x71, 0x6c, 0xfc, 0x62, 0x8d, 0xdd, 0x60,
]);

/// The slots of the EIP-4788 and EIP-2935 ring buffers.
const RING_LENGTH: u64 = 8191;

/// Whether the system call of the block of `header` to `contract` runs the canonical code
/// hashed to `code_hash`, under the conditions the module lists.
fn runs_canonical_code(
    header: &BlockHeader,
    db: &mut GeneralizedDatabase,
    vm_type: VMType,
    contract: Address,
    code_hash: H256,
) -> Result<bool, EvmError> {
    let is_moved_precompile = db
        .precompile_moves
        .as_ref()
        .is_some_and(|moves| moves.source_for(&contract).is_some());
    if !db.native_system_contracts
        || !matches!(vm_type, VMType::L1)
        || db.bal_recorder.is_some()
        || is_moved_precompile
    {
        return Ok(false);
    }
    let config = EVMConfig::new_from_chain_config(&db.store.get_chain_config()?, header);
    if !(Fork::Cancun..Fork::Amsterdam).contains(&config.fork)
        || get_base_fee_per_blob_gas(header.excess_blob_gas, &config).is_err()
    {
        return Ok(false);
    }
    Ok(db.get_account(contract)?.info.code_hash == code_hash)
}

fn ring_slot(index: u64) -> H256 {
    H256(U256::from(index).to_big_endian())
}

/// Writes `value` to a slot of `contract`, loaded before, as `SSTORE` does.
fn store_slot(
    db: &mut GeneralizedDatabase,
    contract: Address,
    slot: H256,
    value: U256,
) -> Result<(), EvmError> {
    let previous = db.storage_value(contract, slot)?;
    if previous != value {
        db.write_storage_slot(contract, slot, value, previous)?;
    }
    Ok(())
}

/// The EIP-4788 system call: stores the block's timestamp and `beacon_root`, each in its ring.
pub(super) fn store_beacon_root(
    header: &BlockHeader,
    beacon_root: H256,
    db: &mut GeneralizedDatabase,
    vm_type: VMType,
) -> Result<bool, EvmError> {
    let contract = BEACON_ROOTS_ADDRESS.address;
    if !runs_canonical_code(header, db, vm_type, contract, BEACON_ROOTS_CODE_HASH)? {
        return Ok(false);
    }
    let index = header.timestamp % RING_LENGTH;
    store_slot(db, contract, ring_slot(index), header.timestamp.into())?;
    let beacon_root = U256::from_big_endian(beacon_root.as_bytes());
    store_slot(db, contract, ring_slot(index + RING_LENGTH), beacon_root)?;
    Ok(true)
}

/// The EIP-2935 system call: stores the parent's hash in its ring.
pub(super) fn store_parent_hash(
    header: &BlockHeader,
    db: &mut GeneralizedDatabase,
    vm_type: VMType,
) -> Result<bool, EvmError> {
    let ParentHashWrite::Slot(contract, slot) = parent_hash_write(header, db, vm_type)? else {
        return Ok(false);
    };
    let parent_hash = U256::from_big_endian(header.parent_hash.as_bytes());
    store_slot(db, contract, slot, parent_hash)?;
    Ok(true)
}

/// What the EIP-2935 system call, due in the block of `header`, does.
pub(crate) fn parent_hash_write(
    header: &BlockHeader,
    db: &mut GeneralizedDatabase,
    vm_type: VMType,
) -> Result<ParentHashWrite, EvmError> {
    let contract = HISTORY_STORAGE_ADDRESS.address;
    // The genesis block has no parent; the contract would wrap around.
    let Some(parent) = header.number.checked_sub(1) else {
        return Ok(ParentHashWrite::Opaque);
    };
    Ok(
        if runs_canonical_code(header, db, vm_type, contract, HISTORY_STORAGE_CODE_HASH)? {
            ParentHashWrite::Slot(contract, ring_slot(parent % RING_LENGTH))
        } else {
            ParentHashWrite::Opaque
        },
    )
}

/// Whether the EIP-7002 system call returns no requests and changes nothing.
pub(super) fn has_no_withdrawal_requests(
    header: &BlockHeader,
    db: &mut GeneralizedDatabase,
    vm_type: VMType,
) -> Result<bool, EvmError> {
    let contract = WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address;
    Ok(
        runs_canonical_code(header, db, vm_type, contract, WITHDRAWAL_REQUEST_CODE_HASH)?
            && is_idle_queue(db, contract)?,
    )
}

/// Whether the EIP-7251 system call returns no requests and changes nothing.
pub(super) fn has_no_consolidation_requests(
    header: &BlockHeader,
    db: &mut GeneralizedDatabase,
    vm_type: VMType,
) -> Result<bool, EvmError> {
    let contract = CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address;
    Ok(runs_canonical_code(
        header,
        db,
        vm_type,
        contract,
        CONSOLIDATION_REQUEST_CODE_HASH,
    )? && is_idle_queue(db, contract)?)
}

/// Whether a request contract's excess, count, queue head and queue tail, its slots 0 to 3, are
/// all zero. The system call then finds no request and writes zero to each.
fn is_idle_queue(db: &mut GeneralizedDatabase, contract: Address) -> Result<bool, EvmError> {
    for slot in 0..4 {
        if !db.storage_value(contract, ring_slot(slot))?.is_zero() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Evm, backends::levm::extract_system_requests_levm, system_contracts::SYSTEM_ADDRESS,
    };
    use bytes::Bytes;
    use ethrex_common::{
        types::{AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata},
        utils::keccak,
    };
    use ethrex_crypto::NativeCrypto;
    use ethrex_levm::{db::Database, errors::DatabaseError, precompiles::PrecompileMoves};
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::{Arc, Mutex},
    };

    const BEACON_ROOTS_CODE: &str = concat!(
        "3373fffffffffffffffffffffffffffffffffffffffe14604d57602036146024575f5ffd5b5f358015604957",
        "62001fff810690815414603c575f5ffd5b62001fff01545f5260205ff35b5f5ffd5b62001fff42064281555f",
        "359062001fff015500",
    );
    const HISTORY_STORAGE_CODE: &str = concat!(
        "3373fffffffffffffffffffffffffffffffffffffffe14604657602036036042575f35600143038111604257",
        "611fff81430311604257611fff9006545f5260205ff35b5f5ffd5b5f35611fff60014303065500",
    );
    const WITHDRAWAL_REQUEST_CODE: &str = concat!(
        "3373fffffffffffffffffffffffffffffffffffffffe1460cb5760115f54807fffffffffffffffffffffffff",
        "ffffffffffffffffffffffffffffffffffffffff146101f457600182026001905f5b5f821115606857810190",
        "83028483029004916001019190604d565b909390049250505036603814608857366101f457346101f4575f52",
        "60205ff35b34106101f457600154600101600155600354806003026004013381556001015f35815560010160",
        "203590553360601b5f5260385f601437604c5fa0600101600355005b6003546002548082038060101160df57",
        "5060105b5f5b8181146101835782810160030260040181604c02815460601b81526014018160010154815260",
        "20019060020154807fffffffffffffffffffffffffffffffff00000000000000000000000000000000168252",
        "906010019060401c908160381c81600701538160301c81600601538160281c81600501538160201c81600401",
        "538160181c81600301538160101c81600201538160081c81600101535360010160e1565b9101809214610195",
        "57906002556101a0565b90505f6002555f6003555b5f54807fffffffffffffffffffffffffffffffffffffff",
        "ffffffffffffffffffffffffff14156101cd57505f5b6001546002828201116101e25750505f6101e8565b01",
        "600290035b5f555f600155604c025ff35b5f5ffd",
    );
    const CONSOLIDATION_REQUEST_CODE: &str = concat!(
        "3373fffffffffffffffffffffffffffffffffffffffe1460d35760115f54807fffffffffffffffffffffffff",
        "ffffffffffffffffffffffffffffffffffffffff1461019a57600182026001905f5b5f821115606857810190",
        "83028483029004916001019190604d565b9093900492505050366060146088573661019a573461019a575f52",
        "60205ff35b341061019a57600154600101600155600354806004026004013381556001015f35815560010160",
        "2035815560010160403590553360601b5f5260605f60143760745fa0600101600355005b6003546002548082",
        "038060021160e7575060025b5f5b8181146101295782810160040260040181607402815460601b8152601401",
        "81600101548152602001816002015481526020019060030154905260010160e9565b910180921461013b5790",
        "600255610146565b90505f6002555f6003555b5f54807fffffffffffffffffffffffffffffffffffffffffff",
        "ffffffffffffffffffffff141561017357505f5b6001546001828201116101885750505f61018e565b016001",
        "90035b5f555f6001556074025ff35b5f5ffd",
    );

    fn bytecode(hex: &str) -> Bytes {
        hex::decode(hex).unwrap().into()
    }

    /// The contracts, their code and the slots a case gives them, and what was read.
    #[derive(Clone)]
    struct Fixture {
        config: ChainConfig,
        header: BlockHeader,
        contracts: BTreeMap<Address, Bytes>,
        slots: BTreeMap<(Address, u64), U256>,
        moves: Option<PrecompileMoves>,
        records_bal: bool,
    }

    struct Store {
        fixture: Fixture,
        slots_read: Mutex<BTreeSet<(Address, H256)>>,
        codes_read: Mutex<BTreeSet<H256>>,
    }

    impl Database for Store {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            let Some(code) = self.fixture.contracts.get(&address) else {
                return Ok(AccountState::default());
            };
            Ok(AccountState {
                nonce: 1,
                code_hash: keccak(code),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            self.slots_read.lock().unwrap().insert((address, key));
            let slots = self.fixture.slots.iter();
            Ok(slots
                .filter(|((at, slot), _)| *at == address && ring_slot(*slot) == key)
                .map(|(_, value)| *value)
                .next()
                .unwrap_or_default())
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(self.fixture.config)
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            self.codes_read.lock().unwrap().insert(code_hash);
            let mut codes = self.fixture.contracts.values();
            Ok(codes
                .find(|code| keccak(code) == code_hash)
                .map(|code| Code::from_bytecode(code.clone(), &NativeCrypto))
                .unwrap_or_default())
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            let length = self.get_account_code(code_hash)?.len() as u64;
            Ok(CodeMetadata { length })
        }
    }

    /// What the system calls of a block did.
    #[derive(Debug, PartialEq)]
    struct Outcome {
        /// The EIP-7002 and EIP-7251 requests, or the error of the call that failed.
        requests: Result<(Vec<u8>, Vec<u8>), String>,
        updates: BTreeMap<Address, AccountUpdate>,
        slots_read: BTreeSet<(Address, H256)>,
        bal: Option<String>,
    }

    /// The contracts called, whose code only the interpreter reads.
    #[derive(Debug, PartialEq)]
    struct Interpreted(BTreeSet<Address>);

    impl Fixture {
        /// A mainnet-like Osaka block with the canonical contracts, their storage empty.
        fn new() -> Self {
            Self {
                config: ChainConfig {
                    chain_id: 1,
                    shanghai_time: Some(0),
                    cancun_time: Some(0),
                    prague_time: Some(0),
                    osaka_time: Some(0),
                    ..Default::default()
                },
                header: BlockHeader {
                    number: 24_000_000,
                    timestamp: 1_765_000_000,
                    gas_limit: 60_000_000,
                    base_fee_per_gas: Some(7),
                    excess_blob_gas: Some(0),
                    parent_hash: H256::repeat_byte(0x29),
                    parent_beacon_block_root: Some(H256::repeat_byte(0x47)),
                    ..Default::default()
                },
                contracts: [
                    (BEACON_ROOTS_ADDRESS.address, BEACON_ROOTS_CODE),
                    (HISTORY_STORAGE_ADDRESS.address, HISTORY_STORAGE_CODE),
                    (
                        WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
                        WITHDRAWAL_REQUEST_CODE,
                    ),
                    (
                        CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
                        CONSOLIDATION_REQUEST_CODE,
                    ),
                ]
                .map(|(address, code)| (address, bytecode(code)))
                .into(),
                slots: BTreeMap::new(),
                moves: None,
                records_bal: false,
            }
        }

        fn with_header(mut self, change: impl FnOnce(&mut BlockHeader)) -> Self {
            change(&mut self.header);
            self
        }

        fn with_slots(mut self, slots: impl IntoIterator<Item = ((Address, u64), U256)>) -> Self {
            self.slots.extend(slots);
            self
        }

        /// Every system call of the block, native ones allowed or not.
        fn run(&self, native: bool) -> (Outcome, Interpreted) {
            let store = Arc::new(Store {
                fixture: self.clone(),
                slots_read: Default::default(),
                codes_read: Default::default(),
            });
            let mut evm = Evm::new_from_db_for_l1(store.clone(), Arc::new(NativeCrypto));
            if native {
                evm.enable_native_system_contracts();
            }
            evm.db.precompile_moves = self.moves.clone().map(Arc::new);
            if self.records_bal {
                evm.enable_bal_recording();
            }
            let requests = evm
                .apply_system_calls(&self.header)
                .and_then(|()| {
                    extract_system_requests_levm(
                        &mut evm.db,
                        &self.header,
                        VMType::L1,
                        &NativeCrypto,
                    )
                })
                .map(|data| data.unwrap())
                .map(|data| (data.withdrawals_data, data.consolidation_data))
                .map_err(|error| error.to_string());
            let bal = evm.take_bal().map(|bal| format!("{bal:?}"));
            let updates = evm.get_state_transitions().unwrap();
            let codes_read = store.codes_read.lock().unwrap();
            let interpreted = self.contracts.iter();
            let interpreted = interpreted
                .filter(|(_, code)| codes_read.contains(&keccak(code)))
                .map(|(address, _)| *address)
                .collect();
            let outcome = Outcome {
                requests,
                updates: updates.into_iter().map(|u| (u.address, u)).collect(),
                slots_read: store.slots_read.lock().unwrap().clone(),
                bal,
            };
            (outcome, Interpreted(interpreted))
        }

        /// The outcome with native calls allowed, which SHALL be the one without, having
        /// interpreted exactly the contracts in `interpreted`.
        fn assert_native_matches(&self, interpreted: &[Address], case: &str) -> Outcome {
            let (native, ran) = self.run(true);
            let (reference, _) = self.run(false);
            assert_eq!(native, reference, "{case}");
            assert_eq!(
                ran,
                Interpreted(interpreted.iter().copied().collect()),
                "{case}"
            );
            native
        }
    }

    const BEACON: Address = BEACON_ROOTS_ADDRESS.address;
    const HISTORY: Address = HISTORY_STORAGE_ADDRESS.address;
    const WITHDRAWAL: Address = WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address;
    const CONSOLIDATION: Address = CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address;

    /// The pinned hashes SHALL be those of the canonical runtime code, of the lengths deployed
    /// on mainnet and the code the L1 genesis fixture gives the contracts.
    #[test]
    fn code_hashes_are_those_of_the_canonical_code() {
        let genesis = include_str!("../../../../fixtures/genesis/l1.json").to_lowercase();
        for (address, code, length, hash) in [
            (BEACON, BEACON_ROOTS_CODE, 97, BEACON_ROOTS_CODE_HASH),
            (HISTORY, HISTORY_STORAGE_CODE, 83, HISTORY_STORAGE_CODE_HASH),
            (
                WITHDRAWAL,
                WITHDRAWAL_REQUEST_CODE,
                504,
                WITHDRAWAL_REQUEST_CODE_HASH,
            ),
            (
                CONSOLIDATION,
                CONSOLIDATION_REQUEST_CODE,
                414,
                CONSOLIDATION_REQUEST_CODE_HASH,
            ),
        ] {
            let bytecode = bytecode(code);
            assert_eq!(bytecode.len(), length);
            assert_eq!(keccak(&bytecode), hash);
            // The code of the account that the genesis lists under the address.
            let (_, account) = genesis.split_once(&hex::encode(address)).unwrap();
            let (_, deployed) = account.split_once("\"code\"").unwrap();
            let deployed = deployed.split('"').nth(1).unwrap();
            assert_eq!(deployed.trim_start_matches("0x"), code);
        }
    }

    /// The ring writes SHALL be the interpreter's at the start, the end and past the end of
    /// each ring, over slots empty, holding something else and already holding the value, and
    /// when they write zero.
    #[test]
    fn ring_writes_match_the_interpreter() {
        let seven = U256::from(7);
        for timestamp in [0, 1, 8190, 8191, 8192, 1_765_000_000, u64::MAX] {
            for number in [1, 2, 8191, 8192, 8193, 24_000_000, u64::MAX] {
                for word in [H256::zero(), H256::repeat_byte(0xab)] {
                    let value = U256::from_big_endian(word.as_bytes());
                    let index = timestamp % 8191;
                    let at = [
                        (BEACON, index),
                        (BEACON, index + 8191),
                        (HISTORY, (number - 1) % 8191),
                    ];
                    let stored = [timestamp.into(), value, value];
                    for (held, name) in [
                        ([U256::zero(); 3], "empty"),
                        ([seven; 3], "another value"),
                        (stored, "the same value"),
                    ] {
                        let outcome = Fixture::new()
                            .with_header(|header| {
                                header.timestamp = timestamp;
                                header.number = number;
                                header.parent_hash = word;
                                header.parent_beacon_block_root = Some(word);
                            })
                            .with_slots(at.into_iter().zip(held))
                            .assert_native_matches(
                                &[],
                                &format!("{timestamp} {number} {word:?} over {name}"),
                            );
                        assert_eq!(outcome.requests, Ok((vec![], vec![])));
                        for ((address, slot), (stored, held)) in
                            at.into_iter().zip(stored.into_iter().zip(held))
                        {
                            let written = outcome
                                .updates
                                .get(&address)
                                .and_then(|update| update.added_storage.get(&ring_slot(slot)));
                            assert_eq!(written.copied(), (stored != held).then_some(stored));
                        }
                    }
                }
            }
        }
    }

    /// With a zero excess, count, head and tail the request calls SHALL return nothing and
    /// change nothing without running; with any of them set the contract SHALL run, and its
    /// requests and writes be the interpreter's.
    #[test]
    fn only_an_idle_request_queue_skips_the_interpreter() {
        let idle = Fixture::new().assert_native_matches(&[], "idle");
        assert!(!idle.updates.contains_key(&WITHDRAWAL));
        assert!(!idle.updates.contains_key(&CONSOLIDATION));
        for contract in [WITHDRAWAL, CONSOLIDATION] {
            let queued = (4..12).map(|slot| ((contract, slot), U256::MAX));
            for slot in 0..4 {
                for value in [U256::one(), U256::MAX] {
                    // A tail or head this far would queue more requests than the gas pays for.
                    if slot >= 2 && value == U256::MAX {
                        continue;
                    }
                    let outcome = Fixture::new()
                        .with_slots(queued.clone())
                        .with_slots([((contract, slot), value)])
                        .assert_native_matches(&[contract], &format!("{contract} slot {slot}"));
                    assert!(outcome.updates.contains_key(&contract), "slot {slot}");
                }
            }
            let outcome = Fixture::new()
                .with_slots(queued)
                .with_slots([((contract, 1), U256::one()), ((contract, 3), U256::one())])
                .assert_native_matches(&[contract], "one request queued");
            let (withdrawals, consolidations) = outcome.requests.unwrap();
            assert_eq!(
                (withdrawals.len(), consolidations.len()),
                if contract == WITHDRAWAL {
                    (76, 0)
                } else {
                    (0, 116)
                }
            );
        }
    }

    /// Each contract SHALL run in the interpreter when its code is not the canonical one,
    /// alone, whatever that code does.
    #[test]
    fn overridden_code_runs_in_the_interpreter() {
        // SSTORE(0x99, 0x55), then return one word.
        let other = hex::decode("605560995560205ff3").unwrap();
        for (contract, code) in Fixture::new().contracts {
            // Another contract, and the canonical one with bytes after its end.
            for replaced in [other.clone(), [code.as_ref(), &[0x00]].concat()] {
                let mut fixture = Fixture::new();
                fixture.contracts.insert(contract, replaced.clone().into());
                let outcome = fixture.assert_native_matches(&[contract], "overridden");
                if replaced == other {
                    let written = &outcome.updates[&contract].added_storage;
                    assert_eq!(written.len(), 1);
                    assert_eq!(written.get(&ring_slot(0x99)), Some(&U256::from(0x55)));
                }
            }
        }
    }

    /// Nothing SHALL run natively where the interpreter does something else, or something
    /// more: from Amsterdam, with a block access list, before Cancun, at block zero, when the
    /// blob schedule gives no blob fee, and at an address a precompile was moved to.
    #[test]
    fn every_other_condition_runs_in_the_interpreter() {
        let all = [BEACON, HISTORY, WITHDRAWAL, CONSOLIDATION];

        let mut amsterdam = Fixture::new();
        amsterdam.config.amsterdam_time = Some(0);
        amsterdam.assert_native_matches(&all, "Amsterdam");

        let mut recording = Fixture::new();
        recording.records_bal = true;
        let outcome = recording.assert_native_matches(&all, "recording an access list");
        assert!(outcome.bal.is_some());

        let genesis = Fixture::new().with_header(|header| header.number = 0);
        genesis.assert_native_matches(&[HISTORY], "block zero");

        // A blob fee past 256 bits takes nothing out of the native path.
        let overpriced =
            Fixture::new().with_header(|header| header.excess_blob_gas = Some(u64::MAX));
        let outcome = overpriced.assert_native_matches(&[], "blob fee past 256 bits");
        assert!(outcome.requests.is_ok(), "{outcome:?}");

        // The first call fails before it reads any code.
        let mut unpriced = Fixture::new();
        unpriced.config.blob_schedule.osaka.base_fee_update_fraction = 0;
        let outcome = unpriced.assert_native_matches(&[], "no blob fee");
        let error = outcome.requests.unwrap_err();
        assert!(error.contains("Denominator"), "{error}");

        for contract in all {
            let mut moved = Fixture::new();
            let sha256 = Address::from_low_u64_be(2);
            moved.moves = Some(PrecompileMoves::from_parts([(sha256, contract)], [sha256]));
            let (native, _) = moved.run(true);
            let (reference, _) = moved.run(false);
            assert_eq!(native, reference);
            assert_ne!(
                native,
                Fixture::new().run(true).0,
                "{contract}: the precompile must run in its place"
            );
        }

        // Overriding other accounts takes nothing out of the native path.
        let mut elsewhere = Fixture::new();
        elsewhere.moves = Some(PrecompileMoves::from_parts(
            [],
            [Address::zero(), SYSTEM_ADDRESS],
        ));
        elsewhere.assert_native_matches(&[], "other accounts overridden");
    }

    /// Native calls SHALL be off unless asked for.
    #[test]
    fn system_calls_are_interpreted_by_default() {
        let (_, interpreted) = Fixture::new().run(false);
        assert_eq!(
            interpreted,
            Interpreted([BEACON, HISTORY, WITHDRAWAL, CONSOLIDATION].into())
        );
    }

    /// The parent-hash write SHALL be foretold exactly: the slot the call then writes with the
    /// canonical code, no call before Prague, and nothing when only running it tells. Applying
    /// the other calls alone SHALL leave exactly that write out.
    #[test]
    fn the_parent_hash_write_is_foretold() {
        let write = |fixture: &Fixture, native: bool| {
            let store = Arc::new(Store {
                fixture: fixture.clone(),
                slots_read: Default::default(),
                codes_read: Default::default(),
            });
            let mut evm = Evm::new_from_db_for_l1(store.clone(), Arc::new(NativeCrypto));
            if native {
                evm.enable_native_system_contracts();
            }
            let write = evm.parent_hash_write(&fixture.header).unwrap();
            evm.apply_system_calls_but_parent_hash(&fixture.header)
                .unwrap();
            assert!(
                store
                    .slots_read
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|(at, _)| *at != HISTORY)
            );
            (write, evm.get_state_transitions().unwrap())
        };
        let fixture = Fixture::new();
        let slot = ring_slot((fixture.header.number - 1) % 8191);
        let (foretold, updates) = write(&fixture, true);
        assert_eq!(foretold, ParentHashWrite::Slot(HISTORY, slot));
        let mut all = fixture.run(true).0.updates;
        let history = all.remove(&HISTORY).unwrap();
        assert_eq!(
            history,
            AccountUpdate {
                added_storage: [(
                    slot,
                    U256::from_big_endian(fixture.header.parent_hash.as_bytes())
                )]
                .into_iter()
                .collect(),
                ..AccountUpdate::new(HISTORY)
            }
        );
        assert_eq!(updates, all.into_values().collect::<Vec<_>>());

        assert_eq!(write(&fixture, false).0, ParentHashWrite::Opaque);
        let mut overridden = fixture.clone();
        overridden
            .contracts
            .insert(HISTORY, Bytes::from_static(&[0x00]));
        assert_eq!(write(&overridden, true).0, ParentHashWrite::Opaque);
        let mut cancun = fixture;
        (cancun.config.prague_time, cancun.config.osaka_time) = (None, None);
        assert_eq!(write(&cancun, true).0, ParentHashWrite::NotDue);
    }
}
