//! Integration test for native rollup deposit (L1→L2) and withdrawal (L2→L1) roundtrip.
//!
//! Requires the full 3-terminal setup already running:
//!   1. Start L1:      `make -C crates/l2 rm-db-l1 init-l1-native`
//!   2. Deploy:        `make -C crates/l2 deploy-l1-native`
//!   3. Start L2:      `make -C crates/l2 rm-db-l2 init-l2-native`
//!   4. Run this test: `cargo test -p ethrex-test --features l2 -- l2::native_rollup_bridge --nocapture`

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects
)]

use bytes::Bytes;
use ethrex_common::types::TxType;
use ethrex_common::{Address, U256};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use ethrex_l2_sdk::{
    build_generic_tx, calldata::encode_calldata, compile_contract, create_deploy,
    get_native_rollup_block_number, send_generic_transaction, wait_for_transaction_receipt,
};
use ethrex_rpc::clients::Overrides;
use ethrex_rpc::clients::eth::EthClient;
use ethrex_rpc::types::block_identifier::{BlockIdentifier, BlockTag};
use ethrex_rpc::types::receipt::RpcReceipt;
use reqwest::Url;
use secp256k1::SecretKey;
use std::time::Duration;

use super::utils::{read_env_file_by_config, workspace_root};

const L1_RPC_URL: &str = "http://localhost:8545";
const L2_RPC_URL: &str = "http://localhost:1729";

/// Pre-funded L1 account (from fixtures/keys/private_keys_l1.txt).
/// Must NOT be the same key used by the deployer/advancer (L1_PRIVATE_KEY in the Makefile).
const L1_PRIVATE_KEY: &str = "bcdf20249abf0ed6d944c0288fad489e33f66b3960d9e6229c1cd214ed3bbe31";

/// L2Bridge predeploy at 0x...fffd.
const L2_BRIDGE_ADDRESS: &str = "0x000000000000000000000000000000000000fffd";

/// EIP-7002 system contract, which takes withdrawal requests.
const WITHDRAWAL_REQUEST_CONTRACT: &str = "0x00000961Ef480Eb55e80D19ad83579A64c007002";

/// A fresh test account (not pre-funded on L2) — used to verify deposit lands.
const TEST_PRIVATE_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000042";

const ONE_ETH: u64 = 1_000_000_000_000_000_000;

