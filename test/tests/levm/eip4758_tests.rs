//! Tests for EIP-4758: SENDALL
//!
//! From Hegota, opcode `0xff` sends the executing account's whole balance to the
//! beneficiary and halts, and deletes nothing: an account created earlier in the same
//! transaction keeps its nonce, code and storage. The EIP-6780 and EIP-8246 deletion
//! of such an account stays in force before Hegota.

use super::eip8246_tests::{
    BENEFICIARY, DEFAULT_BALANCE, FACTORY, SENDER, assert_transfer_log, contract_funded,
    create_then_call_bytecode, create_with_value_bytecode, eoa, execute_call,
    selfdestruct_bytecode, selfdestruct_init_code,
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256, constants::EMPTY_KECCAK_HASH, evm::calculate_create_address, types::Fork,
};
use ethrex_levm::db::gen_db::GeneralizedDatabase;

/// Init code that writes 1 to slot 0 and deploys `runtime`.
fn storing_init_code(runtime: &[u8]) -> Vec<u8> {
    const PREFIX_LEN: u8 = 14;
    let runtime_len = u8::try_from(runtime.len()).expect("short runtime");
    let mut code = vec![0x60, 0x01, 0x5f, 0x55]; // SSTORE(0, 1)
    code.extend_from_slice(&[0x60, runtime_len, 0x60, PREFIX_LEN, 0x5f, 0x39]); // CODECOPY(0, PREFIX_LEN, len)
    code.extend_from_slice(&[0x60, runtime_len, 0x5f, 0xf3]); // RETURN(0, len)
    assert_eq!(code.len(), usize::from(PREFIX_LEN));
    code.extend_from_slice(runtime);
    code
}

fn slot(db: &GeneralizedDatabase, address: Address, key: H256) -> U256 {
    db.current_accounts_state
        .get(&address)
        .and_then(|account| account.storage.get(&key).copied())
        .unwrap_or_default()
}

fn code(db: &mut GeneralizedDatabase, address: Address) -> Bytes {
    let code_hash = db.get_account(address).expect("account").info.code_hash;
    Bytes::copy_from_slice(db.get_code(code_hash).expect("code").code())
}

#[test]
fn sendall_from_an_account_created_in_the_transaction_deletes_nothing() {
    // The factory creates a child with 1,000 wei, whose constructor writes slot 0
    // and deploys `PUSH20 beneficiary; SENDALL`, then calls it. The balance moves
    // to the beneficiary either way; from Hegota the child keeps its nonce, code
    // and storage, while at Amsterdam EIP-6780 still clears them.
    let sender = Address::from_low_u64_be(SENDER);
    let factory = Address::from_low_u64_be(FACTORY);
    let beneficiary = Address::from_low_u64_be(BENEFICIARY);
    let child = calculate_create_address(factory, 1);
    let runtime = selfdestruct_bytecode(beneficiary);
    let create_value = U256::from(1_000);
    let factory_code =
        create_then_call_bytecode(&storing_init_code(&runtime), create_value, U256::zero());

    for fork in [Fork::Amsterdam, Fork::Hegota] {
        let (report, mut db) = execute_call(
            fork,
            vec![
                (sender, eoa(U256::from(DEFAULT_BALANCE))),
                (
                    factory,
                    contract_funded(U256::from(100_000), factory_code.clone(), 1),
                ),
                (beneficiary, eoa(U256::zero())),
            ],
            sender,
            factory,
            U256::zero(),
        );
        assert!(report.is_success(), "{fork:?}: {:?}", report.result);
        let beneficiary_balance = db
            .get_account(beneficiary)
            .expect("beneficiary")
            .info
            .balance;
        assert_eq!(beneficiary_balance, create_value, "{fork:?}: the sweep");
        let sweep_logs: Vec<_> = report
            .logs
            .iter()
            .filter(|log| log.topics.get(1) == Some(&H256::from(child)))
            .collect();
        assert_eq!(
            sweep_logs.len(),
            1,
            "{fork:?}: one transfer log out of the child"
        );
        assert_transfer_log(sweep_logs[0], child, beneficiary, create_value);

        let child_account = db.get_account(child).expect("child").clone();
        assert_eq!(child_account.info.balance, U256::zero(), "{fork:?}");
        if fork >= Fork::Hegota {
            assert_eq!(child_account.info.nonce, 1, "SENDALL reset the nonce");
            assert_eq!(code(&mut db, child), runtime, "SENDALL cleared the code");
            assert_eq!(
                slot(&db, child, H256::zero()),
                U256::one(),
                "SENDALL cleared the storage"
            );
        } else {
            assert_eq!(child_account.info.nonce, 0, "EIP-6780 kept the nonce");
            assert_eq!(child_account.info.code_hash, *EMPTY_KECCAK_HASH);
            assert_eq!(slot(&db, child, H256::zero()), U256::zero());
        }
    }
}

#[test]
fn initcode_sendall_to_itself_keeps_the_created_account_and_its_balance() {
    // The child's constructor sweeps to the child itself: no wei moves, no
    // transfer log is emitted, and the constructor halts with nothing to deploy.
    // From Hegota the account stays at nonce 1, so creating it again collides.
    let sender = Address::from_low_u64_be(SENDER);
    let factory = Address::from_low_u64_be(FACTORY);
    let child = calculate_create_address(factory, 1);
    let create_value = U256::from(5_000);
    let (report, mut db) = execute_call(
        Fork::Hegota,
        vec![
            (sender, eoa(U256::from(DEFAULT_BALANCE))),
            (
                factory,
                contract_funded(
                    U256::from(100_000),
                    create_with_value_bytecode(&selfdestruct_init_code(child), create_value),
                    1,
                ),
            ),
        ],
        sender,
        factory,
        U256::zero(),
    );
    assert!(report.is_success(), "{:?}", report.result);
    assert!(
        report
            .logs
            .iter()
            .all(|log| log.topics.get(1) != Some(&H256::from(child))),
        "a sweep to itself logged a transfer: {:?}",
        report.logs
    );
    let child_account = db.get_account(child).expect("child");
    assert_eq!(child_account.info.balance, create_value);
    assert_eq!(child_account.info.nonce, 1, "SENDALL reset the nonce");
    assert_eq!(child_account.info.code_hash, *EMPTY_KECCAK_HASH);
    assert!(child_account.create_would_collide());
}
