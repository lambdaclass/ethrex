//! NativeL1Watcher actor — polls L1 for `L1MessageRecorded` events from the
//! NativeRollup.sol contract and forwards them to the `NativeBlockProducer` via
//! `EnqueueL1Messages` messages. There is no shared queue: the producer owns a
//! private `pending_l1_messages` `VecDeque` that only it mutates (this is
//! distinct from the contract's on-chain `pendingL1Messages` array).
//!
//! It reads only finalized L1 blocks. An L2 block commits to the hashes of the
//! messages it processes, and `NativeRollup.advance()` settles it only if the
//! contract has the same ones: a message from an L1 block that a reorg replaces
//! would leave the L2 with a block that can never be settled.

use std::sync::LazyLock;
use std::time::Duration;

use bytes::Bytes;
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_l2_sdk::{
    get_native_rollup_finalized_deployment_block, get_native_rollup_l1_message_index,
};
use ethrex_rpc::clients::eth::EthClient;
use ethrex_rpc::types::block_identifier::{BlockIdentifier, BlockTag};
use ethrex_rpc::types::receipt::RpcLog;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, send_after},
};
use tracing::{debug, error, info};

use super::block_producer::{NativeBlockProducer, native_block_producer_protocol};
use super::types::L1Message;

/// Cached event topic, of [`NativeL1Watcher::parse_l1_message_recorded`].
/// Must stay in sync with the event declaration in NativeRollup.sol.
pub(super) static L1_MESSAGE_RECORDED_TOPIC: LazyLock<H256> = LazyLock::new(|| {
    keccak(b"L1MessageRecorded(address,address,address,uint256,uint256,bytes,uint256)")
});

#[protocol]
pub trait NativeL1WatcherProtocol: Send + Sync {
    fn poll(&self) -> Result<(), ActorError>;
}