/// Deposit ETH from L1 to L2, then withdraw a portion back to L1 with proof.
#[tokio::test]
async fn native_rollup_bridge_roundtrip() {
    read_env_file_by_config();
    let contract_address: Address = std::env::var("ETHREX_NATIVE_ROLLUP_CONTRACT_ADDRESS")
        .expect("ETHREX_NATIVE_ROLLUP_CONTRACT_ADDRESS not set — run `make -C crates/l2 deploy-l1-native` first")
        .parse()
        .expect("Invalid contract address");

    let l1_client = EthClient::new(Url::parse(L1_RPC_URL).unwrap()).unwrap();
    let l2_client = EthClient::new(Url::parse(L2_RPC_URL).unwrap()).unwrap();

    let l1_pk = SecretKey::from_slice(&hex::decode(L1_PRIVATE_KEY).unwrap()).unwrap();
    let l1_signer: Signer = LocalSigner::new(l1_pk).into();

    let test_pk = SecretKey::from_slice(&hex::decode(TEST_PRIVATE_KEY).unwrap()).unwrap();
    let test_signer: Signer = LocalSigner::new(test_pk).into();
    let test_address = test_signer.address();

    let l2_bridge: Address = L2_BRIDGE_ADDRESS.parse().unwrap();

    // ── Phase 1: Deposit 1 ETH from L1 to test account on L2 ───────────

    let deposit_amount = U256::from(ONE_ETH);

    let deposit_receipt = send_l1_message(
        &l1_client,
        &l1_signer,
        contract_address,
        test_address,
        test_address,
        105_000,
        Bytes::new(),
        deposit_amount,
    )
    .await;
    let deposit_tx_hash = deposit_receipt.tx_info.transaction_hash;
    println!(
        "Deposit tx {deposit_tx_hash:#x} confirmed on L1 at block {}",
        deposit_receipt.block_info.block_number
    );

    // Poll L2 balance until deposit arrives (timeout ~120s)
    let initial_balance = l2_client
        .get_balance(test_address, BlockIdentifier::Tag(BlockTag::Latest))
        .await
        .unwrap();
    println!("Test account {test_address:#x} initial L2 balance: {initial_balance}");

    let mut deposited = false;
    for i in 0..60 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let balance = l2_client
            .get_balance(test_address, BlockIdentifier::Tag(BlockTag::Latest))
            .await
            .unwrap();
        if balance >= initial_balance + deposit_amount {
            println!(
                "Deposit arrived on L2 after ~{}s, balance: {balance}",
                (i + 1) * 2
            );
            deposited = true;
            break;
        }
        if i % 10 == 0 {
            println!("Waiting for deposit... ({i}/60), current balance: {balance}");
        }
    }
    assert!(deposited, "Deposit did not arrive on L2 within timeout");

    // ── Phase 2: Withdraw 0.5 ETH from L2 back to L1 ───────────────────

    let l1_receiver = l1_signer.address();
    let l1_receiver_balance_before = l1_client
        .get_balance(l1_receiver, BlockIdentifier::Tag(BlockTag::Latest))
        .await
        .unwrap();

    let withdraw_amount = U256::from(ONE_ETH / 2);
    let withdraw_calldata = Bytes::from(
        encode_calldata("withdraw(address)", &[Value::Address(l1_receiver)])
            .expect("encode withdraw failed"),
    );

    let withdraw_tx = build_generic_tx(
        &l2_client,
        TxType::EIP1559,
        l2_bridge,
        test_address,
        withdraw_calldata,
        Overrides {
            value: Some(withdraw_amount),
            // EIP-8037 (Amsterdam+): storage writes cost cost_per_state_byte (1530)
            // per state byte, so withdraw()'s two SSTOREs alone are ~196k state gas.
            // 200k is a pre-EIP-8037 assumption and OOGs; give ample headroom.
            gas_limit: Some(1_500_000),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to build withdraw tx");

    let withdraw_tx_hash = send_generic_transaction(&l2_client, withdraw_tx, &test_signer)
        .await
        .expect("Failed to send withdraw tx");
    println!("Withdrawal tx sent on L2: {withdraw_tx_hash:#x}");

    let withdraw_receipt = wait_for_transaction_receipt(withdraw_tx_hash, &l2_client, 30)
        .await
        .expect("Withdrawal receipt not found on L2");
    assert!(
        withdraw_receipt.receipt.status,
        "Withdrawal tx reverted on L2"
    );
    let withdraw_l2_block = withdraw_receipt.block_info.block_number;
    println!("Withdrawal confirmed on L2 at block {withdraw_l2_block}");

    // ── Phase 3: Wait for L2 block to be committed to L1 ───────────────

    let block_number_calldata =
        Bytes::from(encode_calldata("blockNumber()", &[]).expect("encode blockNumber failed"));

    let mut advanced = false;
    for i in 0..180 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let result = l1_client
            .call(
                contract_address,
                block_number_calldata.clone(),
                Overrides::default(),
            )
            .await
            .unwrap();
        let result_bytes = hex::decode(result.trim_start_matches("0x")).unwrap();
        let advanced_block = U256::from_big_endian(&result_bytes);
        if advanced_block >= U256::from(withdraw_l2_block) {
            println!(
                "L2 block {withdraw_l2_block} advanced on L1 after ~{}s (L1 reports block {advanced_block})",
                (i + 1) * 2
            );
            advanced = true;
            break;
        }
        if i % 15 == 0 {
            println!(
                "Waiting for L2 block {withdraw_l2_block} to be advanced... ({i}/180), L1 at block {advanced_block}"
            );
        }
    }
    assert!(advanced, "L2 block was not advanced on L1 within timeout");

    // ── Phase 4: Get withdrawal proof from L2 RPC ───────────────────────

    let proof_response = reqwest::Client::new()
        .post(L2_RPC_URL)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "ethrex_getNativeWithdrawalProof",
            "params": [format!("{withdraw_tx_hash:#x}")],
            "id": 1
        }))
        .send()
        .await
        .expect("Failed to call ethrex_getNativeWithdrawalProof");

    let proof_json: serde_json::Value = proof_response.json().await.unwrap();
    println!("Withdrawal proof response: {proof_json}");

    let proof_result = &proof_json["result"];
    assert!(
        !proof_result.is_null(),
        "ethrex_getNativeWithdrawalProof returned null"
    );

    // Parse proof fields
    let proof_from: Address = proof_result["from"].as_str().unwrap().parse().unwrap();
    let proof_receiver: Address = proof_result["receiver"].as_str().unwrap().parse().unwrap();
    let proof_amount = U256::from_str_radix(
        proof_result["amount"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
        16,
    )
    .unwrap();
    let proof_message_id = U256::from_str_radix(
        proof_result["messageId"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
        16,
    )
    .unwrap();
    let proof_block_number = u64::from_str_radix(
        proof_result["blockNumber"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
        16,
    )
    .unwrap();
    let account_proof: Vec<Bytes> = proof_result["accountProof"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| Bytes::from(hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap()))
        .collect();
    let storage_proof: Vec<Bytes> = proof_result["storageProof"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| Bytes::from(hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap()))
        .collect();

    println!(
        "Proof: from={proof_from:#x}, receiver={proof_receiver:#x}, amount={proof_amount}, \
         messageId={proof_message_id}, blockNumber={proof_block_number}"
    );

    // ── Phase 5: Claim withdrawal on L1 ─────────────────────────────────

    let claim_calldata = Bytes::from(
        encode_calldata(
            "claimWithdrawal(address,address,uint256,uint256,uint256,bytes[],bytes[])",
            &[
                Value::Address(proof_from),
                Value::Address(proof_receiver),
                Value::Uint(proof_amount),
                Value::Uint(proof_message_id),
                Value::Uint(U256::from(proof_block_number)),
                Value::Array(
                    account_proof
                        .iter()
                        .map(|b| Value::Bytes(b.clone()))
                        .collect(),
                ),
                Value::Array(
                    storage_proof
                        .iter()
                        .map(|b| Value::Bytes(b.clone()))
                        .collect(),
                ),
            ],
        )
        .expect("encode claimWithdrawal failed"),
    );

    let claim_tx = build_generic_tx(
        &l1_client,
        TxType::EIP1559,
        contract_address,
        l1_signer.address(),
        claim_calldata,
        Overrides {
            // EIP-8037: claimWithdrawal does MPT-proof verification + a new-slot
            // SSTORE (claimedWithdrawals) + the ETH transfer; state pricing pushes
            // it well past 1M. Headroom for the target fork's gas model.
            gas_limit: Some(3_000_000),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to build claim tx");

    let claim_tx_hash = send_generic_transaction(&l1_client, claim_tx, &l1_signer)
        .await
        .expect("Failed to send claim tx");

    let claim_receipt = wait_for_transaction_receipt(claim_tx_hash, &l1_client, 30)
        .await
        .expect("Claim receipt not found");
    assert!(
        claim_receipt.receipt.status,
        "claimWithdrawal reverted on L1"
    );
    println!("Withdrawal claimed on L1! tx: {claim_tx_hash:#x}");

    // Verify L1 receiver got the ETH
    let l1_receiver_balance_after = l1_client
        .get_balance(l1_receiver, BlockIdentifier::Tag(BlockTag::Latest))
        .await
        .unwrap();
    println!(
        "L1 receiver balance: before={l1_receiver_balance_before}, after={l1_receiver_balance_after}"
    );

    // `l1_receiver_balance_before` was captured after the deposit already left the account
    // (Phase 1). The claim tx is sent from `l1_signer` = `l1_receiver`, so the receiver pays
    // claim gas. After a correct `claimWithdrawal`, the balance delta is:
    //   balance_after - balance_before = withdraw_amount - claim_gas
    //
    // Bound: assert balance_after >= balance_before + withdraw_amount - max_gas_cost.
    // A zero transfer yields balance_after ≈ balance_before - claim_gas, which FAILS this
    // assertion (since claim_gas << withdraw_amount when gas price is reasonable).
    // No deposit_amount slack: the receiver is not getting the deposit back here.
    let l1_gas_price = u64::try_from(l1_client.get_gas_price().await.unwrap()).unwrap();
    // 1_000_000 gas limit (claim tx) * gas_price * 2× safety margin
    let max_gas_cost = U256::from(1_000_000u64) * U256::from(l1_gas_price) * 2;
    assert!(
        l1_receiver_balance_after >= l1_receiver_balance_before + withdraw_amount - max_gas_cost,
        "L1 receiver did not receive withdrawal amount. Before: {l1_receiver_balance_before}, \
         After: {l1_receiver_balance_after}, Expected gain: ~{withdraw_amount}, \
         max_gas_cost: {max_gas_cost}"
    );

    // ── Phase 6: Counter contract demo via L1→L2 message ─────────────────

    // Deploy Counter on L2 using test_signer (has ETH from Phase 1 deposit)
    let counter_path = workspace_root().join("crates/l2/contracts/src/example");
    compile_contract(
        &counter_path,
        &counter_path.join("Counter.sol"),
        false,
        false,
        None,
        &[counter_path.as_path()],
        None,
    )
    .expect("Failed to compile Counter.sol");
    let counter_initcode = Bytes::from(
        hex::decode(
            String::from_utf8(
                std::fs::read(counter_path.join("solc_out/Counter.bin"))
                    .expect("Failed to read Counter.bin"),
            )
            .expect("Counter.bin is not valid UTF-8"),
        )
        .expect("Counter.bin is not valid hex"),
    );

    let (_deploy_tx_hash, counter_address) = create_deploy(
        &l2_client,
        &test_signer,
        counter_initcode,
        Overrides {
            // EIP-8037 code deposit is ~1530 gas/byte; give the Counter deploy headroom.
            gas_limit: Some(3_000_000),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to deploy Counter on L2");
    println!("Counter deployed on L2 at {counter_address:#x}");

    // Send an L1→L2 message calling counter.increment() (selector 0xd09de08a, payable)
    let increment_selector = Bytes::from(hex::decode("d09de08a").expect("Invalid selector hex"));

    // The L2 subcall gas limit. increment() performs a cold 0->1 SSTORE, which
    // under EIP-8037's state-gas model (~1530 gas/state-byte, Amsterdam+) costs
    // ~128k gas — far more than a plain ETH-transfer message. L2Bridge silently
    // swallows subcall failures (nonce stays in sync, the beneficiary can reclaim the
    // funds), so an under-budgeted message would leave the counter at 0 with no revert.
    let counter_msg_receipt = send_l1_message(
        &l1_client,
        &l1_signer,
        contract_address,
        counter_address,
        test_address,
        300_000,
        increment_selector,
        U256::zero(),
    )
    .await;
    let counter_msg_tx_hash = counter_msg_receipt.tx_info.transaction_hash;
    println!("Counter L1 message sent: {counter_msg_tx_hash:#x}");

    // Poll L2 counter.count() until it returns >= 1 (timeout ~120s)
    // selector for count() auto-getter: 0x06661abd
    let count_calldata = Bytes::from(hex::decode("06661abd").expect("Invalid count selector hex"));

    let mut counter_incremented = false;
    for i in 0..60 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let result = l2_client
            .call(
                counter_address,
                count_calldata.clone(),
                Overrides::default(),
            )
            .await
            .unwrap_or_default();
        let result_bytes = hex::decode(result.trim_start_matches("0x")).unwrap_or_default();
        if result_bytes.len() >= 32 {
            let count = U256::from_big_endian(&result_bytes[..32]);
            if count >= U256::from(1u64) {
                println!(
                    "Counter incremented via L1→L2 message after ~{}s, count={}",
                    (i + 1) * 2,
                    count
                );
                counter_incremented = true;
                break;
            }
        }
        if i % 10 == 0 {
            println!("Waiting for counter increment... ({i}/60)");
        }
    }
    assert!(
        counter_incremented,
        "Counter was not incremented via L1→L2 message within timeout"
    );

    let _ = std::fs::remove_dir_all(counter_path.join("solc_out"));

    // ── Phase 7: Reclaim the ETH of a message to a contract that cannot ──

    // A withdrawal request to the EIP-7002 system contract makes an execution request, which
    // the EXECUTE precompile rejects, so the message is processed without its call. The
    // contract cannot call the bridge, and the beneficiary of the message can.
    let refund_amount = U256::from(ONE_ETH / 4);
    let recoverable = async || {
        let calldata = encode_calldata(
            "recoverableBalance(address)",
            &[Value::Address(test_address)],
        )
        .expect("encode recoverableBalance failed");
        let result = l2_client
            .call(l2_bridge, Bytes::from(calldata), Overrides::default())
            .await
            .expect("Failed to read recoverableBalance");
        U256::from_str_radix(result.trim_start_matches("0x"), 16).unwrap()
    };
    let recoverable_before = recoverable().await;
    let system_contract: Address = WITHDRAWAL_REQUEST_CONTRACT.parse().unwrap();
    send_l1_message(
        &l1_client,
        &l1_signer,
        contract_address,
        system_contract,
        test_address,
        2_000_000,
        Bytes::from(vec![1; 56]),
        refund_amount,
    )
    .await;
    let mut kept = false;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if recoverable().await == recoverable_before + refund_amount {
            kept = true;
            break;
        }
    }
    assert!(kept, "The bridge did not keep the ETH for the beneficiary");

    let balance_of = async |address| {
        l2_client
            .get_balance(address, BlockIdentifier::Tag(BlockTag::Latest))
            .await
            .unwrap()
    };
    let bridge_before = balance_of(l2_bridge).await;
    let beneficiary_before = balance_of(test_address).await;
    let claim_tx = build_generic_tx(
        &l2_client,
        TxType::EIP1559,
        l2_bridge,
        test_address,
        Bytes::from(encode_calldata("claimRecoverable()", &[]).unwrap()),
        Overrides {
            gas_limit: Some(500_000),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to build claimRecoverable tx");
    let max_fee = U256::from(500_000) * claim_tx.max_fee_per_gas.unwrap();
    let claim_tx_hash = send_generic_transaction(&l2_client, claim_tx, &test_signer)
        .await
        .expect("Failed to send claimRecoverable tx");
    let claim_receipt = wait_for_transaction_receipt(claim_tx_hash, &l2_client, 30)
        .await
        .expect("claimRecoverable receipt not found on L2");
    assert!(claim_receipt.receipt.status, "claimRecoverable reverted");
    let claimed = recoverable_before + refund_amount;
    assert_eq!(recoverable().await, U256::zero());
    assert_eq!(bridge_before - balance_of(l2_bridge).await, claimed);
    assert!(balance_of(test_address).await >= beneficiary_before + claimed - max_fee);
    println!("Beneficiary reclaimed {claimed} wei from the L2 bridge: {claim_tx_hash:#x}");

    // The block with the message without its call, and the one with the claim, settle.
    let claim_l2_block = claim_receipt.block_info.block_number;
    let mut settled = false;
    for _ in 0..120 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let block = get_native_rollup_block_number(&l1_client, contract_address)
            .await
            .unwrap();
        if block >= claim_l2_block {
            settled = true;
            break;
        }
    }
    assert!(settled, "L2 block {claim_l2_block} was not settled");
}

/// Records an L1→L2 message in the rollup contract, and returns the receipt of its transaction.
#[allow(clippy::too_many_arguments)]
async fn send_l1_message(
    l1_client: &EthClient,
    signer: &Signer,
    contract_address: Address,
    to: Address,
    refund_to: Address,
    gas_limit: u64,
    data: Bytes,
    value: U256,
) -> RpcReceipt {
    let calldata = encode_calldata(
        "sendL1Message(address,address,uint256,bytes)",
        &[
            Value::Address(to),
            Value::Address(refund_to),
            Value::Uint(U256::from(gas_limit)),
            Value::Bytes(data),
        ],
    )
    .expect("encode sendL1Message failed");
    let tx = build_generic_tx(
        l1_client,
        TxType::EIP1559,
        contract_address,
        signer.address(),
        Bytes::from(calldata),
        Overrides {
            value: Some(value),
            // The contract burns the gas that the message asks for.
            gas_limit: Some(1_000_000 + gas_limit),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to build sendL1Message tx");
    let tx_hash = send_generic_transaction(l1_client, tx, signer)
        .await
        .expect("Failed to send sendL1Message tx");
    let receipt = wait_for_transaction_receipt(tx_hash, l1_client, 30)
        .await
        .expect("sendL1Message receipt not found");
    assert!(receipt.receipt.status, "sendL1Message reverted on L1");
    receipt
}
