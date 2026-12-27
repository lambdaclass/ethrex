use crate::sequencer::errors::BlockProducerError;
use ethrex_blockchain::{
    Blockchain,
    constants::TX_GAS_COST,
    payload::{
        PayloadBuildContext, PayloadBuildResult, TransactionQueue, apply_plain_transaction,
        is_deterministic_invalid,
    },
};
use ethrex_common::NativeCrypto;
use ethrex_common::{
    U256,
    types::{
        Block, EIP1559_DEFAULT_SERIALIZED_LENGTH, SAFE_BYTES_PER_BLOB, Transaction,
        fee_config::FeeConfig,
    },
};
use ethrex_l2_common::{
    messages::get_block_l2_out_messages, privileged_transactions::PRIVILEGED_TX_BUDGET,
};
use ethrex_levm::vm::VMType;
use ethrex_metrics::metrics;
#[cfg(feature = "metrics")]
use ethrex_metrics::{
    blocks::METRICS_BLOCKS,
    transactions::{METRICS_TX, MetricsTxType},
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::Store;
use ethrex_vm::check_2d_gas_allowance;
use std::sync::Arc;
use std::{
    collections::{HashMap, HashSet},
    ops::Div,
};
use tokio::time::Instant;
use tracing::debug;

/// L2 payload builder
/// Completes the payload building process, return the block value
/// Same as `blockchain::build_payload` without applying system operations and using a different `fill_transactions`
///
/// The transactions of the block stay in the pool, and `privileged_nonces` advances past its
/// privileged transactions: the caller removes the first and keeps the second only once the
/// block is canonical, so a block that fails before that leaves both as they were.
///
/// Also returns the fee config that the transactions were executed with. The one of `blockchain` can
/// have changed since: the L1 watcher updates it at any time.
pub async fn build_payload(
    blockchain: Arc<Blockchain>,
    payload: Block,
    store: &Store,
    privileged_nonces: &mut HashMap<u64, Option<u64>>,
    block_gas_limit: u64,
    registered_chains: Vec<U256>,
) -> Result<(PayloadBuildResult, FeeConfig), BlockProducerError> {
    let since = Instant::now();
    let gas_limit = payload.header.gas_limit;

    debug!("Building payload");
    let mut context = PayloadBuildContext::new(payload, store, &blockchain.options.r#type)?;

    fill_transactions(
        blockchain.clone(),
        &mut context,
        store,
        privileged_nonces,
        block_gas_limit,
        registered_chains,
    )
    .await?;
    blockchain.finalize_payload(&mut context)?;

    let interval = Instant::now().duration_since(since).as_millis();
    // TODO: expose as a proper metric
    tracing::info!("[METRIC] BUILDING PAYLOAD TOOK: {interval} ms");
    #[allow(clippy::as_conversions)]
    if let Some(gas_used) = gas_limit.checked_sub(context.remaining_gas) {
        let as_gigas = (gas_used as f64).div(10_f64.powf(9_f64));

        if interval != 0 {
            let throughput = (as_gigas) / (interval as f64) * 1000_f64;
            // TODO: expose as a proper metric
            tracing::info!(
                "[METRIC] BLOCK BUILDING THROUGHPUT: {throughput} Gigagas/s TIME SPENT: {interval} msecs"
            );
            metrics!(METRICS_BLOCKS.set_latest_gigagas(throughput));
        } else {
            metrics!(METRICS_BLOCKS.set_latest_gigagas(0_f64));
        }
    }

    metrics!(
        #[allow(clippy::as_conversions)]
        METRICS_BLOCKS.set_latest_block_gas_limit(gas_limit as f64);
        // L2 does not allow for blob transactions so the blob pool can be ignored
        let (tx_pool_size, _blob_pool_size) = blockchain
            .mempool
            .get_mempool_size()
            .inspect_err(|e| tracing::error!("Failed to get metrics for: mempool size {}", e.to_string()))
            .unwrap_or((0_u64, 0_u64));
        let _ = METRICS_TX
            .set_mempool_tx_count(tx_pool_size, false)
            .inspect_err(|e| tracing::error!("Failed to set metrics for: blob tx mempool size {}", e.to_string()));
    );

    let VMType::L2(fee_config) = context.vm.vm_type else {
        return Err(BlockProducerError::Custom("invalid VM type".to_string()));
    };
    Ok((context.into(), fee_config))
}

/// Bytes the committer adds around a block in the batch blob that the running
/// size in `fill_transactions` does not see: the 8-byte block count that opens
/// the batch, the growth of the transactions list and block list RLP prefixes as
/// the block fills (up to 3 bytes), and the growth of the header's `gas_used`
/// from the single byte of zero to up to 9 bytes. Without this margin a block
/// could end a few bytes over the blob and the committer, which cannot split a
/// block, would never commit it.
const BLOB_FRAMING_MARGIN: usize = 8 + 3 + 9;

/// Same as `blockchain::fill_transactions` but enforces that the block encoded size,
/// plus the framing the committer adds around it in the batch blob, does not
/// exceed `SAFE_BYTES_PER_BLOB`.
/// Also, uses a configured `block_gas_limit` to limit the gas used in the block,
/// which can be lower than the block gas limit specified in the payload header.
/// The transactions it includes stay in the pool: the block producer removes them once the
/// block is canonical. One that would take the block access list past the EIP-7928 item cap is
/// taken back, and stays in the pool for a later block.
pub async fn fill_transactions(
    blockchain: Arc<Blockchain>,
    context: &mut PayloadBuildContext,
    store: &Store,
    privileged_nonces: &mut HashMap<u64, Option<u64>>,
    configured_block_gas_limit: u64,
    registered_chains: Vec<U256>,
) -> Result<(), BlockProducerError> {
    let mut privileged_tx_count = 0;
    // Source chains with a privileged transaction taken back: their later ones wait for it.
    let mut held_back_chains = HashSet::new();
    let VMType::L2(fee_config) = context.vm.vm_type else {
        return Err(BlockProducerError::Custom("invalid VM type".to_string()));
    };
    let mut acc_encoded_size = context.payload.length() + BLOB_FRAMING_MARGIN;
    let fee_config_len = fee_config.to_vec().len();
    let chain_config = store.get_chain_config();
    let chain_id = chain_config.chain_id;

    // EIP-8037 (Amsterdam+): the tx inclusion check enforces a 2D budget per
    // tx so a transaction's worst-case contribution in either dimension fits
    // in the remaining block budget. Gate on the block's timestamp and apply
    // in the inclusion loop below; the L2 builder uses
    // `configured_block_gas_limit` (possibly tighter than
    // `payload.header.gas_limit`) as the limit, keeping L2 tighter than L1.
    let is_amsterdam = chain_config.is_amsterdam_activated(context.payload.header.timestamp);

    debug!("Fetching transactions from mempool");
    // Fetch mempool transactions
    let latest_block_number = store.get_latest_block_number()?;
    let mut txs = fetch_mempool_transactions(blockchain.as_ref(), context)?;

    // Execute and add transactions to payload (if suitable)
    loop {
        // Check if we have enough gas to run more transactions
        if context.remaining_gas < TX_GAS_COST {
            debug!("No more gas to run transactions");
            break;
        };

        // Check if we have enough gas to run more transactions within the configured block_gas_limit
        if context.gas_used() + TX_GAS_COST >= configured_block_gas_limit {
            debug!("No more gas to run transactions");
            break;
        }

        // Check if we have enough blob space to run more transactions
        if acc_encoded_size + fee_config_len + EIP1559_DEFAULT_SERIALIZED_LENGTH
            > SAFE_BYTES_PER_BLOB
        {
            debug!("No more blob space to run transactions");
            break;
        };

        // Fetch the next transaction
        let Some(head_tx) = txs.peek() else {
            break;
        };

        // Check if we have enough gas to run the transaction
        if context.remaining_gas < head_tx.tx.gas_limit() {
            debug!(
                "Skipping transaction: {}, no gas left",
                head_tx.tx.hash(&NativeCrypto)
            );
            // We don't have enough gas left for the transaction, so we skip all txs from this account
            txs.pop();
            continue;
        }

        // Check if we have enough gas to run the transaction within the configured block_gas_limit
        if context.gas_used() + head_tx.tx.gas_limit() >= configured_block_gas_limit {
            debug!(
                "Skipping transaction: {}, no gas left",
                head_tx.tx.hash(&NativeCrypto)
            );
            // We don't have enough gas left for the transaction, so we skip all txs from this account
            txs.pop();
            continue;
        }

        // Check if we have enough blob space to add this transaction
        let tx: Transaction = head_tx.clone().into();
        let tx_size = tx.length();
        if acc_encoded_size + fee_config_len + tx_size > SAFE_BYTES_PER_BLOB {
            debug!("No more blob space to run transactions");
            break;
        };

        if let Transaction::PrivilegedL2Transaction(privileged_tx) = &head_tx.clone().into() {
            if privileged_tx_count >= PRIVILEGED_TX_BUDGET {
                debug!("Ran out of space for privileged transactions");
                txs.pop();
                continue;
            }
            let id = head_tx.nonce();
            let entry = privileged_nonces
                .entry(privileged_tx.chain_id)
                .or_insert(None);
            if held_back_chains.contains(&privileged_tx.chain_id)
                || (*entry).is_some_and(|last_nonce| id != last_nonce + 1)
            {
                debug!("Ignoring out-of-order privileged transaction");
                txs.pop();
                continue;
            }
        }

        // TODO: maybe fetch hash too when filtering mempool so we don't have to compute it here (we can do this in the same refactor as adding timestamp)
        let tx_hash = head_tx.tx.hash(&NativeCrypto);

        // Check whether the tx is replay-protected
        if head_tx.tx.protected() && !chain_config.is_eip155_activated(context.block_number()) {
            // Ignore replay protected tx & all txs from the sender
            // Pull transaction from the mempool
            debug!("Ignoring replay-protected transaction: {}", tx_hash);
            txs.pop();
            blockchain.remove_transaction_from_pool(&tx_hash)?;
            continue;
        }

        let maybe_sender_acc_info = store
            .get_account_info(latest_block_number, head_tx.tx.sender())
            .await?;

        if maybe_sender_acc_info.is_some_and(|acc_info| head_tx.nonce() < acc_info.nonce)
            && !head_tx.is_privileged()
        {
            debug!("Removing transaction with nonce too low from mempool: {tx_hash:#x}");
            txs.pop();
            blockchain.remove_transaction_from_pool(&tx_hash)?;
            continue;
        }

        // EIP-8037 (Amsterdam+, PR #2703): per-tx 2D inclusion check against
        // running block totals, using the L2-configured block gas limit
        // (which may be tighter than the header's). Must run BEFORE we touch
        // the BAL recorder so a rejected tx doesn't leave a sender/recipient
        // touch in the BAL.
        if is_amsterdam
            && let Err(e) = check_2d_gas_allowance(
                &head_tx.tx,
                context.block_regular_gas_used,
                context.block_state_gas_used,
                configured_block_gas_limit,
            )
        {
            debug!("Skipping tx {tx_hash:#x}: fails 2D inclusion check: {e}");
            txs.pop();
            continue;
        }

        // Set BAL index for this transaction (1-indexed per EIP-7928)
        let tx_index =
            u32::try_from(context.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
        context.vm.set_bal_index(tx_index);

        // EIP-7928: tx-level BAL checkpoint before any touches. Taken AFTER
        // set_bal_index (which flushes the previous committed tx's net-zero
        // filter) but BEFORE this tx's sender/recipient touches, so a rejected
        // tx leaves no trace in the BAL. Matches the L1 builder pattern.
        let bal_checkpoint = context
            .vm
            .db
            .bal_recorder
            .as_ref()
            .map(|r| r.tx_checkpoint());

        // Record the tx sender for BAL. The recipient is NOT recorded here:
        // it is recorded when the prepare region loads it (default_hook), per
        // the EIP-7928 v7.1.0 update — an EIP-7702 auth halt before the
        // recipient load must exclude it. Pre-recording it here produced a BAL
        // this sequencer's own validation rejects, discarding its own payloads.
        // Mirrors the L1 block builder in `crates/blockchain/payload.rs`.
        if let Some(recorder) = context.vm.db.bal_recorder_mut() {
            recorder.record_touched_address(head_tx.tx.sender());
        }

        // Execute tx. Snapshot every PayloadBuildContext counter that
        // `apply_plain_transaction` mutates so the invalid-L2-message rollback
        // below can fully undo a tx's effect. Amsterdam's 2D accounting adds
        // `block_regular_gas_used` / `block_state_gas_used` to the set that
        // drive `gas_used()` and the final header `gas_used`.
        let previous_remaining_gas = context.remaining_gas;
        let previous_block_value = context.block_value;
        let previous_cumulative_gas_spent = context.cumulative_gas_spent;
        let previous_block_regular_gas_used = context.block_regular_gas_used;
        let previous_block_state_gas_used = context.block_state_gas_used;
        let receipt = match apply_plain_transaction(&head_tx, context) {
            Ok(receipt) => receipt,
            Err(e) => {
                debug!("Failed to execute transaction: {}, {e}", tx_hash);
                metrics!(METRICS_TX.inc_tx_errors(e.to_metric()));
                // Restore BAL recorder so the rejected tx contributes nothing
                // to the block access list.
                if let (Some(recorder), Some(checkpoint)) =
                    (context.vm.db.bal_recorder_mut(), bal_checkpoint)
                {
                    recorder.tx_restore(checkpoint);
                }
                // A deterministically-invalid tx would otherwise re-occupy its
                // sender's queue head on every build and starve that sender's
                // other txs, exactly as on the L1 path. The L2-specific transient
                // failure (gas limit vs the reserved `l1_gas`) is a distinct levm
                // variant, so it is not mistaken for a permanent one here.
                if is_deterministic_invalid(&e) {
                    debug!("Evicting deterministically-invalid transaction {tx_hash}: {e}");
                    blockchain.remove_transaction_from_pool(&tx_hash)?;
                }
                // Ignore following txs from sender
                txs.pop();
                continue;
            }
        };

        let l2_messages = get_block_l2_out_messages(std::slice::from_ref(&receipt), chain_id);
        let found_invalid_message = l2_messages
            .iter()
            .any(|msg| !registered_chains.contains(&msg.dest_chain_id));
        // EIP-7928: nothing runs after the transactions, so a block whose access list is within
        // the item cap after its last one is valid.
        let exceeds_access_list_limit = context.exceeds_block_access_list_limit();
        if found_invalid_message || exceeds_access_list_limit {
            if exceeds_access_list_limit {
                debug!("Taking back transaction {tx_hash:#x}: the block access list is full");
                if let Transaction::PrivilegedL2Transaction(privileged_tx) = &*head_tx {
                    held_back_chains.insert(privileged_tx.chain_id);
                }
            }
            txs.pop();
            context.vm.undo_last_tx()?;
            context.remaining_gas = previous_remaining_gas;
            context.block_value = previous_block_value;
            context.cumulative_gas_spent = previous_cumulative_gas_spent;
            // Amsterdam 2D accounting: restore the per-dimension counters
            // too. Without this, phantom gas from the rejected tx stays in
            // the payload context and skews subsequent inclusion decisions
            // plus the final header `gas_used`.
            context.block_regular_gas_used = previous_block_regular_gas_used;
            context.block_state_gas_used = previous_block_state_gas_used;
            // Roll back BAL touches from the aborted tx.
            if let (Some(recorder), Some(checkpoint)) =
                (context.vm.db.bal_recorder_mut(), bal_checkpoint)
            {
                recorder.tx_restore(checkpoint);
            }
            continue;
        }

        if let Transaction::PrivilegedL2Transaction(privileged_tx) = &head_tx.clone().into() {
            let id = head_tx.nonce();
            privileged_nonces.insert(privileged_tx.chain_id, Some(id));

            privileged_tx_count += 1;
        }

        // Update acc_encoded_size
        acc_encoded_size += tx_size;

        txs.shift()?;

        // Add transaction to block
        context.payload.body.transactions.push(tx);

        // Save receipt for hash calculation
        context.receipts.push(receipt);
    } // end loop

    metrics!(
        context
            .payload
            .body
            .transactions
            .iter()
            .for_each(|tx| METRICS_TX.inc_tx_with_type(MetricsTxType(tx.tx_type())))
    );

    Ok(())
}

// TODO: Once #2857 is implemented, we can completely ignore the blobs pool.
fn fetch_mempool_transactions(
    blockchain: &Blockchain,
    context: &mut PayloadBuildContext,
) -> Result<TransactionQueue, BlockProducerError> {
    let (plain_txs, mut blob_txs) = blockchain.fetch_mempool_transactions(context)?;
    while let Some(blob_tx) = blob_txs.peek() {
        let tx_hash = blob_tx.hash(&NativeCrypto);
        blockchain.remove_transaction_from_pool(&tx_hash)?;
        blob_txs.pop();
    }
    Ok(plain_txs)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::sequencer::block_producer::BlockProducer;
    use bytes::Bytes;
    use ethrex_blockchain::{
        BlockchainOptions, BlockchainType, L2Config,
        error::{ChainError, InvalidBlockError},
    };
    use ethrex_common::{
        Address,
        types::{
            EIP1559Transaction, Genesis, GenesisAccount, InvalidBlockHeaderError,
            MempoolTransaction, PrivilegedL2Transaction, TxKind,
        },
    };
    use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus};
    use ethrex_rpc::EthClient;
    use ethrex_storage::EngineType;
    use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};
    use std::{
        collections::BTreeMap,
        path::Path,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    /// Reads the balance of every precompile: 18 access list items, for 1_890 gas, since
    /// precompiles are warm.
    const READS_PRECOMPILES: Address = Address::repeat_byte(0xb0);
    /// Reads the balance of every precompile and 12 storage slots.
    const READS_PRECOMPILES_AND_SLOTS: Address = Address::repeat_byte(0xb1);
    /// An account without code.
    const RECIPIENT: Address = Address::repeat_byte(0xde);

    fn reads(slots: u8) -> Bytes {
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        for slot in 1..=slots {
            // PUSH1 slot SLOAD POP
            code.extend([0x60, slot, 0x54, 0x50]);
        }
        code.push(0x00); // STOP
        Bytes::from(code)
    }

    /// An Amsterdam L2 genesis with a gas limit of `gas_limit`, which allows `gas_limit / 2000`
    /// access list items, the contracts above, and the senders of `txs` funded.
    fn genesis(gas_limit: u64, txs: &[Transaction]) -> Genesis {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        );
        let mut genesis = Genesis::try_from(Path::new(path)).unwrap();
        genesis.config.osaka_time = Some(0);
        genesis.config.amsterdam_time = Some(0);
        genesis.slot_number = Some(0);
        genesis.gas_limit = gas_limit;
        let account = |code, balance| GenesisAccount {
            code,
            storage: BTreeMap::new(),
            balance,
            nonce: 0,
        };
        genesis
            .alloc
            .insert(READS_PRECOMPILES, account(reads(0), U256::zero()));
        genesis.alloc.insert(
            READS_PRECOMPILES_AND_SLOTS,
            account(reads(12), U256::zero()),
        );
        for tx in txs {
            let balance = U256::from(10_000_000_000_000_000_000u128);
            let sender = tx.sender(&NativeCrypto).unwrap();
            genesis.alloc.insert(sender, account(Bytes::new(), balance));
        }
        genesis
    }

    fn user_tx(to: Address, gas_limit: u64, tip: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: genesis(0, &[]).config.chain_id,
            max_priority_fee_per_gas: U256::from(tip),
            max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
            gas_limit,
            to: TxKind::Call(to),
            signature_r: U256::from(1u64),
            signature_s: U256::from(tip),
            ..Default::default()
        })
    }

    fn privileged_tx(chain_id: u64, nonce: u64, to: Address, gas_limit: u64) -> Transaction {
        Transaction::PrivilegedL2Transaction(PrivilegedL2Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 1_000_000_000_001,
            gas_limit,
            to: TxKind::Call(to),
            from: Address::from_low_u64_be((chain_id << 16) | nonce),
            ..Default::default()
        })
    }

    async fn new_chain(genesis: Genesis) -> (Arc<Blockchain>, Store) {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let options = BlockchainOptions {
            r#type: BlockchainType::L2(L2Config::default()),
            ..Default::default()
        };
        (Arc::new(Blockchain::new(store.clone(), options)), store)
    }

    fn add_to_pool(blockchain: &Blockchain, txs: &[Transaction]) {
        for tx in txs {
            let sender = tx.sender(&NativeCrypto).unwrap();
            let pooled = MempoolTransaction::new(tx.clone(), sender);
            let hash = tx.hash(&NativeCrypto);
            blockchain
                .mempool
                .add_transaction(hash, sender, pooled, None, None)
                .unwrap();
        }
    }

    /// The block producer of an L2 chain from `genesis` with `txs` in the pool, with the
    /// genesis gas limit as its own, and no router: it reads nothing from L1.
    async fn producer_with(genesis: Genesis, txs: &[Transaction]) -> (BlockProducer, Store) {
        let block_gas_limit = genesis.gas_limit;
        let (blockchain, store) = new_chain(genesis).await;
        add_to_pool(&blockchain, txs);
        let rollup_store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
        rollup_store.init().await.unwrap();
        let producer = BlockProducer {
            store: store.clone(),
            blockchain,
            sequencer_state: SequencerState::from(SequencerStatus::Sequencing),
            block_time_ms: 1_000,
            coinbase_address: Address::from_low_u64_be(0xfeed),
            elasticity_multiplier: 2,
            rollup_store,
            privileged_nonces: HashMap::new(),
            block_gas_limit,
            eth_client: EthClient::new("http://localhost:1".parse().unwrap()).unwrap(),
            router_address: Address::zero(),
            subscription_manager: None,
            last_block_stored_at: None,
            failing_step: None,
        };
        (producer, store)
    }

    async fn head(store: &Store) -> Block {
        let number = store.get_latest_block_number().unwrap();
        let header = store.get_block_header(number).unwrap().unwrap();
        let body = store.get_block_body(number).await.unwrap().unwrap();
        Block::new(header, body)
    }

    /// Runs a production tick of the block producer, a second after the last block, and
    /// returns the head after it.
    async fn produce(producer: &mut BlockProducer, store: &Store) -> Block {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        producer.produce_block().await.expect("a block");
        head(store).await
    }

    /// Asserts that a node that executes the blocks accepts them.
    async fn assert_valid(genesis: Genesis, blocks: &[Block]) {
        let (validator, _) = new_chain(genesis).await;
        for block in blocks {
            validator.add_block(block.clone()).expect("valid block");
        }
    }

    fn in_pool(blockchain: &Blockchain, tx: &Transaction) -> bool {
        blockchain
            .mempool
            .contains_tx(tx.hash(&NativeCrypto))
            .unwrap()
    }

    /// A transaction that takes the block access list past the EIP-7928 item cap alone, 33
    /// items where 30 are allowed, stays in the pool, and the blocks go on without it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_past_the_access_list_limit_waits_in_the_pool() {
        let over = user_tx(READS_PRECOMPILES_AND_SLOTS, 50_000, 2);
        let transfer = user_tx(RECIPIENT, 21_000, 1);
        let txs = [over.clone(), transfer.clone()];
        let genesis = genesis(60_000, &txs);
        let (mut producer, store) = producer_with(genesis.clone(), &txs).await;
        let blockchain = producer.blockchain.clone();

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions, std::slice::from_ref(&transfer));
        let second = produce(&mut producer, &store).await;
        assert!(second.body.transactions.is_empty());
        assert!(in_pool(&blockchain, &over));
        assert!(!in_pool(&blockchain, &transfer));
        assert_valid(genesis, &[first, second]).await;
    }

    /// A privileged transaction that only goes past the item cap after another one waits for
    /// the next block, and the nonce of its chain advances only then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn privileged_transaction_past_the_access_list_limit_waits_for_the_next_block() {
        let first_tx = privileged_tx(8, 0, READS_PRECOMPILES, 23_000);
        let second_tx = privileged_tx(7, 4, RECIPIENT, 21_000);
        let txs = [first_tx.clone(), second_tx.clone()];
        let genesis = genesis(GAS_LIMIT_FOR_TWO, &txs);
        let (mut producer, store) = producer_with(genesis.clone(), &txs).await;
        let blockchain = producer.blockchain.clone();
        producer.privileged_nonces = HashMap::from([(7, Some(3))]);

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions, [first_tx]);
        assert_eq!(
            producer.privileged_nonces,
            HashMap::from([(7, Some(3)), (8, Some(0))])
        );
        assert!(in_pool(&blockchain, &second_tx));

        let second = produce(&mut producer, &store).await;
        assert_eq!(second.body.transactions, std::slice::from_ref(&second_tx));
        assert_eq!(
            producer.privileged_nonces,
            HashMap::from([(7, Some(4)), (8, Some(0))])
        );
        assert!(!in_pool(&blockchain, &second_tx));
        assert_valid(genesis, &[first, second]).await;
    }

    /// The gas limit of the chain in the test above: the two transactions fit in it, and the
    /// access list items of both do not.
    const GAS_LIMIT_FOR_TWO: u64 = 43_950;

    /// A privileged transaction taken back holds back the later ones of its chain, also where
    /// the producer has no nonce for the chain yet, as after a restart. Other transactions go
    /// on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn privileged_transaction_taken_back_holds_back_its_chain() {
        let over = privileged_tx(7, 4, READS_PRECOMPILES_AND_SLOTS, 50_000);
        let next = privileged_tx(7, 5, RECIPIENT, 21_000);
        let transfer = user_tx(RECIPIENT, 21_000, 1);
        let txs = [over.clone(), next.clone(), transfer.clone()];
        let genesis = genesis(60_000, &txs);
        let (mut producer, store) = producer_with(genesis.clone(), &txs).await;
        let blockchain = producer.blockchain.clone();

        let first = produce(&mut producer, &store).await;
        assert_eq!(first.body.transactions, [transfer]);
        let second = produce(&mut producer, &store).await;
        assert!(second.body.transactions.is_empty());
        assert!(producer.privileged_nonces.values().all(Option::is_none));
        assert!(in_pool(&blockchain, &over));
        assert!(in_pool(&blockchain, &next));
        assert_valid(genesis, &[first, second]).await;
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Production ticks through `BlockProducer::produce_block` on an Amsterdam L2. A tick whose
    /// block fails validation after it was built, here for a genesis timestamp ahead of the
    /// clock, leaves the pool and the privileged nonces as they were. Each of the next two
    /// ticks makes a block with a slot number canonical, and only then removes its
    /// transactions from the pool and advances the nonces past its privileged ones.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_ticks_commit_the_pool_and_nonces_once_the_block_is_canonical() {
        let deposit = privileged_tx(7, 4, RECIPIENT, 21_000);
        let transfer = user_tx(RECIPIENT, 21_000, 1);
        let next_deposit = privileged_tx(7, 5, RECIPIENT, 21_000);
        let next_transfer = user_tx(RECIPIENT, 21_000, 2);
        let first_txs = [deposit.clone(), transfer.clone()];
        let next_txs = [next_deposit.clone(), next_transfer.clone()];
        let mut genesis = genesis(100_000, &[first_txs.clone(), next_txs.clone()].concat());
        let genesis_time = now() + 2;
        genesis.timestamp = genesis_time;
        let (mut producer, store) = producer_with(genesis.clone(), &first_txs).await;
        let blockchain = producer.blockchain.clone();
        producer.privileged_nonces = HashMap::from([(7, Some(3))]);

        let error = producer
            .produce_block()
            .await
            .expect_err("a block not after its parent");
        assert!(
            matches!(
                error,
                BlockProducerError::ChainError(ChainError::InvalidBlock(
                    InvalidBlockError::InvalidHeader(
                        InvalidBlockHeaderError::TimestampNotGreaterThanParent
                    )
                ))
            ),
            "{error}"
        );
        assert_eq!(head(&store).await.header.number, 0);
        assert!(first_txs.iter().all(|tx| in_pool(&blockchain, tx)));
        assert_eq!(producer.privileged_nonces, HashMap::from([(7, Some(3))]));

        while now() <= genesis_time {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let first = produce(&mut producer, &store).await;
        assert_eq!(first.header.number, 1);
        assert_eq!(first.header.slot_number, Some(1));
        assert_eq!(first.body.transactions.len(), 2);
        assert!(
            first_txs
                .iter()
                .all(|tx| first.body.transactions.contains(tx))
        );
        assert!(first_txs.iter().all(|tx| !in_pool(&blockchain, tx)));
        assert_eq!(producer.privileged_nonces, HashMap::from([(7, Some(4))]));

        add_to_pool(&blockchain, &next_txs);
        let second = produce(&mut producer, &store).await;
        assert_eq!(second.header.number, 2);
        assert_eq!(second.header.slot_number, Some(2));
        assert_eq!(second.body.transactions.len(), 2);
        assert!(
            next_txs
                .iter()
                .all(|tx| second.body.transactions.contains(tx))
        );
        assert!(next_txs.iter().all(|tx| !in_pool(&blockchain, tx)));
        assert_eq!(producer.privileged_nonces, HashMap::from([(7, Some(5))]));
        assert_valid(genesis, &[first, second]).await;
    }

    /// A block before Amsterdam has no slot number (EIP-7843).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_before_amsterdam_has_no_slot_number() {
        let transfer = user_tx(RECIPIENT, 21_000, 1);
        let txs = [transfer.clone()];
        let mut genesis = genesis(100_000, &txs);
        genesis.config.amsterdam_time = None;
        genesis.slot_number = None;
        let (mut producer, store) = producer_with(genesis.clone(), &txs).await;

        let block = produce(&mut producer, &store).await;
        assert_eq!(block.header.number, 1);
        assert_eq!(block.header.slot_number, None);
        assert_eq!(block.body.transactions, txs);
        assert_valid(genesis, &[block]).await;
    }
}
