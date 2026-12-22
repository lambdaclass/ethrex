//! Runs the `transaction_test` fixtures of frame transactions (EIP-8141). A case is one
//! encoded transaction with, per fork, either the hash, the sender and the intrinsic gas it
//! has, or the exception that makes it invalid whatever the block and the state are.
//!
//! The state and blockchain fixtures of the same transactions cannot check that verdict
//! alone: a client that accepts an invalid transaction still rejects the block holding it,
//! whose header commits to the rejection.

use super::levm_runner::{exception_is_expected, frame_decode_error_is_expected};
use crate::{
    deserialize::{
        deserialize_hex_bytes, deserialize_transaction_expected_exception, deserialize_u64_safe,
    },
    types::TransactionExpectedException,
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, ChainConfig, Code, CodeMetadata, Fork, FrameTransaction, Transaction},
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    EVMConfig, Environment,
    db::gen_db::GeneralizedDatabase,
    errors::VMError,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::{DynVmDatabase, EvmError, VmDatabase};
use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

#[derive(Debug, Deserialize)]
struct TransactionTest {
    #[serde(deserialize_with = "deserialize_hex_bytes")]
    txbytes: Bytes,
    /// Keyed by the name of the fork.
    result: BTreeMap<String, TransactionTestResult>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransactionTestResult {
    #[serde(
        default,
        deserialize_with = "deserialize_transaction_expected_exception"
    )]
    exception: Option<Vec<TransactionExpectedException>>,
    /// These describe a valid transaction, one without an `exception`.
    hash: Option<H256>,
    sender: Option<Address>,
    #[serde(deserialize_with = "deserialize_u64_safe")]
    intrinsic_gas: u64,
}

/// A state without accounts. A transaction whose fixture says it is invalid on its own must be
/// rejected before anything here is read, so any other rejection is one of another kind.
#[derive(Clone)]
struct EmptyState;

impl VmDatabase for EmptyState {
    fn get_account_state(&self, _: Address) -> Result<Option<AccountState>, EvmError> {
        Ok(None)
    }
    fn get_storage_slot(&self, _: Address, _: H256) -> Result<Option<U256>, EvmError> {
        Ok(None)
    }
    fn get_block_hash(&self, _: u64) -> Result<H256, EvmError> {
        Ok(H256::zero())
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(ChainConfig::default())
    }
    fn get_account_code(&self, _: H256) -> Result<Code, EvmError> {
        Ok(Code::default())
    }
    fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, EvmError> {
        Ok(CodeMetadata { length: 0 })
    }
}

/// The cases of the fixtures that ran.
#[derive(Debug, Default)]
pub struct TransactionTestSummary {
    /// Cases whose transaction the fixture says is valid.
    pub valid: usize,
    /// Cases whose transaction it says is invalid.
    pub invalid: usize,
    /// A line for each case, of either kind, that fails.
    pub failures: Vec<String>,
}

/// Runs every case of the fixtures under `dir`.
pub fn run_transaction_tests(dir: &Path) -> Result<TransactionTestSummary, String> {
    let mut summary = TransactionTestSummary::default();
    run_transaction_tests_in(dir, &mut summary)?;
    Ok(summary)
}

fn run_transaction_tests_in(
    dir: &Path,
    summary: &mut TransactionTestSummary,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|err| format!("{}: {err}", dir.display()))?
            .path();
        if path.is_dir() {
            run_transaction_tests_in(&path, summary)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let file = fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let tests: BTreeMap<String, TransactionTest> = serde_json::from_slice(&file)
                .map_err(|err| format!("{}: {err}", path.display()))?;
            for (name, test) in tests {
                if test.result.values().all(|fork| fork.exception.is_none()) {
                    summary.valid += 1;
                } else {
                    summary.invalid += 1;
                }
                if let Err(reason) = run_transaction_test(&test) {
                    summary.failures.push(format!("{name}: {reason}"));
                }
            }
        }
    }
    Ok(())
}

fn run_transaction_test(test: &TransactionTest) -> Result<(), String> {
    if test.result.is_empty() {
        return Err("no result to check".to_string());
    }
    for (fork, expected) in &test.result {
        // The fixtures name Hegota `Bogota`.
        if fork != "Bogota" {
            return Err(format!("no frame transactions at {fork}"));
        }
        match &expected.exception {
            None => ensure_valid(&test.txbytes, expected)?,
            Some(exceptions) => ensure_rejected(&test.txbytes, exceptions)?,
        }
    }
    Ok(())
}

fn ensure_valid(txbytes: &[u8], expected: &TransactionTestResult) -> Result<(), String> {
    let tx = Transaction::decode_canonical(txbytes).map_err(|err| format!("decoding: {err}"))?;
    let frame_tx = frame_transaction(&tx)?;
    frame_tx
        .validate_static_constraints()
        .map_err(|err| format!("static constraints: {err}"))?;
    let sender = tx
        .sender(&NativeCrypto)
        .map_err(|err| format!("sender: {err}"))?;
    let actual = (
        Some(tx.hash(&NativeCrypto)),
        Some(sender),
        frame_tx.intrinsic_gas(),
    );
    let expected = (expected.hash, expected.sender, expected.intrinsic_gas);
    if actual != expected {
        return Err(format!(
            "(hash, sender, intrinsic gas) are {actual:?}, not {expected:?}"
        ));
    }
    if tx.encode_canonical_to_vec() != txbytes {
        return Err("encodes to other bytes".to_string());
    }
    Ok(())
}

/// A transaction invalid on its own does not decode, or it decodes and fails both the static
/// constraints, which gate the mempool, and execution. The error of the decoder or of the
/// execution must be one the fixture expects.
fn ensure_rejected(
    txbytes: &[u8],
    exceptions: &[TransactionExpectedException],
) -> Result<(), String> {
    let tx = match Transaction::decode_canonical(txbytes) {
        Ok(tx) => tx,
        Err(error) => {
            return exceptions
                .iter()
                .any(|exception| frame_decode_error_is_expected(exception, &error))
                .then_some(())
                .ok_or_else(|| format!("decoding failed with {error}, not {exceptions:?}"));
        }
    };
    let frame_tx = frame_transaction(&tx)?;
    if frame_tx.validate_static_constraints().is_ok() {
        return Err(format!("the static constraints hold, not {exceptions:?}"));
    }
    // `Other` stands for every exception this crate does not name and matches any error, so
    // it cannot tell a rejection from the expected one.
    let named = exceptions
        .iter()
        .filter(|exception| !matches!(exception, TransactionExpectedException::Other))
        .cloned()
        .collect();
    match execute(&tx, frame_tx) {
        Err(error) if exception_is_expected(named, error.clone()) => Ok(()),
        result => Err(format!("executed to {result:?}, not {exceptions:?}")),
    }
}

fn frame_transaction(tx: &Transaction) -> Result<&FrameTransaction, String> {
    match tx {
        Transaction::FrameTransaction(frame_tx) => Ok(frame_tx),
        _ => Err("not a frame transaction".to_string()),
    }
}

fn execute(tx: &Transaction, frame_tx: &FrameTransaction) -> Result<(), VMError> {
    let env = Environment {
        origin: frame_tx.sender,
        gas_limit: tx.gas_limit(),
        config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
        chain_id: U256::from(1),
        tx_nonce: frame_tx.nonce,
        block_gas_limit: u64::MAX,
        ..Default::default()
    };
    let state: DynVmDatabase = Box::new(EmptyState);
    let mut db = GeneralizedDatabase::new(Arc::new(state));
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
    .map(|_| ())
}
