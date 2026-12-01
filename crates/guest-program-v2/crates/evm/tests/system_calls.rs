//! The warm sets a system call starts with: Amsterdam's runs through `create_evm`, which warms
//! the precompiles, the origin, the coinbase and the target; BPO2's
//! (`bpo2/fork.py:process_unchecked_system_transaction`) builds its `Message` with empty
//! `accessed_addresses`, so even a precompile and the system contract itself are cold there.

use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto};
use evm::execution::{self, BlockEnv};
use evm::fork::{Amsterdam, Bpo2, Fork};
use evm::interpreter::Pool;
use evm::logs::Logs;
use evm::state::{Account, State, StateError, StateSource};
use primitives::{Address, B256, U256};

const TARGET: Address = Address([0x5c; 20]);

/// `PUSH1 1 BALANCE POP ADDRESS BALANCE POP GAS PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN`: the
/// gas left after a BALANCE of the ECRECOVER precompile and one of the contract itself.
const CODE: [u8; 16] = [
    0x60, 0x01, 0x31, 0x50, 0x30, 0x31, 0x50, 0x5a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
];

struct World {
    accounts: BTreeMap<Address, Account>,
    code: Vec<u8>,
}

impl<'w> StateSource<'w> for &'w World {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.accounts.get(address).copied())
    }

    fn storage<C: Crypto>(&mut self, _: &Address, _: &B256, _: &C) -> Result<U256, StateError> {
        Ok(U256::ZERO)
    }

    fn code(&mut self, _: &B256) -> Result<&'w [u8], StateError> {
        let world = *self;
        Ok(&world.code)
    }
}

/// The gas the system call to `TARGET` has left after its two BALANCEs.
fn gas_after_balances<F: Fork>() -> u64 {
    let world = World {
        accounts: BTreeMap::from([(
            TARGET,
            Account {
                nonce: U256::ONE,
                balance: U256::ZERO,
                code_hash: HostCrypto.keccak256(&CODE),
            },
        )]),
        code: CODE.to_vec(),
    };
    let mut state = State::new(&world, 4, 4);
    let env = BlockEnv {
        chain_id: U256::ONE,
        coinbase: Address::ZERO,
        number: 1,
        timestamp: 1,
        prev_randao: B256::ZERO,
        gas_limit: 30_000_000,
        base_fee_per_gas: U256::ONE,
        excess_blob_gas: 0,
        blob_base_fee: Some(U256::ONE),
        slot_number: 0,
        block_hashes: &[B256::ZERO],
    };
    let mut pool = Pool::default();
    let succeeded = execution::process_system_transaction::<F, _, _>(
        &mut state,
        &env,
        &mut Logs::new(),
        &mut pool,
        &TARGET,
        &[],
        &HostCrypto,
    )
    .unwrap();
    assert!(succeeded);
    let output: [u8; 32] = pool.last_output().try_into().unwrap();
    U256::from_be_bytes(&output).to_u64().unwrap()
}

#[test]
fn a_bpo2_system_call_starts_with_no_address_warm() {
    // PUSH1, POP, ADDRESS, POP and GAS cost 11; each BALANCE is cold, 2,600.
    assert_eq!(gas_after_balances::<Bpo2>(), 30_000_000 - 11 - 2 * 2_600);
}

#[test]
fn an_amsterdam_system_call_starts_with_the_precompiles_and_its_target_warm() {
    assert_eq!(gas_after_balances::<Amsterdam>(), 30_000_000 - 11 - 2 * 100);
}
