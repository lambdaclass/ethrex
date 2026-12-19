//! EIP-161 (Spurious Dragon to the Merge): at the end of a transaction, every account
//! that transaction touched and left empty is deleted with its storage, and no other.

use ethrex_common::{
    Address, H256, U256,
    types::{Account, Code, Fork, LegacyTransaction, Transaction, TxKind},
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    account::AccountStatus,
    db::gen_db::GeneralizedDatabase,
    environment::{EVMConfig, Environment},
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use rustc_hash::FxHashMap;
use std::sync::Arc;

use super::test_db::TestDatabase;

const GAS_LIMIT: u64 = 100_000;
const GAS_PRICE: u64 = 10;

fn sender() -> Address {
    Address::from_low_u64_be(0x1000)
}

/// Runs a successful value transfer from the sender on Spurious Dragon, as the next
/// transaction over the same cached state.
fn transfer(db: &mut GeneralizedDatabase, nonce: u64, to: Address, value: U256) {
    let fork = Fork::SpuriousDragon;
    let env = Environment {
        origin: sender(),
        gas_limit: GAS_LIMIT,
        config: EVMConfig::new(fork, EVMConfig::canonical_values(fork)),
        block_number: 2_675_000,
        coinbase: Address::from_low_u64_be(0xCCC),
        timestamp: 1000,
        prev_randao: None,
        difficulty: U256::from(131_072),
        slot_number: U256::zero(),
        chain_id: U256::from(1),
        base_fee_per_gas: U256::zero(),
        base_blob_fee_per_gas: Some(U256::zero()),
        gas_price: U256::from(GAS_PRICE),
        block_excess_blob_gas: None,
        block_blob_gas_used: None,
        tx_blob_hashes: vec![],
        tx_max_priority_fee_per_gas: None,
        tx_max_fee_per_gas: None,
        tx_max_fee_per_blob_gas: None,
        tx_nonce: nonce,
        block_gas_limit: GAS_LIMIT * 2,
        is_privileged: false,
        fee_token: None,
        disable_balance_check: false,
        disable_nonce_check: false,
        trace_eth_transfers: false,
        disable_gas_allowance_check: false,
        disable_sender_eoa_check: false,
        disable_execution_gas_cap: false,
        is_system_call: false,
    };
    let tx = Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(GAS_PRICE),
        gas: GAS_LIMIT,
        to: TxKind::Call(to),
        value,
        ..Default::default()
    });
    let mut vm = VM::new(
        env,
        db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .unwrap();
    let report = vm.execute().unwrap();
    assert!(report.is_success());
}

/// Replaying blocks from both sides of Spurious Dragon on one cache leaves the empty
/// accounts the earlier blocks created modified. A later transaction that does not
/// touch them must leave them, storage included; the one that touches them deletes them.
#[test]
fn only_accounts_the_transaction_touched_are_wiped() {
    let mut accounts = FxHashMap::default();
    accounts.insert(
        sender(),
        Account::new(
            U256::from(10).pow(U256::from(18)),
            Code::default(),
            1,
            FxHashMap::default(),
        ),
    );
    let mut db =
        GeneralizedDatabase::new_with_account_state(Arc::new(TestDatabase::new()), accounts);

    // Empty accounts with storage, as a creation before Spurious Dragon leaves them
    // (contract nonce 0, no code returned).
    let stale = [Address::from_low_u64_be(0xA), Address::from_low_u64_be(0xB)];
    for address in stale {
        let account = db.get_account_mut(address).unwrap();
        account
            .storage
            .insert(H256::from_low_u64_be(1), U256::one());
        account.has_storage = true;
    }

    // A transfer to another account touches neither.
    transfer(&mut db, 1, Address::from_low_u64_be(0xC), U256::one());
    for address in stale {
        let account = db.current_accounts_state.get(&address).unwrap();
        assert!(account.has_storage, "{address:#x} lost its storage");
        assert_eq!(account.status, AccountStatus::Modified, "{address:#x}");
    }

    // A transfer of nothing touches the first, which goes with its storage.
    transfer(&mut db, 2, stale[0], U256::zero());
    let touched = db.current_accounts_state.get(&stale[0]).unwrap();
    assert_eq!(touched.status, AccountStatus::Destroyed);
    assert!(!touched.has_storage);
    assert!(touched.storage.is_empty());
    assert!(
        db.current_accounts_state
            .get(&stale[1])
            .unwrap()
            .has_storage
    );
}