#[derive(Debug, thiserror::Error)]
pub enum NativeL1WatcherError {
    #[error("EthClient error: {0}")]
    EthClient(#[from] ethrex_rpc::clients::eth::errors::EthClientError),
    #[error("Internal error: {0}")]
    Internal(#[from] spawned_concurrency::error::ActorError),
    #[error("Parse error: {0}")]
    Parse(String),
}

pub struct NativeL1Watcher {
    eth_client: EthClient,
    contract_address: Address,
    producer_ref: ActorRef<NativeBlockProducer>,
    /// The first L1 block that is not scanned yet. `None` until the first scan, which starts at the
    /// block that has the contract in the finalized chain.
    pub(super) next_block: Option<U256>,
    check_interval_ms: u64,
    max_block_step: U256,
}

impl NativeL1Watcher {
    pub fn new(
        eth_client: EthClient,
        contract_address: Address,
        producer_ref: ActorRef<NativeBlockProducer>,
        check_interval_ms: u64,
        max_block_step: u64,
    ) -> Self {
        Self {
            eth_client,
            contract_address,
            producer_ref,
            next_block: None,
            check_interval_ms,
            max_block_step: U256::from(max_block_step),
        }
    }

    pub(super) async fn poll_l1_messages(&mut self) {
        let topic = *L1_MESSAGE_RECORDED_TOPIC;

        let from_block = match self.next_block {
            Some(next_block) => next_block,
            // The block that has the contract can have messages too, in the transactions after
            // the one that deployed it. It is read from the finalized chain: a reorg can move the
            // deployment to an earlier block than the one that the latest chain has it in, and
            // the messages between the two would be skipped. It is read again at every poll until
            // the first scan, so that a wrong answer of the L1 node, as a block that is not
            // finalized yet, is not kept.
            None => {
                let deploy_block = get_native_rollup_finalized_deployment_block(
                    &self.eth_client,
                    self.contract_address,
                );
                match deploy_block.await {
                    Ok(Some(deploy_block)) => U256::from(deploy_block),
                    Ok(None) => {
                        debug!("NativeL1Watcher: no finalized L1 block has the contract yet");
                        return;
                    }
                    Err(e) => {
                        error!(
                            "NativeL1Watcher: failed to read lastFetchedL1Block from contract: {e}"
                        );
                        return;
                    }
                }
            }
        };

        let finalized = BlockIdentifier::Tag(BlockTag::Finalized);
        let finalized_block = match self.eth_client.get_block_by_number(finalized, false).await {
            Ok(block) => U256::from(block.header.number),
            Err(e) => {
                error!("NativeL1Watcher: failed to get the last finalized L1 block: {e}");
                return;
            }
        };

        // Don't go past the last finalized block
        if from_block > finalized_block {
            debug!("NativeL1Watcher: no new finalized blocks to scan");
            return;
        }
        if self.next_block.is_none() {
            info!("NativeL1Watcher: starting at L1 block {from_block}, which has the contract");
        }

        let last_of_step = from_block + self.max_block_step.saturating_sub(U256::one());
        let to_block = std::cmp::min(last_of_step, finalized_block);

        debug!(
            "NativeL1Watcher: scanning blocks {:#x} to {:#x}",
            from_block, to_block
        );

        let logs = match self
            .eth_client
            .get_logs(from_block, to_block, self.contract_address, vec![topic])
            .await
        {
            Ok(logs) => logs,
            Err(e) => {
                error!("NativeL1Watcher: failed to get logs: {e}");
                return;
            }
        };

        if !logs.is_empty() {
            info!(
                "NativeL1Watcher: found {} L1MessageRecorded events",
                logs.len()
            );
        }

        let mut parsed = Vec::new();
        for log in logs {
            match Self::parse_l1_message_recorded(&log) {
                Ok(msg) => parsed.push(msg),
                Err(e) => {
                    // These are `L1MessageRecorded` events emitted by our own
                    // contract, so a parse failure signals an ABI/schema mismatch or
                    // a parser bug, not adversarial input. The previous behavior
                    // dropped the log and let the cursor advance below, silently
                    // stranding that deposit forever. Instead, abort this scan without
                    // advancing `next_block` or enqueuing anything from the
                    // range: it is re-scanned on the next tick (nothing lost, no
                    // duplicate enqueue) and the repeated error is loud enough for an
                    // operator to notice. This deliberately wedges the watcher on a
                    // permanently-unparseable log — halting loudly beats losing user
                    // funds silently.
                    error!(
                        "NativeL1Watcher: failed to parse L1MessageRecorded log in blocks \
                         {from_block:#x}..={to_block:#x}: {e}. Not advancing cursor; will retry \
                         this range."
                    );
                    return;
                }
            }
        }

        // Skip messages the contract has already consumed (restart safety): L2
        // blocks that processed them are settled. The L2 can be ahead of the
        // contract, with later messages processed in blocks not settled yet. The
        // block producer drops those, by the nonce of the L2 bridge, after it checks
        // that they are the ones the L2 processed.
        let parsed = if !parsed.is_empty() {
            match get_native_rollup_l1_message_index(&self.eth_client, self.contract_address).await
            {
                Ok(on_chain_index) => {
                    let pre = parsed.len();
                    let filtered = filter_unconsumed(parsed, on_chain_index);
                    let skipped = pre - filtered.len();
                    if skipped > 0 {
                        info!(
                            "NativeL1Watcher: skipped {skipped} already-consumed L1 message(s) \
                             (on-chain l1MessageIndex={on_chain_index})"
                        );
                    }
                    filtered
                }
                Err(e) => {
                    error!("NativeL1Watcher: failed to read l1MessageIndex from contract: {e}");
                    return;
                }
            }
        } else {
            parsed
        };

        if !parsed.is_empty()
            && let Err(e) = self
                .producer_ref
                .send(native_block_producer_protocol::EnqueueL1Messages { messages: parsed })
        {
            error!("NativeL1Watcher: failed to send L1 messages to block producer: {e}");
            return; // Don't advance cursor if we failed to enqueue.
        }

        self.next_block = Some(to_block + 1);
    }

    /// Parse an `L1MessageRecorded` event log.
    ///
    /// Event signature:
    /// ```text
    /// L1MessageRecorded(
    ///     address indexed sender,   // topic[1]
    ///     address indexed to,       // topic[2]
    ///     address refundTo,         // data[0..32]
    ///     uint256 value,            // data[32..64]
    ///     uint256 gasLimit,         // data[64..96]
    ///     bytes data,               // data[96..128] = ABI offset, data[128..160] = byte length, data[160..160+len] = bytes
    ///     uint256 indexed nonce     // topic[3]
    /// )
    /// ```
    ///
    /// Because `bytes` is a dynamic ABI type, the log data uses the standard
    /// head/tail encoding: a 32-byte offset pointer at position 96, followed by
    /// the length-prefixed byte array at the pointed-to position.
    fn parse_l1_message_recorded(log: &RpcLog) -> Result<L1Message, NativeL1WatcherError> {
        let topics = &log.log.topics;
        let data = &log.log.data;

        if topics.len() < 4 {
            return Err(NativeL1WatcherError::Parse(format!(
                "Expected 4 topics, got {}",
                topics.len()
            )));
        }
        if data.len() < 160 {
            return Err(NativeL1WatcherError::Parse(format!(
                "Expected at least 160 bytes of data, got {}",
                data.len()
            )));
        }

        let parse_err = |msg: &str| NativeL1WatcherError::Parse(msg.to_string());

        // topic[1] = sender (address, left-padded to 32 bytes)
        let sender_topic = topics.get(1).ok_or(parse_err("missing topic[1]"))?;
        let sender_bytes = sender_topic
            .as_bytes()
            .get(12..)
            .ok_or(parse_err("topic[1] too short"))?;
        let sender = Address::from_slice(sender_bytes);

        // topic[2] = to
        let to_topic = topics.get(2).ok_or(parse_err("missing topic[2]"))?;
        let to_bytes = to_topic
            .as_bytes()
            .get(12..)
            .ok_or(parse_err("topic[2] too short"))?;
        let to = Address::from_slice(to_bytes);

        // topic[3] = nonce
        let nonce_topic = topics.get(3).ok_or(parse_err("missing topic[3]"))?;
        let nonce = U256::from_big_endian(nonce_topic.as_bytes());

        // data[0..32] = refundTo (address, left-padded to 32 bytes)
        let refund_to_bytes = data
            .get(12..32)
            .ok_or(parse_err("data too short for refundTo"))?;
        let refund_to = Address::from_slice(refund_to_bytes);

        // data[32..64] = value
        let value_bytes = data
            .get(32..64)
            .ok_or(parse_err("data too short for value"))?;
        let value = U256::from_big_endian(value_bytes);

        // data[64..96] = gasLimit
        let gas_limit_bytes = data
            .get(64..96)
            .ok_or(parse_err("data too short for gasLimit"))?;
        let gas_limit_u256 = U256::from_big_endian(gas_limit_bytes);
        let gas_limit: u64 = gas_limit_u256
            .try_into()
            .map_err(|_| NativeL1WatcherError::Parse("gasLimit exceeds u64".into()))?;

        // Verify the dynamic-bytes ABI offset so a future event-shape change
        // fails loudly here instead of silently parsing garbage.
        const EXPECTED_BYTES_OFFSET: u64 = 128;
        let offset_word = data
            .get(96..128)
            .ok_or(parse_err("data too short for bytes offset"))?;
        let offset = U256::from_big_endian(offset_word);
        if offset != U256::from(EXPECTED_BYTES_OFFSET) {
            return Err(NativeL1WatcherError::Parse(format!(
                "unexpected ABI offset for bytes data: {offset} (expected {EXPECTED_BYTES_OFFSET})"
            )));
        }

        // data[128..160] = byte length of `data`
        let byte_len_word = data
            .get(128..160)
            .ok_or(parse_err("data too short for bytes length"))?;
        let byte_len: usize = U256::from_big_endian(byte_len_word)
            .try_into()
            .map_err(|_| NativeL1WatcherError::Parse("bytes length exceeds usize".into()))?;

        // data[160..160+byte_len] = actual calldata bytes. `byte_len` is whatever the log has, so
        // it is not added to the offset, which could overflow.
        let msg_data = data
            .get(160..)
            .and_then(|content| content.get(..byte_len))
            .ok_or(parse_err("data too short for bytes content"))?;
        let msg_data = Bytes::copy_from_slice(msg_data);

        // Compute data_hash = keccak256(msg_data) at parse time
        let data_hash = H256(keccak_hash(&msg_data));

        Ok(L1Message {
            sender,
            to,
            refund_to,
            nonce,
            value,
            gas_limit,
            data: msg_data,
            data_hash,
        })
    }
}

#[actor(protocol = NativeL1WatcherProtocol)]
impl NativeL1Watcher {
    pub fn spawn(
        eth_client: EthClient,
        contract_address: Address,
        producer_ref: ActorRef<NativeBlockProducer>,
        check_interval_ms: u64,
        max_block_step: u64,
    ) -> ActorRef<NativeL1Watcher> {
        let watcher = Self::new(
            eth_client,
            contract_address,
            producer_ref,
            check_interval_ms,
            max_block_step,
        );
        watcher.start()
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        let _ = ctx
            .send(native_l1_watcher_protocol::Poll)
            .inspect_err(|e| error!("NativeL1Watcher: failed to send initial Poll: {e}"));
    }

    #[send_handler]
    async fn handle_poll(&mut self, _msg: native_l1_watcher_protocol::Poll, ctx: &Context<Self>) {
        self.poll_l1_messages().await;
        send_after(
            Duration::from_millis(self.check_interval_ms),
            ctx.clone(),
            native_l1_watcher_protocol::Poll,
        );
    }
}

/// Return only messages whose `nonce >= on_chain_index`, dropping already-consumed ones.
///
/// On restart the watcher rescans from the deploy block and re-parses every
/// `L1MessageRecorded` event. The on-chain `l1MessageIndex` tells us how many
/// messages the contract has already consumed (`pendingL1Messages[0..l1MessageIndex]`
/// are gone). We discard those here. The L2 may have processed more, which the block
/// producer drops from its queue.
pub(crate) fn filter_unconsumed(messages: Vec<L1Message>, on_chain_index: u64) -> Vec<L1Message> {
    let threshold = U256::from(on_chain_index);
    messages
        .into_iter()
        .filter(|m| m.nonce >= threshold)
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::super::mock_l1::{CONTRACT, L1State, MockL1, recorded_event};
    use super::*;
    use ethrex_l2_sdk::{get_native_rollup_block_number, get_native_rollup_finalized_block_number};

    fn make_msg(nonce: u64) -> L1Message {
        use ethrex_common::H256;
        L1Message {
            sender: Address::zero(),
            to: Address::zero(),
            refund_to: Address::zero(),
            nonce: U256::from(nonce),
            value: U256::zero(),
            gas_limit: 21_000,
            data: bytes::Bytes::new(),
            data_hash: H256::zero(),
        }
    }

    /// Verifies that `filter_unconsumed` skips messages the contract has already
    /// consumed (nonce < on_chain_index) and keeps the rest.
    ///
    /// This test MUST FAIL against the previous behaviour where no filtering
    /// happened and all messages were forwarded to the producer, causing
    /// `advance()` to revert with "L1 messages root mismatch" on restart.
    #[test]
    fn filter_unconsumed_removes_consumed_messages() {
        let messages: Vec<L1Message> = (0..5).map(make_msg).collect();

        // All five consumed — queue must be empty after restart.
        let result = filter_unconsumed(messages.clone(), 5);
        assert!(
            result.is_empty(),
            "expected empty when on_chain_index=5, got nonces: {:?}",
            result.iter().map(|m| m.nonce).collect::<Vec<_>>()
        );

        // Three consumed — only nonces 3 and 4 survive.
        let result = filter_unconsumed(messages.clone(), 3);
        assert_eq!(result.len(), 2, "expected 2 messages when on_chain_index=3");
        assert_eq!(result[0].nonce, U256::from(3u64));
        assert_eq!(result[1].nonce, U256::from(4u64));

        // None consumed — all five survive.
        let result = filter_unconsumed(messages, 0);
        assert_eq!(result.len(), 5, "expected all 5 when on_chain_index=0");
    }

    /// A getter returns nothing where there is no contract. That is no number, except in the
    /// finalized L1 chain while it does not have the contract: no block is settled in it.
    #[tokio::test]
    async fn getters_give_no_number_without_the_contract() {
        let getters = ["blockNumber()", "lastFetchedL1Block()", "l1MessageIndex()"];
        let l1 = MockL1::start(L1State {
            returned: getters.map(|getter| (getter, "0x".to_string())).into(),
            ..Default::default()
        })
        .await;
        let l1 = &l1.client;
        let deployment = get_native_rollup_finalized_deployment_block(l1, CONTRACT).await;
        assert_eq!(deployment.unwrap(), None);
        let settled = get_native_rollup_finalized_block_number(l1, CONTRACT).await;
        assert_eq!(settled.unwrap(), 0);
        for number in [
            get_native_rollup_block_number(l1, CONTRACT).await,
            get_native_rollup_l1_message_index(l1, CONTRACT).await,
        ] {
            let error = number.unwrap_err().to_string();
            assert!(error.contains("no native rollup contract at"), "{error}");
        }
    }

    /// The length of the data of a message is whatever the L1 node says. One past the data is an
    /// error, also if it is so large that the position of the last byte overflows.
    #[test]
    fn event_with_a_length_past_its_data_is_an_error() {
        let message = L1Message {
            data: Bytes::from(vec![0xab; 33]),
            ..make_msg(7)
        };
        let event = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut log = recorded_event(&message);
            let mut data = log.data.to_vec();
            change(&mut data);
            log.data = data.into();
            RpcLog {
                log: log.into(),
                log_index: 0,
                removed: false,
                transaction_hash: H256::zero(),
                transaction_index: 0,
                block_hash: H256::zero(),
                block_number: 1,
                block_timestamp: 1,
            }
        };
        let parsed = NativeL1Watcher::parse_l1_message_recorded(&event(&|_| ()));
        let parsed = parsed.expect("the event of the contract");
        assert_eq!(
            (parsed.nonce, parsed.data),
            (message.nonce, message.data.clone())
        );

        // The 33 bytes are padded to 64.
        let largest = U256::from(usize::MAX);
        for length in [
            U256::from(65),
            largest - 160,
            largest - 159,
            largest - 1,
            largest,
            U256::from(u64::MAX),
            U256::from(u64::MAX) + 1,
            U256::MAX,
        ] {
            let log = event(&|data| data[128..160].copy_from_slice(&length.to_big_endian()));
            let result = NativeL1Watcher::parse_l1_message_recorded(&log);
            assert!(
                matches!(result, Err(NativeL1WatcherError::Parse(_))),
                "{length}: {result:?}"
            );
        }
        for data_len in [0, 159, 160, 192] {
            let log = event(&|data| data.truncate(data_len));
            let result = NativeL1Watcher::parse_l1_message_recorded(&log);
            assert!(
                matches!(result, Err(NativeL1WatcherError::Parse(_))),
                "{data_len}: {result:?}"
            );
        }
    }
}
