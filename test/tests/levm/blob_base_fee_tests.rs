//! A block whose blob base fee is past 256 bits, `Environment::base_blob_fee_per_gas` of
//! `None`. No transaction can pay for blobs in it, and `BLOBBASEFEE` ends it, as the word it
//! pushes cannot hold the fee. Everything else runs as in any block.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::SYSTEM_ADDRESS,
    types::{
        Account, AccountState, BlockHeader, ChainConfig, Code, CodeMetadata, EIP1559Transaction,
        EIP4844Transaction, Fork, Transaction, TxKind, blob_base_fee,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    db::{Database, gen_db::GeneralizedDatabase},
    environment::{EVMConfig, Environment},
    errors::{
        DatabaseError, ExceptionalHalt, ExecutionReport, InternalError, TxResult,
        TxValidationError, VMError,
    },
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::backends::levm::generic_system_contract_levm;
use rustc_hash::FxHashMap;
use std::sync::Arc;

use super::test_db::TestDatabase;

const SENDER: Address = Address::repeat_byte(0x11);
const CALLED: Address = Address::repeat_byte(0x22);
const READER: Address = Address::repeat_byte(0x33);

const STOP: u8 = 0x00;
const BLOBBASEFEE: u8 = 0x4a;
const PUSH0: u8 = 0x5f;
const STACK_LIMIT: usize = 1024;

fn account(balance: u64, code: Vec<u8>) -> Account {
    let code = Code::from_bytecode(Bytes::from(code), &NativeCrypto);
    Account::new(U256::from(balance), code, 0, FxHashMap::default())
}

/// Runs `tx`, sent to `CALLED` with `code`, in an Osaka block with `blob_base_fee`. `READER`
/// runs `BLOBBASEFEE`.
fn run_tx(
    tx: &Transaction,
    code: Vec<u8>,
    blob_base_fee: Option<U256>,
) -> Result<ExecutionReport, VMError> {
    let accounts = [
        (SENDER, account(u64::MAX, vec![])),
        (CALLED, account(0, code)),
        (READER, account(0, vec![BLOBBASEFEE, STOP])),
    ];
    let mut db = GeneralizedDatabase::new_with_account_state(
        Arc::new(TestDatabase::new()),
        accounts.into_iter().collect(),
    );
    let env = Environment {
        origin: SENDER,
        gas_limit: tx.gas_limit(),
        block_gas_limit: 30_000_000,
        config: EVMConfig::new(Fork::Osaka, EVMConfig::canonical_values(Fork::Osaka)),
        base_blob_fee_per_gas: blob_base_fee,
        tx_blob_hashes: tx.blob_versioned_hashes(),
        tx_max_fee_per_blob_gas: tx.max_fee_per_blob_gas(),
        ..Default::default()
    };
    VM::new(
        env,
        &mut db,
        tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )?
    .execute()
}

/// Runs `code` with `gas` past the intrinsic gas.
fn run(code: Vec<u8>, gas: u64, blob_base_fee: Option<U256>) -> Result<ExecutionReport, VMError> {
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        gas_limit: 21_000 + gas,
        to: TxKind::Call(CALLED),
        ..Default::default()
    });
    run_tx(&tx, code, blob_base_fee)
}

fn halts_with(result: Result<ExecutionReport, VMError>, expected: ExceptionalHalt) -> bool {
    matches!(
        result.map(|report| report.result),
        Ok(TxResult::Revert(VMError::ExceptionalHalt(halt))) if halt == expected
    )
}

fn ends_the_block(result: Result<ExecutionReport, VMError>) -> bool {
    matches!(
        result,
        Err(VMError::Internal(error)) if matches!(*error, InternalError::Overflow)
    )
}

/// `BLOBBASEFEE` pays its two gas, then ends the block, and only then would push.
#[test]
fn blobbasefee_charges_then_prices_then_pushes() {
    let fee = Some(U256::MAX);
    // BLOBBASEFEE PUSH0 MSTORE PUSH1 32 PUSH0 RETURN
    let returns_fee = vec![BLOBBASEFEE, PUSH0, 0x52, 0x60, 0x20, PUSH0, 0xf3];
    let report = run(returns_fee, 100, fee).expect("a fee of 256 bits");
    assert_eq!(report.output.as_ref(), [0xff; 32]);

    let reads = vec![BLOBBASEFEE, STOP];
    assert!(run(reads.clone(), 2, fee).expect("two gas").is_success());
    assert!(halts_with(
        run(reads.clone(), 1, fee),
        ExceptionalHalt::OutOfGas
    ));
    assert!(ends_the_block(run(reads.clone(), 2, None)));
    assert!(halts_with(run(reads, 1, None), ExceptionalHalt::OutOfGas));

    let mut on_a_full_stack = vec![PUSH0; STACK_LIMIT];
    on_a_full_stack.push(BLOBBASEFEE);
    let gas = 2 * (STACK_LIMIT as u64 + 1);
    assert!(halts_with(
        run(on_a_full_stack.clone(), gas, fee),
        ExceptionalHalt::StackOverflow
    ));
    assert!(ends_the_block(run(on_a_full_stack.clone(), gas, None)));
    assert!(halts_with(
        run(on_a_full_stack, gas - 1, None),
        ExceptionalHalt::OutOfGas
    ));
}

