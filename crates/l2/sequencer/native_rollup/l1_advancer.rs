//! NativeL1Advancer GenServer — reads produced L2 blocks from the Store, with
//! the EXECUTE inputs that the block producer stored for them, and submits them
//! to the NativeRollup.sol contract via
//! advance(uint16 l1MessagesCount, bytes sszStatelessInput).

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::types::{
    Block, BlockHeader, TxType,
    requests::{EncodedRequests, Requests},
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_l2_common::messages::NATIVE_ROLLUP_L2_BRIDGE;
use ethrex_l2_rpc::signer::Signer;
use ethrex_l2_sdk::{
    build_generic_tx, get_native_rollup_block_number, get_native_rollup_finalized_block_number,
    send_tx_bump_gas_exponential_backoff,
};
use ethrex_rpc::clients::Overrides;
use ethrex_rpc::clients::eth::EthClient;
use ethrex_storage::Store;
use ethrex_storage_rollup::{RollupStoreError, StoreRollup};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, send_after},
};
use tracing::{debug, error, info, warn};

use super::settlement::{advance_calldata, advance_gas_limit, settlement_input};

/// The event `L2Bridge.sol` emits once for each L1 message it processes. Its last topic is the
/// nonce of the message, and the last word of its data the hash of the message.
pub(super) static L1_MESSAGE_PROCESSED_TOPIC: LazyLock<H256> = LazyLock::new(|| {
    keccak(b"L1MessageProcessed(address,address,uint256,uint256,bytes32,uint256,bytes32)")
});

#[protocol]
pub trait NativeL1AdvancerProtocol: Send + Sync {
    fn advance(&self) -> Result<(), ActorError>;
}

