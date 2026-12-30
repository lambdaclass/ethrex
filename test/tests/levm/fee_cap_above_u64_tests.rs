use super::test_db::TestDatabase;
use ethrex_common::types::fee_config::{FeeConfig, OperatorFeeConfig};
use ethrex_common::types::{Account, BlockHeader, Code, EIP1559Transaction, Transaction, TxKind};
use ethrex_common::{Address, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::errors::{TxValidationError, VMError};
use ethrex_levm::vm::VMType;
use ethrex_vm::EvmError;
use ethrex_vm::backends::levm::{LEVM, calculate_gas_price_for_tx};
use once_cell::sync::OnceCell;
use rustc_hash::FxHashMap;
use std::sync::Arc;

const GAS_LIMIT: u64 = 21_000;

fn two_pow_64() -> U256 {
    U256::from(u64::MAX) + 1
}

fn sender() -> Address {
    Address::from_low_u64_be(0x1000)
}

fn coinbase() -> Address {
    Address::from_low_u64_be(0xc0)
}

// A plain transfer of 0 wei with the given fees, executed against a block with base fee 1.
// Returns whether execution succeeded, and the post-state.
fn execute_transfer(
    tip: U256,
    cap: U256,
    balance: U256,
) -> (Result<bool, EvmError>, GeneralizedDatabase) {
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        max_priority_fee_per_gas: tip,
        max_fee_per_gas: cap,
        gas_limit: GAS_LIMIT,
        to: TxKind::Call(Address::from_low_u64_be(0x2000)),
        sender_cache: OnceCell::with_value(sender()),
        ..Default::default()
    });
    let mut accounts = FxHashMap::default();
    accounts.insert(
        sender(),
        Account::new(balance, Code::default(), 0, FxHashMap::default()),
    );
    let mut db = GeneralizedDatabase::new(Arc::new(TestDatabase { accounts }));
    let header = BlockHeader {
        base_fee_per_gas: Some(1),
        gas_limit: 30_000_000,
        coinbase: coinbase(),
        ..Default::default()
    };
    let result = LEVM::execute_tx(
        &tx,
        sender(),
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .map(|report| report.is_success());
    (result, db)
}

fn balance_of(db: &mut GeneralizedDatabase, address: Address) -> U256 {
    db.get_account(address).unwrap().info.balance
}

#[test]
fn fee_cap_of_2_pow_64_is_valid_when_balance_covers_it() {
    // Invariant: the upfront check needs balance >= gas_limit * max_fee_per_gas + value.
    // Fixture state: 21000 * 2^64 wei, about 387,382 ETH, exactly the upfront cost.
    let balance = U256::from(GAS_LIMIT) * two_pow_64();
    let (result, mut db) = execute_transfer(U256::one(), two_pow_64(), balance);
    assert!(matches!(result, Ok(true)));
    // Expected outcome: the price is min(2^64, 1 + 1) = 2, so the sender pays 21000 * 2.
    assert_eq!(
        balance_of(&mut db, sender()),
        U256::from_dec_str("387381625547900583894000").unwrap()
    );
}

#[test]
fn fee_cap_of_2_pow_64_limits_the_price_paid() {
    // Fixture state: tip = cap = 2^64, base fee 1, balance 21000 * 2^64.
    let balance = U256::from(GAS_LIMIT) * two_pow_64();
    let (result, mut db) = execute_transfer(two_pow_64(), two_pow_64(), balance);
    assert!(matches!(result, Ok(true)));
    // Expected outcome: the price is min(2^64, 2^64 + 1) = 2^64, which takes the whole balance.
    assert_eq!(balance_of(&mut db, sender()), U256::zero());
    // The coinbase earns the price minus the base fee: 21000 * (2^64 - 1).
    assert_eq!(
        balance_of(&mut db, coinbase()),
        U256::from_dec_str("387381625547900583915000").unwrap()
    );
}

#[test]
fn fee_cap_of_2_pow_64_is_rejected_when_balance_is_one_wei_short() {
    // Fixture state: one wei below 21000 * 2^64.
    // A cap saturated to u64::MAX would cost 21000 * (2^64 - 1) and pass with this balance.
    let balance = U256::from(GAS_LIMIT) * two_pow_64() - 1;
    let (result, _) = execute_transfer(U256::one(), two_pow_64(), balance);
    // Expected outcome: rejected for insufficient funds, before any execution.
    let expected = VMError::from(TxValidationError::InsufficientAccountFunds).to_string();
    match result {
        Err(EvmError::Transaction(message)) => assert_eq!(message, expected),
        other => panic!("expected an insufficient-funds rejection, got {other:?}"),
    }
}

#[test]
fn l2_gas_price_adds_the_base_and_operator_fees_in_256_bits() {
    let vm_type = VMType::L2(FeeConfig {
        operator_fee_config: Some(OperatorFeeConfig {
            operator_fee_vault: Address::from_low_u64_be(0xfee),
            operator_fee_per_gas: u64::MAX,
        }),
        ..Default::default()
    });
    let price = |cap: U256| {
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            max_priority_fee_per_gas: U256::from(3),
            max_fee_per_gas: cap,
            ..Default::default()
        });
        calculate_gas_price_for_tx(&tx, 2, &vm_type).unwrap()
    };
    // Expected outcome: 3 + 2 + (2^64 - 1) = 2^64 + 4. Added as u64, the fees wrap to 1.
    assert_eq!(price(U256::MAX), two_pow_64() + 4);
    // The cap still bounds the price.
    assert_eq!(price(two_pow_64()), two_pow_64());
}