/// A call to a contract that runs `BLOBBASEFEE` does not fail as a call: it ends the block too.
#[test]
fn blobbasefee_ends_the_block_from_a_nested_call() {
    // PUSH0 five times, PUSH20 READER, GAS, CALL
    let mut code = vec![PUSH0; 5];
    code.push(0x73);
    code.extend(READER.as_bytes());
    code.extend([0x5a, 0xf1, STOP]);
    let report = run(code.clone(), 100_000, Some(U256::one())).expect("a fee");
    assert!(report.is_success());
    assert!(ends_the_block(run(code, 100_000, None)));
}

#[test]
fn only_blob_transactions_need_a_blob_base_fee() {
    let report = run(vec![PUSH0, STOP], 100, None).expect("an ordinary transaction");
    assert!(report.is_success());

    let mut blob_hash = H256::repeat_byte(0x44);
    blob_hash.0[0] = 1;
    let blob_tx = |max_fee_per_blob_gas| {
        Transaction::EIP4844Transaction(EIP4844Transaction {
            gas: 100_000,
            to: CALLED,
            max_fee_per_blob_gas,
            blob_versioned_hashes: vec![blob_hash],
            ..Default::default()
        })
    };
    let affordable = blob_tx(U256::from(1_000));
    let report = run_tx(&affordable, vec![STOP], Some(U256::from(1_000))).expect("a fee it pays");
    assert!(report.is_success());
    for fee in [Some(U256::from(1_001)), None] {
        let result = run_tx(&affordable, vec![STOP], fee);
        assert!(
            matches!(
                &result,
                Err(VMError::TxValidation(error)) if matches!(
                    **error,
                    TxValidationError::InsufficientMaxFeePerBlobGas { base_fee_per_blob_gas, .. }
                        if base_fee_per_blob_gas == fee.unwrap_or(U256::MAX)
                )
            ),
            "{fee:?}: {result:?}"
        );
    }
}

/// [`TestDatabase`] on a chain at Osaka from genesis.
struct OsakaDatabase(TestDatabase);

impl Database for OsakaDatabase {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.0.get_account_state(address)
    }
    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        self.0.get_storage_value(address, key)
    }
    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
        self.0.get_block_hash(block_number)
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(osaka_config())
    }
    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        self.0.get_account_code(code_hash)
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        self.0.get_code_metadata(code_hash)
    }
}

fn osaka_config() -> ChainConfig {
    ChainConfig {
        shanghai_time: Some(0),
        cancun_time: Some(0),
        prague_time: Some(0),
        osaka_time: Some(0),
        ..Default::default()
    }
}

/// A system contract reads the blob base fee of its block, as a transaction does.
#[test]
fn system_calls_have_the_blob_base_fee_of_the_block() {
    // BLOBBASEFEE PUSH0 MSTORE PUSH1 32 PUSH0 RETURN
    let returns_fee = vec![BLOBBASEFEE, PUSH0, 0x52, 0x60, 0x20, PUSH0, 0xf3];
    for (excess_blob_gas, fits) in [
        (Some(0), true),
        (Some(100_000_000), true),
        (Some(800_000_000), true),
        (Some(u64::MAX), false),
    ] {
        let header = BlockHeader {
            excess_blob_gas,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let mut db = GeneralizedDatabase::new_with_account_state(
            Arc::new(OsakaDatabase(TestDatabase::new())),
            [(READER, account(0, returns_fee.clone()))]
                .into_iter()
                .collect(),
        );
        let result = generic_system_contract_levm(
            &header,
            Bytes::new(),
            &mut db,
            READER,
            SYSTEM_ADDRESS,
            VMType::L1,
            &NativeCrypto,
        );
        let fee = blob_base_fee(&header, &osaka_config());
        assert_eq!(fee.is_some(), fits, "{excess_blob_gas:?}");
        match fee {
            Some(fee) => {
                let output = result.expect("a fee of 256 bits").output;
                assert_eq!(U256::from_big_endian(&output), fee, "{excess_blob_gas:?}");
            }
            None => assert!(result.is_err(), "{excess_blob_gas:?}"),
        }
    }
}