#[derive(Debug, thiserror::Error)]
pub enum NativeL1AdvancerError {
    #[error("EthClient error: {0}")]
    EthClient(#[from] ethrex_rpc::clients::eth::errors::EthClientError),
    #[error("Encoding error: {0}")]
    Encoding(String),
    #[error("Internal error: {0}")]
    Internal(#[from] spawned_concurrency::error::ActorError),
    #[error("Signer error: {0}")]
    Signer(String),
    #[error("Store error: {0}")]
    Store(#[from] ethrex_storage::error::StoreError),
    #[error("Rollup store error: {0}")]
    RollupStore(#[from] RollupStoreError),
    #[error("Chain error: {0}")]
    Chain(#[from] ethrex_blockchain::error::ChainError),
    #[error("advance() reverted on L1: {0}")]
    RevertedAdvance(String),
    #[error("the L1 node gave {number} as the number of the last settled block, but {reason}")]
    InvalidSettledBlock { number: u64, reason: &'static str },
    #[error(
        "block {block_number} has {transactions} transactions, and {receipts} receipts in the store"
    )]
    MissingReceipts {
        block_number: u64,
        transactions: usize,
        receipts: usize,
    },
}

pub struct NativeL1Advancer {
    eth_client: EthClient,
    contract_address: Address,
    signer: Signer,
    store: Store,
    rollup_store: StoreRollup,
    blockchain: Arc<Blockchain>,
    advance_interval_ms: u64,
    /// The last block whose EXECUTE input is pruned, with the ones before it.
    last_pruned_block: u64,
}

impl NativeL1Advancer {
    pub fn new(
        eth_client: EthClient,
        contract_address: Address,
        signer: Signer,
        store: Store,
        rollup_store: StoreRollup,
        blockchain: Arc<Blockchain>,
        advance_interval_ms: u64,
    ) -> Self {
        Self {
            eth_client,
            contract_address,
            signer,
            store,
            rollup_store,
            blockchain,
            advance_interval_ms,
            last_pruned_block: 0,
        }
    }

    /// Removes the EXECUTE inputs of the blocks that the rollup cannot ask for again: those
    /// settled in a finalized L1 block. An L1 reorg can still undo the other `advance()` calls.
    /// `latest_settled` is the last block that is settled in the latest L1 block.
    async fn prune_settled_inputs(
        &mut self,
        latest_settled: u64,
    ) -> Result<(), NativeL1AdvancerError> {
        let settled =
            get_native_rollup_finalized_block_number(&self.eth_client, self.contract_address)
                .await?;
        // By such a number, the inputs of blocks that are not settled would be removed.
        if settled > latest_settled {
            return Err(NativeL1AdvancerError::InvalidSettledBlock {
                number: settled,
                reason: "in the finalized L1 chain, and the latest one has less",
            });
        }
        if settled > self.last_pruned_block {
            self.rollup_store.prune_execute_inputs(settled).await?;
            self.last_pruned_block = settled;
        }
        Ok(())
    }

    /// Determine the next block to advance and submit it to L1.
    pub(super) async fn advance_next_block(&mut self) -> Result<(), NativeL1AdvancerError> {
        // 1. Query the on-chain block number from NativeRollup.sol
        let on_chain_block_number =
            get_native_rollup_block_number(&self.eth_client, self.contract_address).await?;
        let next_block = on_chain_block_number.checked_add(1).ok_or(
            NativeL1AdvancerError::InvalidSettledBlock {
                number: on_chain_block_number,
                reason: "no block can come after it",
            },
        )?;

        // Settling goes on without it: what is not pruned now is pruned with a later block.
        if on_chain_block_number > self.last_pruned_block {
            let pruned = self.prune_settled_inputs(on_chain_block_number).await;
            let _ = pruned.inspect_err(|e| {
                warn!("NativeL1Advancer: failed to prune the inputs of settled blocks: {e}")
            });
        }

        // 2. Fetch block from Store
        let block_header = match self.store.get_block_header(next_block)? {
            Some(h) => h,
            None => {
                debug!(
                    "NativeL1Advancer: block {} not produced yet, skipping",
                    next_block
                );
                return Ok(());
            }
        };

        let block_body = match self.store.get_block_body(next_block).await? {
            Some(b) => b,
            None => {
                debug!(
                    "NativeL1Advancer: block {} body not found, skipping",
                    next_block
                );
                return Ok(());
            }
        };

        let block = Block {
            header: block_header,
            body: block_body,
        };

        // 3. Get the EXECUTE input that the block producer stored for the block.
        let ssz_input = settlement_input(&self.rollup_store, &self.blockchain, &block).await?;

        // 4. Count the L1 messages the block processed.
        let l1_messages_count = l1_messages_count(&self.store, &block).await?;

        // 5. Send advance() tx (gas driven by the L2 block's gas limit — see send_advance)
        let tx_hash = self
            .send_advance(ssz_input, l1_messages_count, block.header.gas_limit)
            .await?;

        info!(
            "NativeL1Advancer: advanced block {} on L1 (state_root={:?}, l1_msgs={}, tx={:?})",
            next_block, block.header.state_root, l1_messages_count, tx_hash
        );

        Ok(())
    }

    /// Build and send the advance() transaction to NativeRollup.sol.
    ///
    /// `l2_block_gas_limit` is the gas limit of the L2 block being settled. It
    /// drives the tx gas limit: advance() STATICCALLs the EXECUTE precompile,
    /// which charges `l2_block_gas_limit + calldata*16` up front to re-execute
    /// the whole L2 block. Because of the 63/64 call-gas rule plus advance()'s
    /// own overhead, the tx must carry well more than that, and gas *estimation*
    /// underestimates it (the precompile's up-front charge isn't modeled), so we
    /// set an explicit limit, the one the block producer kept the block under (see
    /// `settlement`), instead of relying on `build_generic_tx`'s estimate.
    async fn send_advance(
        &self,
        ssz_input: Vec<u8>,
        l1_messages_count: u16,
        l2_block_gas_limit: u64,
    ) -> Result<H256, NativeL1AdvancerError> {
        let gas_limit = advance_gas_limit(
            l2_block_gas_limit,
            ssz_input.len(),
            usize::from(l1_messages_count),
        );
        let calldata = advance_calldata(Bytes::from(ssz_input), l1_messages_count)?;

        let tx = build_generic_tx(
            &self.eth_client,
            TxType::EIP1559,
            self.contract_address,
            self.signer.address(),
            calldata,
            Overrides {
                from: Some(self.signer.address()),
                gas_limit: Some(gas_limit),
                ..Default::default()
            },
        )
        .await
        .map_err(NativeL1AdvancerError::EthClient)?;

        let tx_hash = send_tx_bump_gas_exponential_backoff(&self.eth_client, tx, &self.signer)
            .await
            .map_err(NativeL1AdvancerError::EthClient)?;

        // `send_tx_bump_gas_exponential_backoff` returns as soon as a receipt EXISTS; it
        // never inspects `receipt.status`. A reverted advance() (bad witness, root/chain_id
        // mismatch, "Not enough L1 messages", …) has a valid receipt with status=false, so
        // without this check it would be reported as success — the caller would log
        // "advanced block N" while the chain stayed put and re-execute + resubmit the same
        // doomed tx every interval (silent L1 gas drain). Surface it as an error instead.
        let receipt = self
            .eth_client
            .get_transaction_receipt(tx_hash)
            .await
            .map_err(NativeL1AdvancerError::EthClient)?
            .ok_or_else(|| {
                NativeL1AdvancerError::RevertedAdvance(format!(
                    "advance() tx {tx_hash:#x} has no receipt"
                ))
            })?;
        if !receipt.receipt.status {
            return Err(NativeL1AdvancerError::RevertedAdvance(format!(
                "advance() tx {tx_hash:#x} reverted on L1"
            )));
        }

        Ok(tx_hash)
    }
}

/// The nonces and the hashes of the L1 messages that the L2 bridge processed in `block`. The
/// bridge emits one event for each, in a transaction that succeeded. The relayer's transactions
/// do not tell: its account can send others.
pub(super) async fn processed_l1_messages(
    store: &Store,
    block: &Block,
) -> Result<Vec<(U256, H256)>, NativeL1AdvancerError> {
    let receipts = store.get_receipts_for_block(&block.hash()).await?;
    if receipts.len() != block.body.transactions.len() {
        return Err(NativeL1AdvancerError::MissingReceipts {
            block_number: block.header.number,
            transactions: block.body.transactions.len(),
            receipts: receipts.len(),
        });
    }
    receipts
        .iter()
        .filter(|receipt| receipt.succeeded)
        .flat_map(|receipt| &receipt.logs)
        .filter(|log| {
            log.address == NATIVE_ROLLUP_L2_BRIDGE
                && log.topics.first() == Some(&*L1_MESSAGE_PROCESSED_TOPIC)
        })
        .map(|log| {
            let nonce = log.topics.last().map(|topic| topic.as_bytes());
            let hash = log.data.last_chunk::<32>();
            match (nonce, hash) {
                (Some(nonce), Some(hash)) => Ok((U256::from_big_endian(nonce), H256(*hash))),
                _ => Err(NativeL1AdvancerError::Encoding(
                    "an L1MessageProcessed event without the hash of its message".into(),
                )),
            }
        })
        .collect()
}

/// The number of L1 messages the L2 bridge processed in `block`, which `advance()` takes off the
/// contract's queue.
pub(super) async fn l1_messages_count(
    store: &Store,
    block: &Block,
) -> Result<u16, NativeL1AdvancerError> {
    let messages = processed_l1_messages(store, block).await?;
    messages
        .len()
        .try_into()
        .map_err(|_| NativeL1AdvancerError::Encoding("l1 messages count exceeds u16::MAX".into()))
}

/// Encode a Block Access List (EIP-7928) into the SSZ `ExecutionPayload`
/// `block_access_list` field. Uses ethrex's RLP encoding, which is the
/// preimage of `block_access_list_hash` (see `BlockAccessList::compute_hash`),
/// so the guest-program reconstruction can decode it and recompute the same
/// hash. `None` (pre-Amsterdam) → empty list.
///
/// Infallible since execution-specs #3248 made the field a `ProgressiveList<u8>`,
/// which carries no length bound.
pub fn bal_to_ssz_block_access_list(
    bal: Option<&ethrex_common::types::block_access_list::BlockAccessList>,
) -> libssz_types::ProgressiveList<u8> {
    use ethrex_rlp::encode::RLPEncode;
    match bal {
        Some(bal) => bal.encode_to_vec().into(),
        None => libssz_types::ProgressiveList::new(),
    }
}

/// The encoded EIP-7685 `requests` that executing a block yielded, without the empty ones.
///
/// Execution yields an entry per request type, holding only the type byte when the block
/// has no request of it. Those entries are left out: as in the `executionRequests` of
/// `engine_newPayloadV4`, only request types with at least one request are listed.
pub(super) fn listed_requests(requests: &[Requests]) -> Vec<EncodedRequests> {
    requests
        .iter()
        .map(Requests::encode)
        .filter(|request| !request.is_empty())
        .collect()
}

/// EIP-7685 request types: deposits (EIP-6110), withdrawals (EIP-7002), consolidations
/// (EIP-7251), builder deposits and builder exits (EIP-8282).
const DEPOSIT_REQUEST_TYPE: u8 = 0x00;
const WITHDRAWAL_REQUEST_TYPE: u8 = 0x01;
const CONSOLIDATION_REQUEST_TYPE: u8 = 0x02;
const BUILDER_DEPOSIT_REQUEST_TYPE: u8 = 0x03;
const BUILDER_EXIT_REQUEST_TYPE: u8 = 0x04;

/// Convert EIP-7685 requests, each `request_type ++ concat(items)` and only of the types
/// with requests, into the SSZ `ExecutionRequests` of a `NewPayloadRequest`.
///
/// The entries come in strictly increasing type order (EIP-7685), each of a known type and
/// holding a whole, non-zero number of that type's fixed-size SSZ items. An entry with a
/// type and no item is refused: as in the `executionRequests` of `engine_newPayloadV4`, a
/// request type is listed only when it has requests. The non-empty entries of
/// `ExecutionRequests::to_encoded_requests` on the result are then those of `encoded`, byte
/// for byte, so both hash to the same `requests_hash`.
pub fn encoded_requests_to_ssz(
    encoded: &[EncodedRequests],
) -> Result<ethrex_common::types::stateless_ssz::ExecutionRequests, String> {
    use ethrex_common::types::stateless_ssz::ExecutionRequests;
    use libssz::SszDecode;
    use libssz_types::ProgressiveList;

    fn items<T: SszDecode>(request_type: u8, payload: &[u8]) -> Result<ProgressiveList<T>, String> {
        let size = T::fixed_size();
        if payload.len().checked_rem(size) != Some(0) {
            return Err(format!(
                "requests of type {request_type:#04x}: {} bytes are not a whole number of {size}-byte items",
                payload.len()
            ));
        }
        payload
            .chunks_exact(size)
            .map(|item| {
                T::from_ssz_bytes(item)
                    .map_err(|e| format!("requests of type {request_type:#04x}: {e:?}"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(ProgressiveList::from)
    }

    let mut requests = ExecutionRequests {
        deposits: ProgressiveList::new(),
        withdrawals: ProgressiveList::new(),
        consolidations: ProgressiveList::new(),
        builder_deposits: ProgressiveList::new(),
        builder_exits: ProgressiveList::new(),
    };
    let mut previous_type = None;
    for entry in encoded {
        let Some((&request_type, payload)) = entry.0.split_first() else {
            return Err("a request entry without a request type".to_string());
        };
        if payload.is_empty() {
            return Err(format!(
                "request type {request_type:#04x} is listed without a request"
            ));
        }
        if previous_type.is_some_and(|previous| request_type <= previous) {
            return Err(format!(
                "request type {request_type:#04x} is repeated or out of order"
            ));
        }
        previous_type = Some(request_type);
        match request_type {
            DEPOSIT_REQUEST_TYPE => requests.deposits = items(request_type, payload)?,
            WITHDRAWAL_REQUEST_TYPE => requests.withdrawals = items(request_type, payload)?,
            CONSOLIDATION_REQUEST_TYPE => requests.consolidations = items(request_type, payload)?,
            BUILDER_DEPOSIT_REQUEST_TYPE => {
                requests.builder_deposits = items(request_type, payload)?
            }
            BUILDER_EXIT_REQUEST_TYPE => requests.builder_exits = items(request_type, payload)?,
            unknown => return Err(format!("unknown request type {unknown:#04x}")),
        }
    }
    Ok(requests)
}

/// Build SSZ-encoded StatelessInput from block data and execution witness.
///
/// Converts internal types to SSZ containers and serializes the full
/// `StatelessInput` structure that the EXECUTE precompile expects.
///
/// The input carries no EIP-7685 requests, so a block whose header commits to some is
/// refused; [`build_ssz_stateless_input_with_requests`] covers it.
pub fn build_ssz_stateless_input(
    header: &BlockHeader,
    body: &ethrex_common::types::BlockBody,
    witness: &ethrex_common::types::block_execution_witness::ExecutionWitness,
    bal: Option<&ethrex_common::types::block_access_list::BlockAccessList>,
) -> Result<Vec<u8>, String> {
    build_ssz_stateless_input_with_requests(header, body, witness, bal, &[])
}

/// [`build_ssz_stateless_input`] for a block with its EIP-7685 `requests`: only the
/// request types it has requests of, as [`encoded_requests_to_ssz`] takes them.
///
/// The consumer rebuilds the header's `requests_hash` from the SSZ requests, so they must
/// hash to the header's commitment; otherwise the rebuilt block would have another hash and
/// the input is refused here. It always sets the field, to the hash of no requests when there
/// are none, so a header without a `requests_hash` never rebuilds into itself and is refused
/// too.
pub fn build_ssz_stateless_input_with_requests(
    header: &BlockHeader,
    body: &ethrex_common::types::BlockBody,
    witness: &ethrex_common::types::block_execution_witness::ExecutionWitness,
    bal: Option<&ethrex_common::types::block_access_list::BlockAccessList>,
    requests: &[EncodedRequests],
) -> Result<Vec<u8>, String> {
    use ethrex_common::types::requests::compute_requests_hash;

    let committed = header
        .requests_hash
        .ok_or("the header has no requests hash, which the stateless input always implies")?;
    let execution_requests = encoded_requests_to_ssz(requests)?;
    let carried = compute_requests_hash(&execution_requests.to_encoded_requests());
    if carried != committed {
        return Err(format!(
            "the requests hash to {carried:#x}, but the header commits to {committed:#x}"
        ));
    }
    encode_stateless_input(header, body, witness, bal, execution_requests)
}

/// The schema-prefixed SSZ `StatelessInput` of a block, with `execution_requests` as the
/// requests of its `NewPayloadRequest`.
fn encode_stateless_input(
    header: &BlockHeader,
    body: &ethrex_common::types::BlockBody,
    witness: &ethrex_common::types::block_execution_witness::ExecutionWitness,
    bal: Option<&ethrex_common::types::block_access_list::BlockAccessList>,
    execution_requests: ethrex_common::types::stateless_ssz::ExecutionRequests,
) -> Result<Vec<u8>, String> {
    use ethrex_common::types::stateless_ssz::*;
    use libssz::SszEncode;
    use libssz_types::{ProgressiveList, SszList};

    // 1. Convert Block → SSZ ExecutionPayload
    // Both levels are progressive lists since #3248, so neither can overflow a
    // bound and the conversions are infallible.
    let transactions: Vec<ProgressiveList<u8>> = body
        .transactions
        .iter()
        .map(|tx| tx.encode_canonical_to_vec().into())
        .collect();
    let ssz_transactions: ProgressiveList<ProgressiveList<u8>> = transactions.into();

    let ssz_withdrawals = ProgressiveList::new(); // Empty for L2

    // base_fee_per_gas as LE uint256
    let mut base_fee_bytes = [0u8; 32];
    if let Some(base_fee) = header.base_fee_per_gas {
        base_fee_bytes[..8].copy_from_slice(&base_fee.to_le_bytes());
    }

    // logs_bloom as SszVector<u8, 256>
    let bloom_vec: Vec<u8> = header.logs_bloom.0.to_vec();
    let logs_bloom: LogsBloom = bloom_vec
        .try_into()
        .map_err(|_| "logs_bloom conversion failed")?;

    // extra_data
    let extra_data = SszList::try_from(header.extra_data.to_vec())
        .map_err(|e| format!("extra_data exceeds MAX_EXTRA_DATA_BYTES: {e:?}"))?;

    // block_hash
    let block_hash = header.compute_block_hash(&NativeCrypto);

    let execution_payload = ExecutionPayload {
        parent_hash: header.parent_hash.0,
        fee_recipient: Bytes20(header.coinbase.0),
        state_root: header.state_root.0,
        receipts_root: header.receipts_root.0,
        logs_bloom,
        prev_randao: header.prev_randao.0,
        block_number: header.number,
        gas_limit: header.gas_limit,
        gas_used: header.gas_used,
        timestamp: header.timestamp,
        extra_data,
        base_fee_per_gas: base_fee_bytes,
        block_hash: block_hash.0,
        transactions: ssz_transactions,
        withdrawals: ssz_withdrawals,
        blob_gas_used: header.blob_gas_used.unwrap_or(0),
        excess_blob_gas: header.excess_blob_gas.unwrap_or(0),
        block_access_list: bal_to_ssz_block_access_list(bal),
        // EIP-7843: carry the header's slot number into the SSZ payload so L1 can
        // read it and the reconstructed block hash matches.
        slot_number: header.slot_number.unwrap_or(0),
    };

    // 2. Build SSZ NewPayloadRequest
    let parent_beacon_block_root = header
        .parent_beacon_block_root
        .map(|h| h.0)
        .unwrap_or([0u8; 32]);

    let new_payload_request = NewPayloadRequest {
        execution_payload,
        versioned_hashes: SszList::new(), // Empty for L2
        parent_beacon_block_root,
        execution_requests,
    };

    // 3. Convert internal ExecutionWitness → SSZ ExecutionWitness
    let ssz_witness = internal_witness_to_ssz(witness)?;

    // 4. Assemble StatelessInput
    let stateless_input = SszStatelessInput {
        new_payload_request,
        witness: ssz_witness,
        // #3278: only the chain id crosses the wire. The consumer derives the rest
        // from (chain_id, fork), with the fork coming from the schema-id prefix.
        chain_id: witness.chain_config.chain_id,
    };

    // 5. Serialize to schema-prefixed SSZ bytes. The 2-byte big-endian schema id
    // goes first, making this byte-identical to the spec's `statelessInputBytes`;
    // since #3278 it is the only carrier of the fork, not optional framing.
    let mut buf = ethrex_common::types::stateless_ssz::STATELESS_INPUT_SCHEMA_ID
        .to_be_bytes()
        .to_vec();
    stateless_input.ssz_append(&mut buf);
    Ok(buf)
}

/// Convert internal ExecutionWitness to SSZ format.
///
/// The internal witness has embedded trie structures. The SSZ format
/// needs flat preimage bytes. We extract the raw node bytes from the
/// trie nodes, codes, and headers.
fn internal_witness_to_ssz(
    witness: &ethrex_common::types::block_execution_witness::ExecutionWitness,
) -> Result<ethrex_common::types::stateless_ssz::SszExecutionWitness, String> {
    use ethrex_common::types::stateless_ssz::SszExecutionWitness;
    use libssz_types::SszList;

    // State: encode trie nodes back to their RLP preimage bytes.
    // The internal witness stores them as embedded Node structures.
    // We need to flatten them back to raw bytes for SSZ.
    let mut state_preimages: Vec<Vec<u8>> = Vec::new();
    if let Some(ref root_node) = witness.state_trie_root {
        collect_node_preimages(root_node, &mut state_preimages);
    }
    for storage_root in witness.storage_trie_roots.values() {
        collect_node_preimages(storage_root, &mut state_preimages);
    }
    let state_nodes = state_preimages
        .into_iter()
        .enumerate()
        .map(|(i, preimage)| {
            SszList::try_from(preimage)
                .map_err(|e| format!("witness state[{i}] exceeds MAX_WITNESS_NODE_SIZE: {e:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // `ProgressiveList` since execution-specs #3356: no element-count bound to
    // exceed, so only the per-node byte cap above can fail.
    let state = libssz_types::ProgressiveList::from(state_nodes);

    let codes = witness
        .codes
        .iter()
        .enumerate()
        .map(|(i, code)| {
            SszList::try_from(code.clone())
                .map_err(|e| format!("witness codes[{i}] exceeds MAX_WITNESS_CODE_SIZE: {e:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let codes = libssz_types::ProgressiveList::from(codes);

    let headers = witness
        .block_headers_bytes
        .iter()
        .enumerate()
        .map(|(i, header_bytes)| {
            SszList::try_from(header_bytes.clone())
                .map_err(|e| format!("witness headers[{i}] exceeds MAX_WITNESS_HEADER_SIZE: {e:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let headers = SszList::try_from(headers)
        .map_err(|e| format!("witness headers exceed MAX_WITNESS_HEADERS: {e:?}"))?;

    Ok(SszExecutionWitness {
        state,
        codes,
        headers,
    })
}

/// Recursively collect RLP-encoded preimages from a trie Node.
fn collect_node_preimages(node: &ethrex_trie::Node, preimages: &mut Vec<Vec<u8>>) {
    use ethrex_rlp::encode::RLPEncode;
    // Encode the node to its RLP representation
    let encoded = node.encode_to_vec();
    preimages.push(encoded);

    // Recurse into children
    match node {
        ethrex_trie::Node::Branch(branch) => {
            for choice in &branch.choices {
                if let ethrex_trie::NodeRef::Node(child, _) = choice {
                    collect_node_preimages(child, preimages);
                }
            }
        }
        ethrex_trie::Node::Extension(ext) => {
            if let ethrex_trie::NodeRef::Node(child, _) = &ext.child {
                collect_node_preimages(child, preimages);
            }
        }
        ethrex_trie::Node::Leaf(_) => {} // No children
    }
}

#[actor(protocol = NativeL1AdvancerProtocol)]
impl NativeL1Advancer {
    pub fn spawn(
        eth_client: EthClient,
        contract_address: Address,
        signer: Signer,
        store: Store,
        rollup_store: StoreRollup,
        blockchain: Arc<Blockchain>,
        advance_interval_ms: u64,
    ) -> ActorRef<NativeL1Advancer> {
        let advancer = Self::new(
            eth_client,
            contract_address,
            signer,
            store,
            rollup_store,
            blockchain,
            advance_interval_ms,
        );
        advancer.start()
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        let _ = ctx
            .send(native_l1_advancer_protocol::Advance)
            .inspect_err(|e| error!("NativeL1Advancer: failed to send initial Advance: {e}"));
    }

    #[send_handler]
    async fn handle_advance(
        &mut self,
        _msg: native_l1_advancer_protocol::Advance,
        ctx: &Context<Self>,
    ) {
        let _ = self
            .advance_next_block()
            .await
            .inspect_err(|e| error!("NativeL1Advancer error: {e}"));

        send_after(
            Duration::from_millis(self.advance_interval_ms),
            ctx.clone(),
            native_l1_advancer_protocol::Advance,
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod devnet_tests {
    use super::*;

    #[test]
    fn bal_to_ssz_roundtrips_encoding() {
        use ethrex_common::Address;
        use ethrex_common::types::block_access_list::{AccountChanges, BlockAccessList};
        use ethrex_rlp::encode::RLPEncode;

        // None → empty SSZ list (pre-Amsterdam).
        let empty = bal_to_ssz_block_access_list(None);
        assert_eq!(empty.len(), 0);

        // Some(bal) → the SSZ bytes equal the BAL's RLP encoding, so that
        // decode-then-compute_hash on the consumer reproduces block_access_list_hash.
        let bal =
            BlockAccessList::from_accounts(vec![AccountChanges::new(Address::from([0x11u8; 20]))]);
        let expected = bal.encode_to_vec();
        let got = bal_to_ssz_block_access_list(Some(&bal));
        let got_bytes: Vec<u8> = got.iter().copied().collect();
        assert_eq!(got_bytes, expected);
        assert!(!got_bytes.is_empty());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::sequencer::native_rollup::settlement::execute_input;
    use ethrex_common::H256;
    use ethrex_common::types::block_access_list::{AccountChanges, BlockAccessList};
    use ethrex_common::types::block_execution_witness::ExecutionWitness;
    use ethrex_common::types::{Block, BlockBody, BlockHeader};
    use ethrex_crypto::NativeCrypto;
    use ethrex_storage_rollup::EngineTypeRollup;
    use std::path::Path;
    use std::sync::Arc;

    /// Test that Block → SSZ → Block round-trip preserves the block hash.
    ///
    /// This catches mismatches in field encoding (wrong defaults, missing
    /// fields, different formats) that cause `verify_stateless_new_payload`
    /// to reject the block with "block_hash mismatch".
    #[test]
    fn test_block_ssz_roundtrip_preserves_hash() {
        let crypto = Arc::new(NativeCrypto);

        // Build a minimal L2-like block (Shanghai, no txs, empty body)
        let parent_hash = H256::zero();
        let header = BlockHeader {
            parent_hash,
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            coinbase: ethrex_common::Address::zero(),
            state_root: H256::from_low_u64_be(0x1234),
            transactions_root: ethrex_common::types::compute_transactions_root(&[], &NativeCrypto),
            receipts_root: ethrex_common::types::compute_receipts_root(&[], &NativeCrypto),
            logs_bloom: Default::default(),
            number: 1,
            gas_limit: 30_000_000,
            gas_used: 0,
            timestamp: 1000,
            base_fee_per_gas: Some(7),
            prev_randao: H256::zero(),
            extra_data: bytes::Bytes::new(),
            // Shanghai fields
            withdrawals_root: Some(ethrex_common::types::compute_withdrawals_root(
                &[],
                &NativeCrypto,
            )),
            // Cancun fields (present in L2 blocks even though chain is Shanghai)
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            // Prague fields
            requests_hash: Some(ethrex_common::types::requests::compute_requests_hash(&[])),
            // EIP-7843: Amsterdam+ blocks carry a slot number; must survive round-trip.
            slot_number: Some(42),
            ..Default::default()
        };
        let body = BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let block = Block::new(header.clone(), body.clone());
        let original_hash = block.hash();

        // Build a minimal witness (empty, just enough for the SSZ encoding)
        // chain_config must have Prague activated (Cancun+) — chain_config_to_ssz
        // requires at least Cancun; Paris and earlier are not supported.
        let witness = ExecutionWitness {
            codes: vec![],
            block_headers_bytes: vec![],
            first_block_number: 1,
            chain_config: ethrex_common::types::ChainConfig {
                chain_id: 1,
                cancun_time: Some(0),
                prague_time: Some(0),
                ..Default::default()
            },
            state_trie_root: None,
            storage_trie_roots: Default::default(),
        };

        // Block → SSZ (no BAL for pre-Amsterdam test block)
        let ssz_bytes = build_ssz_stateless_input(&header, &body, &witness, None)
            .expect("SSZ encoding should succeed");

        // The input has no place for the requests of a block that has them.
        let with_requests = BlockHeader {
            requests_hash: Some(H256::repeat_byte(0x01)),
            ..header.clone()
        };
        assert!(build_ssz_stateless_input(&with_requests, &body, &witness, None).is_err());

        // SSZ → deserialize → reconstruct Block
        let input = ethrex_guest_program::l1::decode_stateless_input(&ssz_bytes)
            .expect("SSZ deserialization should succeed");

        let reconstructed_block = ethrex_guest_program::l1::new_payload_request_to_block(
            &input.new_payload_request,
            crypto.as_ref(),
        )
        .expect("Block reconstruction should succeed");

        let reconstructed_hash = reconstructed_block.hash();

        // Compare field by field to make debugging easier
        assert_eq!(
            header.parent_hash, reconstructed_block.header.parent_hash,
            "parent_hash mismatch"
        );
        assert_eq!(
            header.coinbase, reconstructed_block.header.coinbase,
            "coinbase mismatch"
        );
        assert_eq!(
            header.state_root, reconstructed_block.header.state_root,
            "state_root mismatch"
        );
        assert_eq!(
            header.transactions_root, reconstructed_block.header.transactions_root,
            "transactions_root mismatch"
        );
        assert_eq!(
            header.receipts_root, reconstructed_block.header.receipts_root,
            "receipts_root mismatch"
        );
        assert_eq!(
            header.number, reconstructed_block.header.number,
            "number mismatch"
        );
        assert_eq!(
            header.gas_limit, reconstructed_block.header.gas_limit,
            "gas_limit mismatch"
        );
        assert_eq!(
            header.gas_used, reconstructed_block.header.gas_used,
            "gas_used mismatch"
        );
        assert_eq!(
            header.timestamp, reconstructed_block.header.timestamp,
            "timestamp mismatch"
        );
        assert_eq!(
            header.base_fee_per_gas, reconstructed_block.header.base_fee_per_gas,
            "base_fee_per_gas mismatch"
        );
        assert_eq!(
            header.prev_randao, reconstructed_block.header.prev_randao,
            "prev_randao mismatch"
        );
        assert_eq!(
            header.extra_data, reconstructed_block.header.extra_data,
            "extra_data mismatch"
        );
        assert_eq!(
            header.withdrawals_root, reconstructed_block.header.withdrawals_root,
            "withdrawals_root mismatch"
        );
        assert_eq!(
            header.blob_gas_used, reconstructed_block.header.blob_gas_used,
            "blob_gas_used mismatch"
        );
        assert_eq!(
            header.excess_blob_gas, reconstructed_block.header.excess_blob_gas,
            "excess_blob_gas mismatch"
        );
        assert_eq!(
            header.parent_beacon_block_root, reconstructed_block.header.parent_beacon_block_root,
            "parent_beacon_block_root mismatch"
        );
        assert_eq!(
            header.requests_hash, reconstructed_block.header.requests_hash,
            "requests_hash mismatch"
        );
        assert_eq!(
            header.logs_bloom, reconstructed_block.header.logs_bloom,
            "logs_bloom mismatch"
        );
        assert_eq!(
            header.difficulty, reconstructed_block.header.difficulty,
            "difficulty mismatch"
        );
        assert_eq!(
            header.nonce, reconstructed_block.header.nonce,
            "nonce mismatch"
        );
        assert_eq!(
            header.ommers_hash, reconstructed_block.header.ommers_hash,
            "ommers_hash mismatch"
        );

        // The final check: block hash must match
        assert_eq!(
            original_hash, reconstructed_hash,
            "Block hash mismatch after SSZ round-trip!\n  original:      {original_hash:?}\n  reconstructed: {reconstructed_hash:?}"
        );
    }

    /// Test that an Amsterdam block with a non-empty BAL round-trips correctly
    /// through SSZ: the reconstructed block_access_list_hash matches the
    /// original, so block.hash() is preserved end-to-end.
    ///
    /// This is the activation proof for Task 4 (feat/unify-stateless-validation-v2):
    /// once native_l2.json carries amsterdamTime:0, every produced block lands
    /// here and advance() can verify the hash.
    #[test]
    fn test_amsterdam_block_with_bal_roundtrip_preserves_hash() {
        let crypto = Arc::new(NativeCrypto);

        // Build a minimal BAL with one account entry.
        let bal = BlockAccessList::from_accounts(vec![AccountChanges::new(
            ethrex_common::Address::from([0xABu8; 20]),
        )]);
        let bal_hash = bal.compute_hash(&ethrex_crypto::NativeCrypto);

        // Build an Amsterdam block header: same as the Prague test but with
        // block_access_list_hash set to Some(bal_hash).
        let header = BlockHeader {
            parent_hash: H256::zero(),
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            coinbase: ethrex_common::Address::zero(),
            state_root: H256::from_low_u64_be(0xabcd),
            transactions_root: ethrex_common::types::compute_transactions_root(&[], &NativeCrypto),
            receipts_root: ethrex_common::types::compute_receipts_root(&[], &NativeCrypto),
            logs_bloom: Default::default(),
            number: 2,
            gas_limit: 30_000_000,
            gas_used: 0,
            timestamp: 2000,
            base_fee_per_gas: Some(7),
            prev_randao: H256::zero(),
            extra_data: bytes::Bytes::new(),
            withdrawals_root: Some(ethrex_common::types::compute_withdrawals_root(
                &[],
                &NativeCrypto,
            )),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(ethrex_common::types::requests::compute_requests_hash(&[])),
            // Amsterdam field — set to the BAL hash we'll encode in the SSZ payload.
            block_access_list_hash: Some(bal_hash),
            // EIP-7843: Amsterdam+ blocks carry a slot number; must survive round-trip.
            slot_number: Some(42),
            ..Default::default()
        };
        let body = BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let block = Block::new(header.clone(), body.clone());
        let original_hash = block.hash();

        // The witness chain_config must have Amsterdam active so chain_config_to_ssz
        // encodes it correctly.
        let witness = ExecutionWitness {
            codes: vec![],
            block_headers_bytes: vec![],
            first_block_number: 2,
            chain_config: ethrex_common::types::ChainConfig {
                chain_id: 1,
                cancun_time: Some(0),
                prague_time: Some(0),
                amsterdam_time: Some(0),
                ..Default::default()
            },
            state_trie_root: None,
            storage_trie_roots: Default::default(),
        };

        // Block → SSZ with the real BAL passed through.
        let ssz_bytes = build_ssz_stateless_input(&header, &body, &witness, Some(&bal))
            .expect("SSZ encoding should succeed for Amsterdam block with BAL");

        // SSZ → deserialize → reconstruct Block
        let input = ethrex_guest_program::l1::decode_stateless_input(&ssz_bytes)
            .expect("SSZ deserialization should succeed");

        let reconstructed_block = ethrex_guest_program::l1::new_payload_request_to_block(
            &input.new_payload_request,
            crypto.as_ref(),
        )
        .expect("Block reconstruction should succeed for Amsterdam block");

        // The reconstructed header must carry the same block_access_list_hash.
        assert_eq!(
            reconstructed_block.header.block_access_list_hash,
            Some(bal_hash),
            "block_access_list_hash must be reconstructed from the SSZ BAL payload"
        );

        // The final check: full block hash must match end-to-end.
        assert_eq!(
            original_hash,
            reconstructed_block.hash(),
            "Amsterdam block hash mismatch after BAL SSZ round-trip!\n  original:      {original_hash:?}\n  reconstructed: {:?}",
            reconstructed_block.hash()
        );
    }

    /// `count` items of `size` bytes, no byte equal to the one before it.
    fn item_bytes(count: usize, size: usize) -> Vec<u8> {
        (0u8..=255).cycle().take(count * size).collect()
    }

    /// Requests of every EIP-7685 type, encoded as block execution encodes them.
    fn requests_of_every_type() -> Vec<EncodedRequests> {
        use ethrex_common::types::requests::Deposit;

        let deposit = |index| Deposit {
            pub_key: [1; 48],
            withdrawal_credentials: [2; 32],
            amount: 32_000_000_000,
            signature: [3; 96],
            index,
        };
        vec![
            Requests::Deposit(vec![deposit(0), deposit(1)]).encode(),
            Requests::from_withdrawals_data(item_bytes(3, 76)).encode(),
            Requests::from_consolidation_data(item_bytes(1, 116)).encode(),
            Requests::from_builder_deposit_data(item_bytes(2, 184)).encode(),
            Requests::from_builder_exit_data(item_bytes(1, 68)).encode(),
        ]
    }

    /// The non-empty entries of `requests`, the ones `compute_requests_hash` reads.
    fn non_empty(requests: &[EncodedRequests]) -> Vec<bytes::Bytes> {
        requests
            .iter()
            .filter(|request| !request.is_empty())
            .map(|request| request.0.clone())
            .collect()
    }

    #[test]
    fn requests_of_every_type_convert_to_ssz_with_their_hash() {
        use ethrex_common::types::requests::compute_requests_hash;

        let encoded = requests_of_every_type();
        let ssz = encoded_requests_to_ssz(&encoded).unwrap();
        assert_eq!(
            (
                ssz.deposits.len(),
                ssz.withdrawals.len(),
                ssz.consolidations.len(),
                ssz.builder_deposits.len(),
                ssz.builder_exits.len()
            ),
            (2, 3, 1, 2, 1)
        );
        let converted = ssz.to_encoded_requests();
        assert_eq!(non_empty(&converted), non_empty(&encoded));
        assert_eq!(
            compute_requests_hash(&converted),
            compute_requests_hash(&encoded)
        );

        // A block lists only the request types it has requests of.
        let withdrawals = Requests::from_withdrawals_data(item_bytes(2, 76)).encode();
        let sparse = vec![withdrawals.clone()];
        let ssz = encoded_requests_to_ssz(&sparse).unwrap();
        assert_eq!(ssz.deposits.len(), 0);
        assert_eq!(ssz.withdrawals.len(), 2);
        let converted = ssz.to_encoded_requests();
        assert_eq!(non_empty(&converted), vec![withdrawals.0.clone()]);
        assert_eq!(
            compute_requests_hash(&converted),
            compute_requests_hash(&sparse)
        );

        // Execution yields an entry per type even with no request of it: the type byte
        // alone. Listed beside a type with requests, such an entry is refused.
        let no_deposit = Requests::Deposit(vec![]).encode();
        let no_consolidation = Requests::from_consolidation_data(vec![]).encode();
        for listed in [
            vec![no_deposit.clone(), withdrawals.clone()],
            vec![withdrawals.clone(), no_consolidation.clone()],
            vec![no_deposit, withdrawals, no_consolidation],
        ] {
            assert!(encoded_requests_to_ssz(&listed).is_err());
        }
    }

    #[test]
    fn malformed_request_entries_are_refused() {
        let entry = |bytes: Vec<u8>| EncodedRequests(bytes.into());
        let typed =
            |request_type: u8, payload: Vec<u8>| entry([vec![request_type], payload].concat());
        for (case, requests) in [
            ("unknown type", vec![entry(vec![0x05])]),
            (
                "unknown type with items",
                vec![typed(0xff, item_bytes(1, 76))],
            ),
            ("no request type", vec![entry(vec![])]),
            (
                "repeated type",
                vec![
                    typed(WITHDRAWAL_REQUEST_TYPE, item_bytes(1, 76)),
                    typed(WITHDRAWAL_REQUEST_TYPE, item_bytes(1, 76)),
                ],
            ),
            (
                "types out of order",
                vec![
                    typed(CONSOLIDATION_REQUEST_TYPE, item_bytes(1, 116)),
                    typed(WITHDRAWAL_REQUEST_TYPE, item_bytes(1, 76)),
                ],
            ),
            (
                "truncated withdrawal",
                vec![typed(WITHDRAWAL_REQUEST_TYPE, item_bytes(1, 75))],
            ),
            (
                "withdrawal with a byte too many",
                vec![typed(WITHDRAWAL_REQUEST_TYPE, item_bytes(1, 77))],
            ),
            (
                "truncated deposit",
                vec![typed(DEPOSIT_REQUEST_TYPE, item_bytes(2, 192).split_off(1))],
            ),
            (
                "truncated builder exit",
                vec![typed(BUILDER_EXIT_REQUEST_TYPE, item_bytes(1, 67))],
            ),
        ] {
            assert!(
                encoded_requests_to_ssz(&requests).is_err(),
                "{case} is accepted"
            );
        }

        // The type byte of a known type with no request after it.
        for request_type in [
            DEPOSIT_REQUEST_TYPE,
            WITHDRAWAL_REQUEST_TYPE,
            CONSOLIDATION_REQUEST_TYPE,
            BUILDER_DEPOSIT_REQUEST_TYPE,
            BUILDER_EXIT_REQUEST_TYPE,
        ] {
            let error = encoded_requests_to_ssz(&[typed(request_type, Vec::new())])
                .expect_err("a request type listed without a request is accepted");
            assert!(
                error.contains("without a request"),
                "{request_type:#04x}: {error}"
            );
        }
    }

    /// A block whose header commits to requests rebuilds, from the stateless input, into the
    /// same block: same `requests_hash`, same hash.
    #[test]
    fn block_with_requests_keeps_its_hash_through_the_stateless_input() {
        use ethrex_common::constants::DEFAULT_REQUESTS_HASH;
        use ethrex_common::types::requests::compute_requests_hash;

        let crypto = Arc::new(NativeCrypto);
        let requests = vec![
            Requests::from_withdrawals_data(item_bytes(2, 76)).encode(),
            Requests::from_consolidation_data(item_bytes(1, 116)).encode(),
        ];
        let header = BlockHeader {
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            state_root: H256::from_low_u64_be(0x1234),
            transactions_root: ethrex_common::types::compute_transactions_root(&[], &NativeCrypto),
            receipts_root: ethrex_common::types::compute_receipts_root(&[], &NativeCrypto),
            number: 1,
            gas_limit: 30_000_000,
            timestamp: 1000,
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(ethrex_common::types::compute_withdrawals_root(
                &[],
                &NativeCrypto,
            )),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(compute_requests_hash(&requests)),
            slot_number: Some(42),
            ..Default::default()
        };
        assert_ne!(header.requests_hash, Some(*DEFAULT_REQUESTS_HASH));
        let body = BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let original_hash = Block::new(header.clone(), body.clone()).hash();
        let witness = ExecutionWitness {
            codes: vec![],
            block_headers_bytes: vec![],
            first_block_number: 1,
            chain_config: ethrex_common::types::ChainConfig {
                chain_id: 1,
                cancun_time: Some(0),
                prague_time: Some(0),
                ..Default::default()
            },
            state_trie_root: None,
            storage_trie_roots: Default::default(),
        };
        let rebuild = |ssz_bytes: Vec<u8>| {
            let input = ethrex_guest_program::l1::decode_stateless_input(&ssz_bytes).unwrap();
            ethrex_guest_program::l1::new_payload_request_to_block(
                &input.new_payload_request,
                crypto.as_ref(),
            )
            .unwrap()
        };

        let rebuilt = rebuild(
            build_ssz_stateless_input_with_requests(&header, &body, &witness, None, &requests)
                .unwrap(),
        );
        assert_eq!(rebuilt.header.requests_hash, header.requests_hash);
        assert_eq!(rebuilt.hash(), original_hash);

        // Without its requests, the input would describe another block, so it is refused.
        let error = build_ssz_stateless_input(&header, &body, &witness, None)
            .expect_err("a block with requests is encoded without them");
        assert!(error.contains("the header commits to"), "{error}");

        // Requests other than the ones the header commits to are refused.
        let fewer = requests.get(..1).unwrap();
        assert!(
            build_ssz_stateless_input_with_requests(&header, &body, &witness, None, fewer).is_err()
        );
        // So are the same requests listed with the type-only entry execution yields for a
        // type it has no request of.
        let with_type_only_entry =
            [vec![Requests::Deposit(vec![]).encode()], requests.clone()].concat();
        assert!(
            build_ssz_stateless_input_with_requests(
                &header,
                &body,
                &witness,
                None,
                &with_type_only_entry
            )
            .is_err()
        );
        let mut no_requests_header = header;
        no_requests_header.requests_hash = Some(*DEFAULT_REQUESTS_HASH);
        assert!(
            build_ssz_stateless_input_with_requests(
                &no_requests_header,
                &body,
                &witness,
                None,
                &requests
            )
            .is_err()
        );
        // Without requests to carry, both builders give the input that rebuilds the block.
        let ssz_bytes =
            build_ssz_stateless_input(&no_requests_header, &body, &witness, None).unwrap();
        assert_eq!(
            ssz_bytes,
            build_ssz_stateless_input_with_requests(
                &no_requests_header,
                &body,
                &witness,
                None,
                &[]
            )
            .unwrap()
        );
        assert_eq!(
            rebuild(ssz_bytes).hash(),
            Block::new(no_requests_header, body).hash()
        );
    }

    /// The block rebuilt from the stateless input always has a `requests_hash`. A header that
    /// commits to no requests rebuilds into the same block, and a header without the field,
    /// which has another hash, is refused.
    #[test]
    fn a_header_without_a_requests_hash_is_not_one_that_commits_to_no_requests() {
        use ethrex_common::constants::DEFAULT_REQUESTS_HASH;

        let commits_to_none = BlockHeader {
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            transactions_root: ethrex_common::types::compute_transactions_root(&[], &NativeCrypto),
            number: 1,
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(ethrex_common::types::compute_withdrawals_root(
                &[],
                &NativeCrypto,
            )),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(*DEFAULT_REQUESTS_HASH),
            slot_number: Some(42),
            ..Default::default()
        };
        // Reset by hand: a cloned header keeps the hash cached by the original.
        let without_the_field = BlockHeader {
            hash: Default::default(),
            requests_hash: None,
            ..commits_to_none.clone()
        };
        let body = BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let witness = ExecutionWitness {
            codes: vec![],
            block_headers_bytes: vec![],
            first_block_number: 1,
            chain_config: Default::default(),
            state_trie_root: None,
            storage_trie_roots: Default::default(),
        };

        let ssz_bytes = build_ssz_stateless_input(&commits_to_none, &body, &witness, None).unwrap();
        let input = ethrex_guest_program::l1::decode_stateless_input(&ssz_bytes).unwrap();
        let rebuilt = ethrex_guest_program::l1::new_payload_request_to_block(
            &input.new_payload_request,
            &NativeCrypto,
        )
        .unwrap();
        assert_eq!(rebuilt.hash(), commits_to_none.hash());
        assert_ne!(rebuilt.hash(), without_the_field.hash());

        for result in [
            build_ssz_stateless_input(&without_the_field, &body, &witness, None),
            build_ssz_stateless_input_with_requests(&without_the_field, &body, &witness, None, &[]),
        ] {
            let error = result.expect_err("a header without a requests hash is encoded");
            assert!(error.contains("no requests hash"), "{error}");
        }
    }

    /// A contract that reports the last block number has no next block to advance: the
    /// advancer says so instead of going on to look one up.
    #[tokio::test]
    async fn the_advancer_refuses_an_on_chain_block_number_without_a_next_one() {
        use axum::{Json, Router};
        use ethrex_l2_rpc::signer::LocalSigner;
        use ethrex_storage::EngineType;

        // An L1 node that answers every `eth_call` with `u64::MAX`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let l1_node = Router::new().fallback(|| async {
            Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": format!("{:#066x}", u64::MAX),
            }))
        });
        tokio::spawn(async move { axum::serve(listener, l1_node).await });

        let store = Store::new("in-mem", EngineType::InMemory).unwrap();
        let mut advancer = NativeL1Advancer::new(
            EthClient::new(url.parse().unwrap()).unwrap(),
            Address::zero(),
            LocalSigner::new(secp256k1::SecretKey::from_slice(&[7; 32]).unwrap()).into(),
            store.clone(),
            StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap(),
            Arc::new(Blockchain::default_with_store(store)),
            1_000,
        );
        let outcome = advancer.advance_next_block().await;
        assert!(
            matches!(
                outcome,
                Err(NativeL1AdvancerError::InvalidSettledBlock {
                    number: u64::MAX,
                    ..
                })
            ),
            "{outcome:?}"
        );
    }

    /// A block whose transaction queues an EIP-7002 withdrawal request commits to that
    /// request. The EXECUTE input gets it from the execution that generates the witness, and
    /// rebuilds into the same block. The precompile rejects it, so nothing is settled with it.
    #[tokio::test]
    async fn the_advancer_carries_the_requests_its_block_executes_to() {
        use ethrex_blockchain::{
            BlockchainOptions,
            payload::{BuildPayloadArgs, create_payload},
        };
        use ethrex_common::constants::DEFAULT_REQUESTS_HASH;
        use ethrex_common::types::requests::compute_requests_hash;
        use ethrex_common::types::{
            EIP1559Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Transaction, TxKind,
        };
        use ethrex_l2_rpc::signer::{LocalSigner, Signable};
        use ethrex_storage::EngineType;

        // The native L2 genesis deploys the EIP-7002 queue, empty, so its fee is 1 wei.
        let genesis_file = std::fs::File::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/native_l2.json"
        ))
        .unwrap();
        let mut genesis: Genesis =
            serde_json::from_reader(std::io::BufReader::new(genesis_file)).unwrap();
        let signer: Signer =
            LocalSigner::new(secp256k1::SecretKey::from_slice(&[7; 32]).unwrap()).into();
        genesis.alloc.insert(
            signer.address(),
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10).pow(U256::from(18)),
                nonce: 0,
            },
        );
        let mut store = Store::new("in-mem", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());

        // The request: a validator public key, then the amount, big-endian.
        let withdrawal_queue: Address = "0x00000961ef480eb55e80d19ad83579a64c007002"
            .parse()
            .unwrap();
        let validator_pubkey = [0xab; 48];
        let mut calldata = validator_pubkey.to_vec();
        calldata.extend_from_slice(&1_000u64.to_be_bytes());
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: store.get_chain_config().chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(10_000_000_000u64),
            // Queueing the request takes about 575,000 gas at Amsterdam.
            gas_limit: 1_000_000,
            to: TxKind::Call(withdrawal_queue),
            value: U256::one(),
            data: calldata.into(),
            ..Default::default()
        });
        tx.sign_inplace(&signer).await.unwrap();
        blockchain.add_transaction_to_pool(tx).await.unwrap();

        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: Some(1),
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: genesis_header.gas_limit,
        };
        let payload = create_payload(&args, &store, Bytes::new()).unwrap();
        let block = blockchain.build_payload(payload).unwrap().payload;
        assert_eq!(block.body.transactions.len(), 1);
        assert!(
            block
                .header
                .requests_hash
                .is_some_and(|hash| hash != *DEFAULT_REQUESTS_HASH),
            "the block dequeues the withdrawal request"
        );

        // The execution that generates the witness also yields the deposit and consolidation
        // types, each as its type byte alone since the block has no request of either.
        let (_, outputs) = blockchain
            .generate_witness_and_outputs_for_blocks_with_fee_configs(
                std::slice::from_ref(&block),
                None,
            )
            .await
            .unwrap();
        assert_eq!(outputs.len(), 1);
        let output = outputs.first().unwrap();
        assert_eq!(
            output
                .block_access_list
                .as_ref()
                .map(|bal| bal.compute_hash(&NativeCrypto)),
            block.header.block_access_list_hash
        );
        let type_only: Vec<u8> = output
            .requests
            .iter()
            .map(Requests::encode)
            .filter(|request| request.is_empty())
            .filter_map(|request| request.0.first().copied())
            .collect();
        assert!(
            type_only.contains(&DEPOSIT_REQUEST_TYPE)
                && type_only.contains(&CONSOLIDATION_REQUEST_TYPE),
            "{type_only:?}"
        );

        // The advancer lists the withdrawal type alone.
        let requests = listed_requests(&output.requests);
        assert_eq!(requests.len(), 1, "request types listed");
        let withdrawals = requests.first().unwrap();
        assert_eq!(withdrawals.0.first(), Some(&WITHDRAWAL_REQUEST_TYPE));
        assert!(!withdrawals.is_empty());
        assert_eq!(
            Some(compute_requests_hash(&requests)),
            block.header.requests_hash
        );
        let ssz_requests = encoded_requests_to_ssz(&requests).unwrap();
        assert_eq!(ssz_requests.withdrawals.len(), 1);
        let withdrawal = ssz_requests.withdrawals.iter().next().unwrap();
        assert_eq!(withdrawal.source_address.0, signer.address().0);
        assert_eq!(withdrawal.validator_pubkey, validator_pubkey);
        assert_eq!(withdrawal.amount, 1_000);

        let ssz_bytes = execute_input(&blockchain, &block).await.unwrap();
        let input = ethrex_guest_program::l1::decode_stateless_input(&ssz_bytes).unwrap();
        let rebuilt = ethrex_guest_program::l1::new_payload_request_to_block(
            &input.new_payload_request,
            &NativeCrypto,
        )
        .unwrap();
        assert_eq!(rebuilt.header.requests_hash, block.header.requests_hash);
        assert_eq!(rebuilt.hash(), block.hash());

        // A header that commits to other requests than the block executes to, none included, is
        // refused.
        for commitment in [H256::repeat_byte(0x11), *DEFAULT_REQUESTS_HASH] {
            let mut other_commitment = block.clone();
            other_commitment.header.requests_hash = Some(commitment);
            let error = execute_input(&blockchain, &other_commitment)
                .await
                .expect_err("the block does not execute to the requests of its header");
            assert!(
                error.to_string().contains("the header commits to"),
                "{error}"
            );
        }

        // The precompile rejects the requests, so there is no input to settle the block with,
        // not even a stored one.
        let rollup_store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
        for stored in [false, true] {
            if stored {
                let input = ssz_bytes.clone();
                rollup_store
                    .store_execute_input(block.header.number, block.hash(), input)
                    .await
                    .unwrap();
            }
            let error = settlement_input(&rollup_store, &blockchain, &block)
                .await
                .expect_err("the block has a request, which EXECUTE rejects");
            assert!(
                error
                    .to_string()
                    .contains("the block has execution requests"),
                "stored: {stored}, {error}"
            );
        }
    }
}
