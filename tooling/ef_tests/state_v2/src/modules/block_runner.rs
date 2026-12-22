use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::get_total_blob_gas;
use ethrex_common::constants::DEFAULT_REQUESTS_HASH;
use ethrex_common::types::{
    Block, BlockBody, BlockHeader, Fork, Receipt, Transaction, bloom_from_logs,
    compute_receipts_root, compute_transactions_root,
};
use ethrex_common::{H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    errors::ExecutionReport,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::{backends::levm::LEVM, receipt_from_report};
use std::str::FromStr;
use std::sync::Arc;

thread_local! {
    /// Per-OS-thread merkleization pool, lazily built on first use. See the
    /// matching helper in `tooling/ef_tests/blockchain/test_runner.rs` for the
    /// reasoning; the merkle protocol requires exclusive ownership of its pool
    /// per concurrent caller, and keying by `thread_local!` provides that.
    static MERKLE_POOL: std::cell::OnceCell<Arc<rayon::ThreadPool>> =
        const { std::cell::OnceCell::new() };
}

fn merkle_pool() -> Arc<rayon::ThreadPool> {
    MERKLE_POOL.with(|cell| cell.get_or_init(Blockchain::build_merkle_pool).clone())
}

use crate::modules::types::TestCase;
use crate::modules::{
    error::RunnerError,
    runner::{get_tx_from_test_case, get_vm_env_for_test},
    types::{Test, header_u64},
    utils::{load_initial_state, required},
};

pub async fn run_tests(tests: Vec<Test>) -> Result<(), RunnerError> {
    // Fusaka EIPs that block-mode supports; mirrors the allowlist in runner.rs.
    // TODO: drop once all Fusaka EIPs land.
    let fusaka_eips_to_test: Vec<&str> =
        vec!["eip-7594", "eip-7939", "eip-7918", "eip-7892", "eip-7883"];

    for test in &tests {
        // Apply the same gating runner.rs uses so we don't unconditionally run
        // every Osaka fixture in block mode. Fixtures without `_info` (e.g.
        // goevmlab-generated) bypass the filter — we can't read the EIP list,
        // so silently dropping them would be wrong.
        if test.path.to_str().unwrap().contains("osaka")
            && let Some(spec) = test
                ._info
                .as_ref()
                .and_then(|info| info.reference_spec.as_deref())
            && !fusaka_eips_to_test.iter().any(|eip| spec.contains(eip))
        {
            continue;
        }

        println!("Running test group: {}", test.name);
        for test_case in &test.test_cases {
            let res = run_test(test, test_case).await;
            if let Err(e) = res {
                println!("Error: {:?}", e);
            }
        }
    }

    Ok(())
}

/// The receipts of the block holding only `tx`, which executed into `report`, and the
/// gas its header accounts for. The receipt is the one block execution gives the
/// transaction (see [`receipt_from_report`]): its cumulative gas is the post-refund gas
/// spent, and an EIP-8141 frame transaction's holds its payer and per-frame receipts,
/// which its receipt trie value commits to.
///
/// EIP-8037: the header's gas is the larger of the block's regular gas and state gas, as
/// in `LEVM::execute_block`, while the report's `gas_used` is their sum. Before Amsterdam
/// there is no state gas and both are the same.
fn block_receipts(tx: &Transaction, report: &ExecutionReport) -> (Vec<Receipt>, u64) {
    let state_gas = report.state_gas_used;
    let regular_gas = report.gas_used.saturating_sub(state_gas);
    (
        vec![receipt_from_report(tx, report, report.gas_spent)],
        regular_gas.max(state_gas),
    )
}

/// The hash of the EIP-7928 access list that executing `block`, whose header does not hold
/// it yet, on the test's pre-state records, the block's system calls included. A block that
/// fails to execute records none and gets the zero hash: its import fails as well, on what
/// the execution failed on.
async fn block_access_list_hash(
    test: &Test,
    fork: &Fork,
    block: &Block,
) -> Result<H256, RunnerError> {
    let (mut db, ..) = load_initial_state(test, fork, false).await?;
    Ok(
        match LEVM::execute_block(block, &mut db, VMType::L1, &NativeCrypto, None) {
            Ok((_, Some(access_list))) => access_list.compute_hash(&NativeCrypto),
            _ => H256::zero(),
        },
    )
}

pub async fn run_test(test: &Test, test_case: &TestCase) -> Result<(), RunnerError> {
    // 1. We need to do a pre-execution with LEVM because we need to know gas used and generate receipts for the block header.
    let env = get_vm_env_for_test(test.env, test_case)?;
    let tx = get_tx_from_test_case(test_case).await?;
    let tracer = LevmCallTracer::disabled();

    let (mut db, initial_block_hash, store, _genesis) =
        load_initial_state(test, &test_case.fork, false).await?;
    let mut vm = VM::new(
        env.clone(),
        &mut db,
        &tx,
        tracer,
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .map_err(RunnerError::VMError)?;
    let execution_result = vm.execute();

    let (receipts, gas_used) = match execution_result {
        Ok(report) => block_receipts(&tx, &report),
        Err(e) => {
            if test_case.post.expected_exceptions.is_some() {
                (vec![], 0)
            } else {
                return Err(RunnerError::Custom(format!("Internal error {e}")));
            }
        }
    };

    // 2. Set up Block Body and Block Header

    let transactions = vec![tx.clone()];
    let computed_tx_root = compute_transactions_root(&transactions, &ethrex_crypto::NativeCrypto)
        .map_err(|e| RunnerError::Custom(format!("transactions root: {e}")))?;
    let fork = test_case.fork;
    // Withdrawals start at Shanghai (EIP-4895): a pre-Shanghai block has neither
    // withdrawals nor a withdrawals root; from Shanghai on it has an empty list,
    // whose root is the empty trie's.
    let shanghai = fork >= Fork::Shanghai;
    let body = BlockBody {
        transactions,
        withdrawals: shanghai.then(Vec::new),
        ..Default::default()
    };
    let withdrawals_root = shanghai.then(|| {
        H256::from_str("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421")
            .unwrap()
    });
    let logs: Vec<_> = receipts
        .iter()
        .flat_map(|r| r.logs.iter().cloned())
        .collect();
    let logs_bloom = bloom_from_logs(&logs, &ethrex_crypto::NativeCrypto);
    // These variables are Some or None depending on the fork.
    // So they could be specified in the test but if the fork is e.g. Paris we should set them to None despite that.
    // Otherwise it will fail block header validations
    let (excess_blob_gas, blob_gas_used, parent_beacon_block_root, requests_hash) = if fork
        >= Fork::Cancun
    {
        let blob_gas_used = match &tx {
            Transaction::EIP4844Transaction(blob_tx) => Some(get_total_blob_gas(blob_tx) as u64),
            Transaction::FrameTransaction(frame_tx) => Some(frame_tx.blob_gas()),
            _ => Some(0),
        };

        let excess_blob_gas = Some(header_u64(
            "currentExcessBlobGas",
            test.env.current_excess_blob_gas.unwrap_or_default(),
        )?);
        let parent_beacon_block_root = Some(H256::zero());
        // Prague added requests; the forks after it inherit the same mechanism.
        let requests_hash = (fork >= Fork::Prague).then_some(*DEFAULT_REQUESTS_HASH);
        (
            excess_blob_gas,
            blob_gas_used,
            parent_beacon_block_root,
            requests_hash,
        )
    } else {
        (None, None, None, None)
    };
    // Amsterdam added the slot number (EIP-7843) and the access list hash (EIP-7928) below.
    let amsterdam = fork >= Fork::Amsterdam;
    let slot_number = amsterdam
        .then(|| header_u64("slotNumber", test.env.slot_number.unwrap_or_default()))
        .transpose()?;

    let mut header = BlockHeader {
        hash: Default::default(), // It is initialized later with block.hash().
        parent_hash: initial_block_hash,
        ommers_hash: H256::from_str(
            "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        )
        .unwrap(),
        coinbase: test.env.current_coinbase,
        state_root: test_case.post.hash,
        transactions_root: computed_tx_root,
        receipts_root: compute_receipts_root(&receipts, &ethrex_crypto::NativeCrypto)
            .map_err(|e| RunnerError::Custom(format!("receipts root: {e}")))?,
        logs_bloom,
        difficulty: U256::zero(),
        number: 1, // In Ethereum state tests, the block being constructed is always the first block after genesis, which has block number 1.
        gas_limit: test.env.current_gas_limit,
        gas_used,
        timestamp: header_u64("currentTimestamp", test.env.current_timestamp)?,
        extra_data: Bytes::new(),
        prev_randao: test.env.current_random.unwrap_or_default(),
        nonce: 0,
        base_fee_per_gas: Some(header_u64(
            "currentBaseFee",
            required("currentBaseFee", test.env.current_base_fee)?,
        )?),
        withdrawals_root,
        blob_gas_used,
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash: None,
        slot_number,
        burned_fees: None,
    };
    if amsterdam {
        let block = Block::new(header.clone(), body.clone());
        header.block_access_list_hash = Some(block_access_list_hash(test, &fork, &block).await?);
    }
    let block = Block::new(header, body);

    // 3. Create Blockchain and add block.

    let blockchain = Blockchain::for_test_harness_with_pool(store, merkle_pool());

    let result = blockchain.add_block_pipeline(block, None);

    if let Err(err) = &result
        && test_case.post.expected_exceptions.is_none()
    {
        return Err(RunnerError::Custom(format!(
            "Execution failed but test didn't expect any error: {err}"
        )));
    }
    if test_case.post.expected_exceptions.is_some() && result.is_ok() {
        return Err(RunnerError::Custom(
            "Test expected an error but execution didn't fail.".to_string(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::{runner::needs_txbytes_validation, types::Tests};
    use ethrex_common::Address;
    use ethrex_common::types::{
        APPROVE_EXECUTION_AND_PAYMENT, FRAME_RECEIPT_STATUS_SUCCESS, Frame, FrameMode,
        FrameReceipt, FrameTransaction, GenesisAccount, Log, TxType,
    };
    use ethrex_levm::errors::{TxResult, VMError};
    use ethrex_vm::system_contracts::{
        AMSTERDAM_REQUEST_PREDEPLOYS, HEGOTA_REQUEST_PREDEPLOYS, PRAGUE_SYSTEM_CONTRACTS,
    };

    /// A frame transaction in a state test's block gets the receipt block execution
    /// gives it: its payer, its per-frame receipts in frame order and the post-refund
    /// gas spent, so the receipts root is the one execution commits to. The header gets
    /// the gas the block accounts for, the larger of the regular and the state gas.
    #[test]
    fn a_frame_transaction_gets_the_receipt_block_execution_gives_it() {
        let tx = Transaction::FrameTransaction(FrameTransaction::default());
        let payer = Address::from_low_u64_be(0xAA);
        let log = |n: u8| Log {
            address: Address::from_low_u64_be(n.into()),
            topics: vec![H256::from_low_u64_be(n.into())],
            data: Bytes::from(vec![n]),
        };
        let report = ExecutionReport {
            result: TxResult::Revert(VMError::RevertOpcode),
            gas_used: 90_000,
            gas_spent: 70_000,
            gas_refunded: 20_000,
            state_gas_used: 25_000,
            output: Bytes::new(),
            logs: vec![log(1), log(2)],
            payer_address: Some(payer),
            frame_results: Some(vec![
                (1, 30_000, 25_000, vec![log(1), log(2)]),
                (0, 35_000, 0, vec![]),
            ]),
        };

        let (receipts, header_gas_used) = block_receipts(&tx, &report);

        let mut expected = Receipt::new(TxType::Frame, false, 70_000, vec![log(1), log(2)]);
        expected.payer = Some(payer);
        expected.frame_receipts = Some(vec![
            FrameReceipt {
                status: 1,
                gas_used: 30_000,
                state_gas_used: 25_000,
                logs: vec![log(1), log(2)],
            },
            FrameReceipt {
                status: 0,
                gas_used: 35_000,
                state_gas_used: 0,
                logs: vec![],
            },
        ]);
        assert_eq!(receipts, vec![expected.clone()]);
        assert_eq!(header_gas_used, 65_000);
        assert_eq!(
            compute_receipts_root(&receipts, &NativeCrypto).unwrap(),
            compute_receipts_root(&[expected], &NativeCrypto).unwrap()
        );
        // The state gas is the header's when it is the larger.
        let report = ExecutionReport {
            state_gas_used: 60_000,
            ..report
        };
        assert_eq!(block_receipts(&tx, &report).1, 60_000);
    }

    const SENDER: Address = Address::repeat_byte(0x51);
    const STORER: Address = Address::repeat_byte(0x52);

    /// A Hegota state test of one frame transaction: a VERIFY frame whose sender approves
    /// execution and payment, then a SENDER frame that calls `STORER`, which writes a new
    /// storage slot, charged both execution and state gas. The post-state root is left zero.
    fn frame_fixture(fork: &str) -> Test {
        let tx = Transaction::FrameTransaction(FrameTransaction {
            chain_id: U256::one(),
            sender: SENDER,
            frames: vec![
                Frame {
                    mode: u8::from(FrameMode::Verify),
                    flags: APPROVE_EXECUTION_AND_PAYMENT,
                    target: SENDER,
                    gas_limit: 50_000,
                    ..Default::default()
                },
                Frame {
                    mode: u8::from(FrameMode::Sender),
                    target: STORER,
                    gas_limit: 100_000,
                    state_gas_limit: 1_000_000,
                    ..Default::default()
                },
            ],
            max_fee: U256::from(10).pow(18.into()),
            max_priority_fee_per_gas: U256::one(),
            ..Default::default()
        });
        let account = |balance: &str, code: &str| {
            serde_json::json!({
                "balance": balance, "code": code, "nonce": "0x0", "storage": {},
            })
        };
        let mut pre = serde_json::Map::new();
        // APPROVE of the scope 3, both.
        pre.insert(
            format!("{SENDER:#x}"),
            account("0x56bc75e2d63100000", "0x600360006000aa00"),
        );
        // SSTORE(0, 1).
        pre.insert(format!("{STORER:#x}"), account("0x0", "0x60015f5500"));
        // A block is invalid without code at the request predeploys: here it makes none.
        for predeploy in PRAGUE_SYSTEM_CONTRACTS
            .iter()
            .chain(&AMSTERDAM_REQUEST_PREDEPLOYS)
            .chain(&HEGOTA_REQUEST_PREDEPLOYS)
        {
            pre.insert(format!("{:#x}", predeploy.address), account("0x0", "0x00"));
        }
        let fixture = serde_json::json!({"frames": {
            "env": {
                "currentCoinbase": "0x2adc25665018aa1fe0e6bc666dac8fc2697ff9ba",
                "currentDifficulty": "0x0",
                "currentRandom": H256::zero(),
                "currentGasLimit": "0x1c9c380",
                "currentNumber": "0x1",
                "currentTimestamp": "0x3e8",
                "currentBaseFee": "0x7",
                "currentExcessBlobGas": "0x0",
            },
            "pre": pre,
            "transaction": {
                "nonce": "0x0",
                "gasLimit": [format!("{:#x}", tx.gas_limit())],
                "to": STORER,
                "value": ["0x0"],
                "data": ["0x"],
                "sender": SENDER,
                "maxPriorityFeePerGas": "0x1",
                "frames": [],
            },
            "post": {fork: [{
                "hash": H256::zero(),
                "logs": H256::zero(),
                "indexes": {"data": 0, "gas": 0, "value": 0},
                "txbytes": format!("0x{}", hex::encode(tx.encode_canonical_to_vec())),
            }]},
        }});
        let mut tests: Tests = serde_json::from_value(fixture).expect("the fixture parses");
        tests.0.remove(0)
    }

    /// A frame transaction using both execution and state gas runs in a block at Hegota:
    /// the header the runner builds, its gas the larger of the two and not their sum, its
    /// receipts root over the frame receipt's SSZ root and its access list hash, is the one
    /// block execution validates. A wrong post-state root still fails it.
    #[tokio::test]
    async fn a_frame_transaction_with_execution_and_state_gas_runs_in_a_block() {
        for fork in ["Hegota", "Bogota"] {
            let test = frame_fixture(fork);
            let [test_case] = test.test_cases.as_slice() else {
                panic!("{fork}: {} test cases", test.test_cases.len());
            };
            assert_eq!(test_case.fork, Fork::Hegota);
            // It is executed, and judged by its `txbytes` alone only when they do not decode.
            assert!(!needs_txbytes_validation(test_case));
            let mut undecodable = test_case.clone();
            undecodable.tx_bytes.truncate(2);
            assert!(needs_txbytes_validation(&undecodable));

            let (mut db, _, _, genesis) = load_initial_state(&test, &test_case.fork, false)
                .await
                .unwrap();
            let env = get_vm_env_for_test(test.env, test_case).unwrap();
            let tx = get_tx_from_test_case(test_case).await.unwrap();
            let report = VM::new(
                env,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap()
            .execute()
            .unwrap();
            let frames = report.frame_results.clone().expect("per-frame results");
            assert_eq!(frames.len(), 2);
            assert!(
                frames
                    .iter()
                    .all(|(status, ..)| *status == FRAME_RECEIPT_STATUS_SUCCESS),
                "{frames:?}"
            );
            let state_gas = report.state_gas_used;
            let regular_gas = report.gas_used - state_gas;
            assert!(state_gas > 0 && regular_gas > 0, "{report:?}");
            let (_, header_gas) = block_receipts(&tx, &report);
            assert_eq!(header_gas, regular_gas.max(state_gas));
            assert!(header_gas < report.gas_used);

            // The state after the block, built as a genesis: the slot written, and the gas
            // spent paid by the sender, 7 wei a unit burned and 1 to the coinbase.
            let mut post = genesis;
            let sender = post.alloc.get_mut(&SENDER).unwrap();
            sender.nonce = 1;
            sender.balance -= U256::from(8 * report.gas_spent);
            let storer = post.alloc.get_mut(&STORER).unwrap();
            storer.storage.insert(U256::zero(), U256::one());
            post.alloc.insert(
                test.env.current_coinbase,
                GenesisAccount {
                    balance: report.gas_spent.into(),
                    code: Bytes::new(),
                    storage: Default::default(),
                    nonce: 0,
                },
            );

            let mut case = test_case.clone();
            let error = run_test(&test, &case).await.expect_err("a zero state root");
            assert!(format!("{error:?}").contains("State Root"), "{error:?}");
            case.post.hash = post.compute_state_root();
            run_test(&test, &case).await.unwrap();
        }
    }
}
