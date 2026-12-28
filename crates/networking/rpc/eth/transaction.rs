use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;

use crate::{
    cache::{RpcResultCache, TxLocation},
    eth::block,
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler, TypedRpcHandler},
    types::{
        block::block_blob_base_fee,
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag},
        receipt::RpcReceipt,
        transaction::{RpcTransaction, SendRawTransactionRequest},
    },
    utils::RpcErr,
};
use ethrex_blockchain::{
    Blockchain,
    vm::{StateOverride, StoreVmDatabase},
};
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, GAS_PER_BLOB},
    types::{
        AccessListEntry, BlockHash, BlockHeader, BlockNumber, ChainConfig, Fork,
        GenericTransaction, Transaction, TxKind, TxType,
    },
};

use crate::types::{block_override::BlockOverrideSet, state_override::StateOverrideSet};

use ethrex_storage::Store;

use ethrex_vm::{
    ExecutionResult, VmDatabase,
    backends::{ExecutionGasCap, levm::get_max_allowed_gas_limit},
};
use serde::Serialize;

use serde_json::{Value, value::RawValue};
use tracing::debug;

/// Allowed upward overestimation before the estimate's binary search stops, matching
/// geth's `estimateGasErrorRatio` (`internal/ethapi/api.go`). geth's rationale is that a
/// perfect estimate is not worth extra execution when callers bump by 20-25% anyway, and
/// that for a transaction which inspects its own remaining gas the true minimum is not
/// even the useful answer. Only reached when the fast path below cannot answer.
pub const ESTIMATE_ERROR_RATIO: f64 = 0.015;

pub const CALL_STIPEND: u64 = 2_300; // Free gas given at beginning of call.
pub const TRANSACTION_GAS: u64 = 21_000; // Per transaction not creating a contract. NOTE: Not payable on data of calls between transactions.

#[derive(Default)]
pub struct CallRequest {
    pub transaction: GenericTransaction,
    pub block: Option<BlockIdentifierOrHash>,
    /// Optional 3rd JSON-RPC param: geth State Override Set.
    pub state_overrides: Option<StateOverrideSet>,
    /// Optional 4th JSON-RPC param: geth Block Override Set.
    pub block_overrides: Option<BlockOverrideSet>,
}

pub struct GetTransactionByBlockNumberAndIndexRequest {
    pub block: BlockIdentifier,
    pub transaction_index: usize,
}

/// `eth_getRawTransactionByBlockHashAndIndex` / `...ByBlockNumberAndIndex`.
/// `BlockIdentifierOrHash` covers both spellings with one handler.
pub struct GetRawTransactionByBlockAndIndex {
    pub block: BlockIdentifierOrHash,
    pub transaction_index: usize,
}

pub struct GetTransactionByBlockHashAndIndexRequest {
    pub block: BlockHash,
    pub transaction_index: usize,
}

pub struct GetTransactionByHashRequest {
    pub transaction_hash: H256,
}

pub struct GetTransactionReceiptRequest {
    pub transaction_hash: H256,
}

#[derive(Default)]
pub struct CreateAccessListRequest {
    pub transaction: GenericTransaction,
    pub block: Option<BlockIdentifierOrHash>,
    /// Optional 3rd JSON-RPC param: geth State Override Set.
    ///
    /// An ethrex extension: geth's `eth_createAccessList` takes two params only
    /// (transaction, block) and accepts no override sets at all. Accepting a state
    /// override is a superset of geth's contract, so geth-shaped requests still work.
    /// A 4th param is rejected at parse time.
    pub state_overrides: Option<StateOverrideSet>,
}
#[derive(Default)]
pub struct EstimateGasRequest {
    pub transaction: GenericTransaction,
    pub block: Option<BlockIdentifierOrHash>,
    /// Optional 3rd JSON-RPC param: geth State Override Set.
    pub state_overrides: Option<StateOverrideSet>,
    /// Optional 4th JSON-RPC param: geth Block Override Set.
    pub block_overrides: Option<BlockOverrideSet>,
}

pub struct GetRawTransaction {
    pub transaction_hash: H256,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessListResult {
    access_list: Vec<AccessListEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(with = "ethrex_common::serde_utils::u64::hex_str")]
    gas_used: u64,
}

impl RpcHandler for CallRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<CallRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.is_empty() {
            return Err(RpcErr::BadParams("No params provided".to_owned()));
        }
        if params.len() > 4 {
            return Err(RpcErr::BadParams(format!(
                "Expected one to four params and {} were provided",
                params.len()
            )));
        }
        let block = match params.get(1) {
            // Differentiate between missing and bad block param
            Some(value) => Some(BlockIdentifierOrHash::parse_param(value, 1)?),
            None => None,
        };
        let state_overrides = match params.get(2) {
            Some(value) if value.get() != "null" => Some(serde_json::from_str(value.get())?),
            _ => None,
        };
        let block_overrides = match params.get(3) {
            Some(value) if value.get() != "null" => Some(serde_json::from_str(value.get())?),
            _ => None,
        };
        Ok(CallRequest {
            transaction: serde_json::from_str(params[0].get())?,
            block,
            state_overrides,
            block_overrides,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(context).await.map(Value::String)
    }
}

impl TypedRpcHandler for CallRequest {
    type Output = String;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<String, RpcErr> {
        let block = self
            .block
            .clone()
            .unwrap_or(BlockIdentifierOrHash::Identifier(BlockIdentifier::default()));
        debug!("Requested call on block: {}", block);
        let Some(header) = block.resolve_block_header(&context.storage).await? else {
            return Err(block.not_found());
        };
        let chain_config = context.storage.get_chain_config();
        // Built once and handed down. `None` means the call runs against the real header.
        let effective_header = match self.block_overrides.as_ref().filter(|b| !b.is_empty()) {
            Some(bo) => Some(bo.apply_to(header.clone(), &chain_config)?),
            None => None,
        };
        // Acquire bounded queue + execution permit BEFORE cloning state overrides and tx inputs.
        let permit = crate::eth::acquire_rpc_evm_permit(
            crate::eth::RpcEvmClass::Light,
            None,
            "eth_call queue timeout",
        )
        .await?;
        let state_overrides_req = self.state_overrides.clone();
        let transaction_req = self.transaction.clone();
        let storage = context.storage;
        let blockchain = context.blockchain;
        let rpc_gas_cap = context.rpc_gas_cap;
        let output = crate::eth::spawn_rpc_evm_blocking(permit, move || {
            let env_header = effective_header.as_ref().unwrap_or(&header);
            let state_overrides = convert_state_overrides(
                state_overrides_req,
                &blockchain,
                &chain_config,
                env_header,
            )?;
            // Bounded by the node's RPC gas cap, whatever the request asks for.
            let mut transaction = transaction_req;
            transaction.gas = Some(simulation_gas_limit(
                transaction.gas,
                env_header,
                chain_config.fork(env_header.timestamp),
                rpc_gas_cap,
            ));
            // Nothing an `eth_call` runs is ever submitted, so after Amsterdam it may spend its
            // whole gas limit on execution, as geth lets it (the EIP-8037 execution cap is lifted).
            let result = simulate_tx_with_overrides(
                &transaction,
                &header,
                effective_header.as_ref(),
                storage,
                blockchain,
                state_overrides.as_ref(),
                ExecutionGasCap::Lifted,
            )?;
            Ok(result.output())
        })
        .await?;
        Ok(format!("0x{output:#x}"))
    }
}

impl RpcHandler for GetTransactionByBlockNumberAndIndexRequest {
    fn parse(
        params: &Option<Vec<Box<RawValue>>>,
    ) -> Result<GetTransactionByBlockNumberAndIndexRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams(format!(
                "Expected two params and {} were provided",
                params.len()
            )));
        };
        let index_as_string: String = serde_json::from_str(params[1].get())?;
        Ok(GetTransactionByBlockNumberAndIndexRequest {
            block: BlockIdentifier::parse_param(&params[0], 0)?,
            transaction_index: usize::from_str_radix(index_as_string.trim_start_matches("0x"), 16)
                .map_err(|error| RpcErr::BadParams(error.to_string()))?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let tx = self.handle_typed(context).await?;
        serde_json::to_value(tx).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetTransactionByBlockNumberAndIndexRequest {
    type Output = Option<RpcTransaction>;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<Option<RpcTransaction>, RpcErr> {
        debug!(
            "Requested transaction at index: {} of block with number: {}",
            self.transaction_index, self.block,
        );
        let block_number = match self.block.resolve_block_number(&context.storage).await? {
            Some(block_number) => block_number,
            _ => return Ok(None),
        };
        let Some((block_hash, tx)) =
            canonical_transaction_at(&context.storage, block_number, self.transaction_index)
                .await?
        else {
            return Ok(None);
        };
        mined_transaction(
            &context.storage,
            tx,
            block_number,
            block_hash,
            self.transaction_index,
        )
        .map(Some)
    }
}

impl RawRpcHandler for GetTransactionByBlockNumberAndIndexRequest {
    /// [`TypedRpcHandler::handle_typed`]'s transaction serialized, kept by its block's hash
    /// and its index. A transaction not found by the canonical hash and index is answered
    /// as `handle_typed` answers it, pruned history included.
    ///
    /// A kept transaction of a block whose number is known without reading the database is
    /// answered before any await; any other is answered in a boxed future, so a kept one is
    /// answered without allocating it.
    async fn handle_raw(&self, context: RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!(
            "Requested transaction at index: {} of block with number: {}",
            self.transaction_index, self.block,
        );
        if let Some(number) = self.block.number_in_memory(&context.storage)
            && let Some(block_hash) = context.storage.get_canonical_block_hash_sync(number)?
            && let Some(json) = context
                .result_cache
                .cached_transaction(&block_hash, self.transaction_index)
        {
            return Ok(RpcOutput::Raw(json));
        }
        Box::pin(async move {
            if let Some(number) = self.block.resolve_block_number(&context.storage).await?
                && let Some(block_hash) = context.storage.get_canonical_block_hash_sync(number)?
                && let Some(json) =
                    serialized_transaction(&context, number, block_hash, self.transaction_index)
                        .await?
            {
                return Ok(RpcOutput::Raw(json));
            }
            RpcOutput::serialize(&self.handle_typed(context).await?)
        })
        .await
    }
}

/// The transaction at `index` of block `block_hash`, number `number`, serialized as the
/// transaction getters answer it, from the result cache or read, built and kept there;
/// `None` when the block has no body or no such transaction, which is not kept. On a miss
/// the body is read, the sender recovered and the result serialized in one hop off the
/// async workers.
async fn serialized_transaction(
    context: &RpcApiContext,
    number: BlockNumber,
    block_hash: BlockHash,
    index: usize,
) -> Result<Option<Bytes>, RpcErr> {
    if let Some(json) = context.result_cache.cached_transaction(&block_hash, index) {
        return Ok(Some(json));
    }
    let storage = context.storage.clone();
    let json = block::run_build(context, false, move || {
        let Some(transaction) =
            storage.get_transaction_by_location_sync(block_hash, index as u64)?
        else {
            return Ok(None);
        };
        let transaction = mined_transaction(&storage, transaction, number, block_hash, index)?;
        block::serialize_result(&transaction).map(Some)
    })
    .await?;
    if let Some(json) = &json {
        context
            .result_cache
            .insert_transaction(block_hash, index, json.clone());
    }
    Ok(json)
}

/// `transaction`, at `index` in block `block_hash`, number `number`, as the transaction
/// getters answer it. The block's header is read only for the types whose `gasPrice` they
/// give at the block's base fees.
fn mined_transaction(
    storage: &Store,
    transaction: Transaction,
    number: BlockNumber,
    block_hash: BlockHash,
    index: usize,
) -> Result<RpcTransaction, RpcErr> {
    let tx_type = transaction.tx_type();
    let transaction =
        RpcTransaction::build(transaction, Some(number), Some(block_hash), Some(index))?;
    if matches!(
        tx_type,
        TxType::Legacy | TxType::EIP2930 | TxType::Privileged
    ) {
        return Ok(transaction);
    }
    let header = storage
        .get_block_header_by_hash(block_hash)?
        .ok_or_else(|| RpcErr::Internal(format!("Header of block {block_hash:#x} not found")))?;
    let blob_base_fee = if tx_type == TxType::Frame {
        block_blob_base_fee(&header, &storage.get_chain_config())
    } else {
        U256::zero()
    };
    Ok(transaction.with_block_fees(header.base_fee_per_gas, blob_base_fee))
}

/// The transaction at `index` of block `block_hash`, canonical or not, with the block's
/// number, decoding only that transaction of the body; `None` when there is no such block or
/// transaction. A miss is read again through [`block::block_parts`], for the reason given in
/// [`canonical_transaction_at`].
async fn transaction_in_block(
    storage: &Store,
    block_hash: BlockHash,
    index: usize,
) -> Result<Option<(BlockNumber, Transaction)>, RpcErr> {
    let Some(header) = storage.get_block_header_by_hash(block_hash)? else {
        return Ok(None);
    };
    if let Some(transaction) = storage
        .get_transaction_by_location(block_hash, index as u64)
        .await?
    {
        return Ok(Some((header.number, transaction)));
    }
    let Some((header, body)) = block::block_parts(storage, block_hash).await? else {
        return Ok(None);
    };
    Ok(body
        .transactions
        .into_iter()
        .nth(index)
        .map(|transaction| (header.number, transaction)))
}

/// The transaction at `index` of canonical block `number`, with the block's hash, decoding
/// only that transaction of the body; `None` when there is no such block or transaction.
///
/// A miss is read again through [`block::get_block_body`], whose whole body tells a
/// missing body from an index past its last transaction: a body missing below the earliest
/// block with history is pruned history, as the by-index getters always reported it.
async fn canonical_transaction_at(
    storage: &Store,
    number: BlockNumber,
    index: usize,
) -> Result<Option<(BlockHash, Transaction)>, RpcErr> {
    if let Some(block_hash) = storage.get_canonical_block_hash_sync(number)?
        && let Some(transaction) = storage
            .get_transaction_by_location(block_hash, index as u64)
            .await?
    {
        return Ok(Some((block_hash, transaction)));
    }
    let Some(body) = block::get_block_body(storage, number).await? else {
        return Ok(None);
    };
    let Some(header) = storage.get_block_header(number)? else {
        return Ok(None);
    };
    Ok(body
        .transactions
        .into_iter()
        .nth(index)
        .map(|transaction| (header.hash(), transaction)))
}

impl RpcHandler for GetTransactionByBlockHashAndIndexRequest {
    fn parse(
        params: &Option<Vec<Box<RawValue>>>,
    ) -> Result<GetTransactionByBlockHashAndIndexRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams(format!(
                "Expected two param and {} were provided",
                params.len()
            )));
        };
        let index_as_string: String = serde_json::from_str(params[1].get())?;
        Ok(GetTransactionByBlockHashAndIndexRequest {
            block: serde_json::from_str(params[0].get())?,
            transaction_index: usize::from_str_radix(index_as_string.trim_start_matches("0x"), 16)
                .map_err(|error| RpcErr::BadParams(error.to_string()))?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let tx = self.handle_typed(context).await?;
        serde_json::to_value(tx).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetTransactionByBlockHashAndIndexRequest {
    type Output = Option<RpcTransaction>;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<Option<RpcTransaction>, RpcErr> {
        debug!(
            "Requested transaction at index: {} of block with hash: {:#x}",
            self.transaction_index, self.block,
        );
        let Some((block_number, tx)) =
            transaction_in_block(&context.storage, self.block, self.transaction_index).await?
        else {
            return Ok(None);
        };
        mined_transaction(
            &context.storage,
            tx,
            block_number,
            self.block,
            self.transaction_index,
        )
        .map(Some)
    }
}

impl RawRpcHandler for GetTransactionByBlockHashAndIndexRequest {
    /// [`TypedRpcHandler::handle_typed`]'s transaction serialized, kept by its block's hash
    /// and its index: the hash names one block, canonical or not, which never changes. A
    /// transaction not found is answered as `handle_typed` answers it, pruned history
    /// included.
    ///
    /// A kept transaction is answered before any await; any other is answered in a boxed
    /// future, so a kept one is answered without allocating it.
    async fn handle_raw(&self, context: RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!(
            "Requested transaction at index: {} of block with hash: {:#x}",
            self.transaction_index, self.block,
        );
        if let Some(json) = context
            .result_cache
            .cached_transaction(&self.block, self.transaction_index)
        {
            return Ok(RpcOutput::Raw(json));
        }
        Box::pin(async move {
            if let Some(number) = context.storage.get_block_number_sync(self.block)?
                && let Some(json) =
                    serialized_transaction(&context, number, self.block, self.transaction_index)
                        .await?
            {
                return Ok(RpcOutput::Raw(json));
            }
            RpcOutput::serialize(&self.handle_typed(context).await?)
        })
        .await
    }
}

impl RpcHandler for GetTransactionByHashRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetTransactionByHashRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams(format!(
                "Expected one param and {} were provided",
                params.len()
            )));
        };
        Ok(GetTransactionByHashRequest {
            transaction_hash: serde_json::from_str(params[0].get())?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let transaction = self.handle_typed(context).await?;
        serde_json::to_value(transaction).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetTransactionByHashRequest {
    type Output = Option<RpcTransaction>;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<Option<RpcTransaction>, RpcErr> {
        let storage = &context.storage;
        debug!(
            "Requested transaction with hash: {:#x}",
            self.transaction_hash,
        );
        let transaction = if let Some((block_number, block_hash, index)) = storage
            .get_transaction_location(self.transaction_hash)
            .await?
        {
            let Some(tx) = storage
                .get_transaction_by_location(block_hash, index)
                .await?
            else {
                return Ok(None);
            };
            mined_transaction(storage, tx, block_number, block_hash, index as usize)?
        } else {
            let Some(tx) = context
                .blockchain
                .mempool
                .get_transaction_by_hash(self.transaction_hash)?
            else {
                return Ok(None);
            };
            RpcTransaction::build(tx, None, None, None)?
        };
        Ok(Some(transaction))
    }
}

impl RawRpcHandler for GetTransactionByHashRequest {
    /// [`TypedRpcHandler::handle_typed`]'s transaction serialized: one in a canonical block
    /// is found without leaving the async worker and answered from the result cache before
    /// any await, or read, built and kept there in a boxed future, so a kept one is
    /// answered without allocating it; a pending one is answered from the mempool, never
    /// kept.
    async fn handle_raw(&self, context: RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!(
            "Requested transaction with hash: {:#x}",
            self.transaction_hash,
        );
        let Some((number, block_hash, index)) = resolve_tx_location_cached(
            &context.storage,
            &context.result_cache,
            self.transaction_hash,
        )?
        else {
            let transaction = context
                .blockchain
                .mempool
                .get_transaction_by_hash(self.transaction_hash)?
                .map(|tx| RpcTransaction::build(tx, None, None, None))
                .transpose()?;
            return RpcOutput::serialize(&transaction);
        };
        if let Some(json) = context
            .result_cache
            .cached_transaction(&block_hash, index as usize)
        {
            return Ok(RpcOutput::Raw(json));
        }
        Box::pin(async move {
            let json = serialized_transaction(&context, number, block_hash, index as usize).await?;
            Ok(json.map_or_else(
                || RpcOutput::Raw(Bytes::from_static(b"null")),
                RpcOutput::Raw,
            ))
        })
        .await
    }
}

impl RpcHandler for GetTransactionReceiptRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetTransactionReceiptRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams(format!(
                "Expected one param and {} were provided",
                params.len()
            )));
        };
        Ok(GetTransactionReceiptRequest {
            transaction_hash: serde_json::from_str(params[0].get())?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let receipt = self.handle_typed(context).await?;
        serde_json::to_value(receipt).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetTransactionReceiptRequest {
    type Output = Option<RpcReceipt>;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<Option<RpcReceipt>, RpcErr> {
        let storage = &context.storage;
        debug!(
            "Requested receipt for transaction {:#x}",
            self.transaction_hash,
        );
        let (_block_number, block_hash, index) = match storage
            .get_transaction_location(self.transaction_hash)
            .await?
        {
            Some(location) => location,
            _ => return Ok(None),
        };
        block::transaction_rpc_receipt(storage, block_hash, index, self.transaction_hash).await
    }
}

impl RawRpcHandler for GetTransactionReceiptRequest {
    /// [`TypedRpcHandler::handle_typed`]'s receipt serialized. A transaction whose location
    /// and receipt are kept is answered from memory before any await: the receipt as a
    /// slice of its block's receipts if those are kept, else on its own; any other is read
    /// and built, its receipt kept on its own, in a boxed future, so a kept receipt is
    /// answered without allocating that future.
    async fn handle_raw(&self, context: RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!(
            "Requested receipt for transaction {:#x}",
            self.transaction_hash,
        );
        let Some((_block_number, block_hash, index)) = resolve_tx_location_cached(
            &context.storage,
            &context.result_cache,
            self.transaction_hash,
        )?
        else {
            return Ok(RpcOutput::Raw(Bytes::from_static(b"null")));
        };
        if let Ok(position) = usize::try_from(index) {
            // A block whose receipts are kept serialized answers with its slice of them.
            if let Some(receipt) = context
                .result_cache
                .cached_receipts(&block_hash)
                .and_then(|receipts| receipts.receipt(position))
            {
                return Ok(RpcOutput::Raw(receipt));
            }
            if let Some(receipt) = context
                .result_cache
                .cached_tx_receipt(&block_hash, position)
            {
                return Ok(RpcOutput::Raw(receipt));
            }
        }
        let transaction_hash = self.transaction_hash;
        Box::pin(async move {
            let receipt = block::transaction_rpc_receipt(
                &context.storage,
                block_hash,
                index,
                transaction_hash,
            )
            .await?;
            let Some(receipt) = receipt else {
                return Ok(RpcOutput::Raw(Bytes::from_static(b"null")));
            };
            let json = block::serialize_result(&receipt)?;
            if let Ok(position) = usize::try_from(index) {
                context
                    .result_cache
                    .insert_tx_receipt(block_hash, position, json.clone());
            }
            Ok(RpcOutput::Raw(json))
        })
        .await
    }
}

/// Where transaction `tx_hash` is on the canonical chain, as
/// [`Store::get_transaction_location_sync`] finds it, read on the calling thread.
///
/// A location kept in `cache` is answered while its block is still canonical at its
/// number, which the store answers from memory for a recent block: a transaction is in at
/// most one canonical block, so that block's location is the transaction's. A location
/// whose block a reorg took off the canonical chain is looked up again, as is one not kept;
/// the location found is kept, and a transaction found nowhere is forgotten.
pub(crate) fn resolve_tx_location_cached(
    storage: &Store,
    cache: &RpcResultCache,
    tx_hash: H256,
) -> Result<Option<TxLocation>, RpcErr> {
    if let Some(location @ (number, block_hash, _)) = cache.cached_tx_location(&tx_hash)
        && storage.get_canonical_block_hash_sync(number)? == Some(block_hash)
    {
        return Ok(Some(location));
    }
    match storage.get_transaction_location_sync(tx_hash)? {
        Some(location) => {
            cache.insert_tx_location(tx_hash, location);
            Ok(Some(location))
        }
        None => {
            cache.remove_tx_location(&tx_hash);
            Ok(None)
        }
    }
}

impl RpcHandler for CreateAccessListRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<CreateAccessListRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.is_empty() {
            return Err(RpcErr::BadParams("No params provided".to_owned()));
        }
        if params.len() > 3 {
            return Err(RpcErr::BadParams(format!(
                "Expected one to three params and {} were provided",
                params.len()
            )));
        }
        let block = match params.get(1) {
            // Differentiate between missing and bad block param
            Some(value) => Some(BlockIdentifierOrHash::parse_param(value, 1)?),
            None => None,
        };
        let state_overrides = match params.get(2) {
            Some(value) if value.get() != "null" => Some(serde_json::from_str(value.get())?),
            _ => None,
        };
        Ok(CreateAccessListRequest {
            transaction: serde_json::from_str(params[0].get())?,
            block,
            state_overrides,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let result = self.handle_typed(context).await?;
        serde_json::to_value(result).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for CreateAccessListRequest {
    type Output = AccessListResult;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<AccessListResult, RpcErr> {
        let header = match &self.block {
            Some(block) if *block != BlockTag::Latest => {
                debug!("Requested access list creation for tx on block: {}", block);
                let Some(header) = block.resolve_block_header(&context.storage).await? else {
                    return Err(block.not_found());
                };
                header
            }
            // The latest block, the default, is the head, whose header is in memory.
            _ => (*context.storage.try_get_latest_block_header()?).clone(),
        };
        let chain_config = context.storage.get_chain_config();
        let permit = crate::eth::acquire_rpc_evm_permit(
            crate::eth::RpcEvmClass::Light,
            None,
            "eth_createAccessList queue timeout",
        )
        .await?;
        let state_overrides_req = self.state_overrides.clone();
        let mut transaction = self.transaction.clone();
        let rpc_gas_cap = context.rpc_gas_cap;
        let storage = context.storage.clone();
        let blockchain = context.blockchain.clone();
        crate::eth::spawn_rpc_evm_blocking(permit, move || {
            let state_overrides =
                convert_state_overrides(state_overrides_req, &blockchain, &chain_config, &header)?;
            // Bounded by the node's RPC gas cap, whatever the request asks for. The EIP-8037
            // execution cap stays in force (unlike `eth_call`): the reported gas must hold
            // for the transaction the access list is built for.
            transaction.gas = Some(simulation_gas_limit(
                transaction.gas,
                &header,
                chain_config.fork(header.timestamp),
                rpc_gas_cap,
            ));
            // Build the Evm with optional override wrapper. createAccessList does not
            // accept a Block Override Set, so the header is always the real one.
            let inner = StoreVmDatabase::new_with_state_view(storage, header.clone())?;
            let (gas_used, access_list, error) = match state_overrides {
                Some(overrides) => {
                    let mut vm = blockchain.new_overlaid_evm(inner, overrides, header.number)?;
                    vm.create_access_list(&transaction, &header)?
                }
                _ => {
                    let mut vm = blockchain.new_evm(inner)?;
                    vm.create_access_list(&transaction, &header)?
                }
            };
            Ok(AccessListResult {
                access_list: access_list
                    .into_iter()
                    .map(|(address, storage_keys)| AccessListEntry {
                        address,
                        storage_keys,
                    })
                    .collect(),
                error,
                gas_used,
            })
        })
        .await
    }
}

impl RpcHandler for GetRawTransactionByBlockAndIndex {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams(format!(
                "Expected two params and {} were provided",
                params.len()
            )));
        };
        let index_as_string: String = serde_json::from_str(params[1].get())?;
        Ok(GetRawTransactionByBlockAndIndex {
            block: BlockIdentifierOrHash::parse_param(&params[0], 0)?,
            transaction_index: usize::from_str_radix(index_as_string.trim_start_matches("0x"), 16)
                .map_err(|error| RpcErr::BadParams(error.to_string()))?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let tx = self.handle_typed(context).await?;
        Ok(tx.map_or(Value::Null, Value::String))
    }
}

impl TypedRpcHandler for GetRawTransactionByBlockAndIndex {
    type Output = Option<String>;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<Option<String>, RpcErr> {
        debug!(
            "Requested raw transaction at index {} of block {}",
            self.transaction_index, self.block
        );
        // An unknown block, or an index past the end of a known one, both yield
        // `null` rather than an error — same as the decoded by-index getters.
        let storage = &context.storage;
        let tx = match &self.block {
            BlockIdentifierOrHash::Hash(block_hash) => {
                transaction_in_block(storage, *block_hash, self.transaction_index)
                    .await?
                    .map(|(_, tx)| tx)
            }
            BlockIdentifierOrHash::Identifier(block) => {
                let Some(number) = block.resolve_block_number(storage).await? else {
                    return Ok(None);
                };
                canonical_transaction_at(storage, number, self.transaction_index)
                    .await?
                    .map(|(_, tx)| tx)
            }
        };
        let Some(tx) = tx else {
            return Ok(None);
        };
        // The EIP-2718 envelope (`type || payload` for typed transactions), not the
        // RLP form that wraps it in a byte string: its keccak is the transaction hash.
        Ok(Some(format!(
            "0x{}",
            hex::encode(tx.encode_canonical_to_vec())
        )))
    }
}

impl RpcHandler for GetRawTransaction {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams(format!(
                "Expected one param and {} were provided",
                params.len()
            )));
        };

        let transaction_str: String = serde_json::from_str(params[0].get())?;
        if !transaction_str.starts_with("0x") {
            return Err(RpcErr::BadHexFormat(0));
        }

        Ok(GetRawTransaction {
            transaction_hash: serde_json::from_str(params[0].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let tx = self.handle_typed(context).await?;
        Ok(tx.map_or(Value::Null, Value::String))
    }
}

impl TypedRpcHandler for GetRawTransaction {
    type Output = Option<String>;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<Option<String>, RpcErr> {
        let mut tx = context
            .storage
            .get_transaction_by_hash(self.transaction_hash)
            .await?;
        if tx.is_none() {
            tx = context
                .blockchain
                .mempool
                .get_transaction_by_hash(self.transaction_hash)?;
        }
        let tx = match tx {
            Some(tx) => tx,
            _ => return Ok(None),
        };
        // The EIP-2718 envelope, as `debug_getRawTransaction` specifies and the
        // `eth_` spellings return elsewhere; see `GetRawTransactionByBlockAndIndex`.
        Ok(Some(format!(
            "0x{}",
            hex::encode(tx.encode_canonical_to_vec())
        )))
    }
}

impl RpcHandler for EstimateGasRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<EstimateGasRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.is_empty() {
            return Err(RpcErr::BadParams("No params provided".to_owned()));
        }
        if params.len() > 4 {
            return Err(RpcErr::BadParams(format!(
                "Expected one to four params and {} were provided",
                params.len()
            )));
        }
        let block = match params.get(1) {
            // Differentiate between missing and bad block param
            Some(value) => Some(BlockIdentifierOrHash::parse_param(value, 1)?),
            None => None,
        };
        let state_overrides = match params.get(2) {
            Some(value) if value.get() != "null" => Some(serde_json::from_str(value.get())?),
            _ => None,
        };
        let block_overrides = match params.get(3) {
            Some(value) if value.get() != "null" => Some(serde_json::from_str(value.get())?),
            _ => None,
        };
        Ok(EstimateGasRequest {
            transaction: serde_json::from_str(params[0].get())?,
            block,
            state_overrides,
            block_overrides,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(context).await.map(Value::String)
    }
}

impl TypedRpcHandler for EstimateGasRequest {
    type Output = String;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<String, RpcErr> {
        // Each frame of a frame transaction has budgets of its own, which no single gas limit
        // can answer for.
        if self.transaction.is_frame() {
            return Err(RpcErr::BadParams(
                "eth_estimateGas does not support frame transactions".to_owned(),
            ));
        }
        let block = self
            .block
            .clone()
            .unwrap_or(BlockIdentifierOrHash::Identifier(BlockIdentifier::default()));
        debug!("Requested estimate on block: {}", block);
        let Some(block_header) = block.resolve_block_header(&context.storage).await? else {
            return Err(block.not_found());
        };
        let chain_config = context.storage.get_chain_config();
        // Fork and the search ceiling have to come from the header the transaction will
        // actually execute against: a `time` override can cross a fork boundary and a
        // `gasLimit` override moves the ceiling. The account reads keep the real header.
        let effective_header = match self.block_overrides.as_ref().filter(|b| !b.is_empty()) {
            Some(bo) => Some(bo.apply_to(block_header.clone(), &chain_config)?),
            None => None,
        };
        let has_overrides = self.state_overrides.as_ref().is_some_and(|s| !s.is_empty())
            || self.block_overrides.as_ref().is_some_and(|b| !b.is_empty());
        let permit = crate::eth::acquire_rpc_evm_permit(
            crate::eth::RpcEvmClass::Light,
            None,
            "eth_estimateGas queue timeout",
        )
        .await?;
        let state_overrides_req = self.state_overrides.clone();
        let transaction = self.transaction.clone();
        let rpc_gas_cap = context.rpc_gas_cap;
        let storage = context.storage.clone();
        let blockchain = context.blockchain.clone();
        let gas = crate::eth::spawn_rpc_evm_blocking(permit, move || {
            // Converted once and reused: the balance cap reads it, and the search runs the
            // simulation up to ~64 times while `into_overrides` hashes every override code
            // blob. Follows the effective header, which it is validated against.
            let state_overrides = convert_state_overrides(
                state_overrides_req,
                &blockchain,
                &chain_config,
                effective_header.as_ref().unwrap_or(&block_header),
            )?;
            let estimate = GasEstimate {
                transaction,
                block_header,
                effective_header,
                state_overrides,
                has_overrides,
                chain_config,
                rpc_gas_cap,
            };
            estimate.run(storage, &blockchain)
        })
        .await?;
        Ok(format!("{gas:#x}"))
    }
}

/// An `eth_estimateGas` request resolved against its block, ready to run off the async
/// workers. Every simulation of the search reads through one [`StoreVmDatabase`], so the
/// accounts and slots the first run reads are not read again by the next.
struct GasEstimate {
    transaction: GenericTransaction,
    block_header: BlockHeader,
    effective_header: Option<BlockHeader>,
    state_overrides: Option<Arc<BTreeMap<Address, StateOverride>>>,
    has_overrides: bool,
    chain_config: ChainConfig,
    rpc_gas_cap: u64,
}

impl GasEstimate {
    /// The lowest gas limit the transaction succeeds with, within the search's tolerance.
    fn run(self, storage: Store, blockchain: &Blockchain) -> Result<u64, RpcErr> {
        let GasEstimate {
            transaction,
            block_header,
            effective_header,
            state_overrides,
            has_overrides,
            chain_config,
            rpc_gas_cap,
        } = self;
        let db = StoreVmDatabase::new_with_state_view(storage, block_header.clone())?;
        let simulate = |transaction: &GenericTransaction| {
            simulate_tx_with_db(
                transaction,
                &block_header,
                effective_header.as_ref(),
                db.clone(),
                blockchain,
                state_overrides.as_ref(),
                ExecutionGasCap::Enforced,
            )
        };
        // The header the transaction executes against: the synthetic one when a Block
        // Override Set was given, the real one otherwise.
        let env_header = effective_header.as_ref().unwrap_or(&block_header);
        let current_fork = chain_config.fork(env_header.timestamp);

        // Account reads come from the real block's state, which `db` reads.
        let account = |address: Address| {
            db.get_account_state(address)
                .map_err(|error| RpcErr::Internal(error.to_string()))
        };
        let mut transaction = transaction;
        if transaction.nonce.is_none() {
            transaction.nonce = account(transaction.from)?.map(|state| state.nonce);
        }

        // A plain value transfer, a call with no calldata to a recipient with no code,
        // costs exactly the intrinsic transfer gas. Both halves matter: calldata to a
        // code-less account still pays per byte, and an empty call to a contract runs its
        // fallback. Overrides suppress the shortcut: the "no code" half is read from real
        // state, and a `code` override can put code where there is none. An account absent
        // from state has no code either.
        if !has_overrides
            && let TxKind::Call(address) = transaction.to
            && transaction.input.is_empty()
            && account(address)?.is_none_or(|state| state.code_hash == *EMPTY_KECCAK_HASH)
        {
            let requested_gas = transaction.gas.replace(TRANSACTION_GAS);
            let plain = simulate_tx_with_db(
                &transaction,
                &block_header,
                None,
                db.clone(),
                blockchain,
                None,
                ExecutionGasCap::Enforced,
            );
            if let Ok(ExecutionResult::Success { .. }) = plain {
                return Ok(TRANSACTION_GAS);
            }
            transaction.gas = requested_gas;
        }

        // The search's ceiling: the fork's per-transaction allowance for the block,
        // lowered to the request's `gas` when given, never above the node's RPC gas cap.
        let allowance = get_max_allowed_gas_limit(env_header.gas_limit, current_fork);
        let mut highest_gas_limit = cap_simulation_gas(
            transaction.gas.map_or(allowance, |gas| gas.min(allowance)),
            rpc_gas_cap,
        );

        // Capped against the same fee the balance check measures against, by the same
        // rule: `tx_max_fee_per_gas * gas_limit`, falling back to `gas_price` only when the
        // former is absent. A 1559 request leaves the legacy field at zero, so capping by
        // `gas_price` alone would leave it uncapped and fail the balance check.
        let fee_cap = transaction
            .max_fee_per_gas
            .map(U256::from)
            .unwrap_or(transaction.gas_price);
        let real_balance = || {
            account(transaction.from)
                .map(|state| state.map(|state| state.balance).unwrap_or_default())
        };
        highest_gas_limit = recap_with_balance(
            highest_gas_limit,
            &transaction,
            fee_cap,
            real_balance,
            state_overrides.as_ref(),
        )?;

        // Check whether the execution is possible at all.
        transaction.gas = Some(highest_gas_limit);
        let result = simulate(&transaction)?;
        let gas_used = result.gas_used();
        let gas_refunded = result.gas_refunded();

        // Most transactions run the same at their own `gas_used` as with the whole block's
        // gas, and nothing succeeds below what an unconstrained run used, so if that one
        // re-run succeeds it is the minimum and the search is skipped. Only callers that
        // observe gas (an explicit `GAS` check, or a subcall needing 63/64 headroom) fall
        // through to the search. It carries the override sets, like the search: without
        // them a `code` override's callee would hold no code.
        transaction.gas = Some(gas_used);
        if let Ok(ExecutionResult::Success { .. }) = simulate(&transaction) {
            return Ok(gas_used);
        }

        // An optimistic start limit, from the gas used, the refund and the stipend.
        let optimistic_limit = (gas_used + gas_refunded + CALL_STIPEND) * 64 / 63;
        let mut lowest_gas_limit = gas_used.saturating_sub(1);
        let mut middle_gas_limit = (optimistic_limit + lowest_gas_limit) / 2;

        // Bisect, stopping within `ESTIMATE_ERROR_RATIO` of the upper bound rather than
        // converging exactly: the transactions that reach this point do not want their
        // true minimum returned.
        while lowest_gas_limit + 1 < highest_gas_limit {
            if (highest_gas_limit - lowest_gas_limit) as f64 / (highest_gas_limit as f64)
                < ESTIMATE_ERROR_RATIO
            {
                break;
            };
            if middle_gas_limit > lowest_gas_limit * 2 {
                // Favor the low side: most transactions need little more than they used.
                middle_gas_limit = lowest_gas_limit * 2;
            }
            transaction.gas = Some(middle_gas_limit);
            if let Ok(ExecutionResult::Success { .. }) = simulate(&transaction) {
                highest_gas_limit = middle_gas_limit;
            } else {
                lowest_gas_limit = middle_gas_limit;
            };
            middle_gas_limit = (highest_gas_limit + lowest_gas_limit) / 2;
        }
        Ok(highest_gas_limit)
    }
}

/// The most a call object's blobs can cost, mirroring levm's `get_max_blob_gas_price`:
/// `max_fee_per_blob_gas * GAS_PER_BLOB * blobs`.
///
/// Saturates rather than erroring on overflow. A product that cannot fit a `U256` is one no
/// balance could cover, so `U256::MAX` leaves nothing available and caps the ceiling at
/// zero, which is the arithmetically correct answer rather than a fallback.
fn max_blob_gas_cost(blob_versioned_hashes: &[H256], max_fee_per_blob_gas: Option<U256>) -> U256 {
    let Some(max_fee) = max_fee_per_blob_gas else {
        return U256::zero();
    };
    U256::from(GAS_PER_BLOB)
        .checked_mul(blob_versioned_hashes.len().into())
        .and_then(|blob_gas| max_fee.checked_mul(blob_gas))
        .unwrap_or(U256::MAX)
}

/// Convert a State Override Set into the map the simulation paths consume, validating
/// `movePrecompileToAddress` against the fork the call will actually execute under.
///
/// `None` and empty sets both convert to `None`, so callers can treat "no overrides" and
/// "an empty override object" the same way. The fork comes from the *effective* header
/// because a `time` block override can cross a fork boundary and so change which
/// addresses are precompiles.
fn convert_state_overrides(
    set: Option<StateOverrideSet>,
    blockchain: &Blockchain,
    chain_config: &ChainConfig,
    effective_header: &BlockHeader,
) -> Result<Option<Arc<BTreeMap<Address, StateOverride>>>, RpcErr> {
    let Some(set) = set.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let fork = chain_config.fork(effective_header.timestamp);
    Ok(Some(Arc::new(
        set.into_overrides(fork, blockchain.vm_type()?)?,
    )))
}

/// Caps the estimation ceiling at the gas the sender can actually pay for.
///
/// `fee_cap` is the per-gas price the transaction's balance check uses: `max_fee_per_gas`
/// when the call object carries one, otherwise the legacy `gas_price`.
///
/// A zero `fee_cap` is a request that names no fee at all, or names a fee of zero, and in
/// both cases no balance bounds the gas: the ceiling is returned unchanged. Checked here
/// rather than at the call site so no caller can reach the division with a zero divisor,
/// which is the same split this function's `fee_cap` argument exists to close.
fn recap_with_balance(
    highest_gas_limit: u64,
    transaction: &GenericTransaction,
    fee_cap: U256,
    real_balance: impl FnOnce() -> Result<U256, RpcErr>,
    state_overrides: Option<&Arc<BTreeMap<Address, StateOverride>>>,
) -> Result<u64, RpcErr> {
    if fee_cap.is_zero() {
        return Ok(highest_gas_limit);
    }
    // The override set applies before this ceiling is derived: funding an otherwise empty
    // sender is the commonest use of a `balance` override, and reading the real balance
    // here would collapse the ceiling to zero so the first simulation fails on intrinsic
    // gas. The simulation itself runs against the overridden balance, so this must agree.
    let overridden_balance = state_overrides
        .and_then(|o| o.get(&transaction.from))
        .and_then(|ov| ov.balance);
    let account_balance = match overridden_balance {
        Some(balance) => balance,
        None => real_balance()?,
    };
    // Blob gas is a separate market with its own fee, and `validate_sufficient_balance`
    // adds `max_fee_per_blob_gas * GAS_PER_BLOB * blobs` to what the sender must hold.
    // Balance spent there cannot also pay for execution gas, so it comes off before the
    // division, or the ceiling this returns is one the check will reject.
    // `validate_sender_balance` runs ahead of `validate_4844_tx` in `prepare_execution`,
    // so a call object carrying blob fields reaches the check even when it is not a
    // well-formed blob transaction.
    let blob_cost = max_blob_gas_cost(
        &transaction.blob_versioned_hashes,
        transaction.max_fee_per_blob_gas,
    );
    let available = account_balance
        .saturating_sub(transaction.value)
        .saturating_sub(blob_cost);
    let account_gas = available / fee_cap;
    // If account_gas exceeds u64, the account can afford any gas limit.
    let account_gas = u64::try_from(account_gas).unwrap_or(highest_gas_limit);
    Ok(highest_gas_limit.min(account_gas))
}

/// `gas` lowered to the node's RPC gas cap (`--rpc.gascap`); `0` means no cap.
pub(crate) fn cap_simulation_gas(gas: u64, rpc_gas_cap: u64) -> u64 {
    if rpc_gas_cap == 0 {
        gas
    } else {
        gas.min(rpc_gas_cap)
    }
}

/// Gas limit a simulation RPC runs with: the call object's `gas`, else the fork's
/// per-transaction allowance for the block, never above the node's RPC gas cap. Every
/// simulation RPC goes through this, so a request cannot buy an unbounded amount of memory
/// (operand padding, memory expansion) by asking for an unbounded amount of gas.
pub(crate) fn simulation_gas_limit(
    requested: Option<u64>,
    header: &BlockHeader,
    fork: Fork,
    rpc_gas_cap: u64,
) -> u64 {
    cap_simulation_gas(
        requested.unwrap_or(get_max_allowed_gas_limit(header.gas_limit, fork)),
        rpc_gas_cap,
    )
}

/// Simulates `transaction` against the state of `real_header`.
///
/// `state_overrides` is the *already converted* geth State Override Set; it is
/// borrowed rather than owned because `eth_estimateGas` calls this once per
/// binary-search step and [`StateOverrideSet::into_overrides`] hashes every
/// override code blob. Convert once at the handler, then pass the result in.
/// It reaches the EVM through [`Blockchain::new_overlaid_evm`], which applies both
/// the per-account overlay and any `movePrecompileToAddress` relocations.
///
/// `effective_header` is the synthetic header a Block Override Set produced, already
/// built by the caller; `None` means there was no such set. It is the caller's because
/// the fork it implies also decides how the State Override Set is validated, so building
/// it twice would put two sources of truth a request apart.
///
/// `real_header` is the header the call is made against, and stays the database's view
/// of the chain no matter what the Block Override Set says. The overlay also takes its
/// number as the `BLOCKHASH` cutoff, matching geth, which builds its hash function from
/// this same header before the overrides are applied.
///
/// `execution_gas_cap` says whether the EIP-8037 execution cap applies after Amsterdam:
/// `eth_call` lifts it, `eth_estimateGas` keeps it so the estimate holds for a real
/// transaction. The caller has already bounded `transaction.gas` by the RPC gas cap.
pub(crate) fn simulate_tx_with_overrides(
    transaction: &GenericTransaction,
    real_header: &BlockHeader,
    effective_header: Option<&BlockHeader>,
    storage: Store,
    blockchain: Arc<Blockchain>,
    state_overrides: Option<&Arc<BTreeMap<Address, StateOverride>>>,
    execution_gas_cap: ExecutionGasCap,
) -> Result<ExecutionResult, RpcErr> {
    // Build the inner DB from the REAL header so state_root and block-hash
    // ancestor walks resolve against actual chain state. The EVM env is built
    // from the SYNTHETIC header so number/timestamp/etc. reflect the override.
    let inner = StoreVmDatabase::new_with_state_view(storage, real_header.clone())?;
    simulate_tx_with_db(
        transaction,
        real_header,
        effective_header,
        inner,
        &blockchain,
        state_overrides,
        execution_gas_cap,
    )
}

/// [`simulate_tx_with_overrides`] over `inner`, a database of `real_header`'s state the
/// caller already holds, so repeated simulations against one block share its reads.
pub(crate) fn simulate_tx_with_db(
    transaction: &GenericTransaction,
    real_header: &BlockHeader,
    effective_header: Option<&BlockHeader>,
    inner: StoreVmDatabase,
    blockchain: &Blockchain,
    state_overrides: Option<&Arc<BTreeMap<Address, StateOverride>>>,
    execution_gas_cap: ExecutionGasCap,
) -> Result<ExecutionResult, RpcErr> {
    let env_header = effective_header.unwrap_or(real_header);
    // The overlay is built for *either* override set, not just the state one. Its
    // `BLOCKHASH` clamp — zero from the base block's own number upwards — is a property of
    // running against a synthetic block, which a Block Override Set creates on its own;
    // keying it on the state overrides made the same request error or return zero
    // depending on whether an unrelated state override happened to be present.
    let state_overrides = state_overrides.filter(|o| !o.is_empty());
    let raw_result = if state_overrides.is_some() || effective_header.is_some() {
        let overrides = state_overrides.cloned().unwrap_or_default();
        let mut vm = blockchain.new_overlaid_evm(inner, overrides, real_header.number)?;
        vm.simulate_tx_from_generic(transaction, env_header, execution_gas_cap)?
    } else {
        let mut vm = blockchain.new_evm(inner)?;
        vm.simulate_tx_from_generic(transaction, env_header, execution_gas_cap)?
    };

    match raw_result {
        ExecutionResult::Revert {
            gas_used: _,
            output,
        } => Err(RpcErr::Revert {
            data: format!("0x{output:#x}"),
        }),
        ExecutionResult::Halt { reason, gas_used } => Err(RpcErr::Halt { reason, gas_used }),
        success => Ok(success),
    }
}

impl RpcHandler for SendRawTransactionRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<SendRawTransactionRequest, RpcErr> {
        let data = get_transaction_data(params)?;

        let transaction = SendRawTransactionRequest::decode_canonical(&data)
            .map_err(|error| RpcErr::BadParams(error.to_string()))?;

        if matches!(transaction, SendRawTransactionRequest::PrivilegedL2(_)) {
            return Err(RpcErr::BadParams("Invalid transaction type".to_string()));
        }

        Ok(transaction)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(context).await.map(Value::String)
    }
}

impl TypedRpcHandler for SendRawTransactionRequest {
    type Output = String;

    async fn handle_typed(&self, context: RpcApiContext) -> Result<String, RpcErr> {
        // RPC submissions go through the *local* entry points so the
        // BlockchainOptions::private_mempool flag controls whether the tx is
        // propagated to peers. P2P-received txs continue to use the
        // non-local methods elsewhere.
        let hash = if let SendRawTransactionRequest::EIP4844(wrapped_blob_tx) = self {
            context
                .blockchain
                .add_local_blob_transaction_to_pool(
                    Transaction::EIP4844Transaction(wrapped_blob_tx.tx.clone()),
                    wrapped_blob_tx.blobs_bundle.clone(),
                )
                .await
        } else if let SendRawTransactionRequest::FrameWithBlobs(wrapped_frame_tx) = self {
            context
                .blockchain
                .add_local_blob_transaction_to_pool(
                    Transaction::FrameTransaction(wrapped_frame_tx.tx.clone()),
                    wrapped_frame_tx.blobs_bundle.clone(),
                )
                .await
        } else {
            context
                .blockchain
                .add_local_transaction_to_pool(self.to_transaction())
                .await
        }?;
        Ok(format!("{hash:#x}"))
    }
}

fn get_transaction_data(rpc_req_params: &Option<Vec<Box<RawValue>>>) -> Result<Vec<u8>, RpcErr> {
    let params = rpc_req_params
        .as_ref()
        .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
    if params.len() != 1 {
        return Err(RpcErr::BadParams(format!(
            "Expected one param and {} were provided",
            params.len()
        )));
    };

    let str_data = serde_json::from_str::<String>(params[0].get())?;
    let str_data = str_data
        .strip_prefix("0x")
        .ok_or(RpcErr::BadParams("Params are note 0x prefixed".to_owned()))?;
    hex::decode(str_data).map_err(|error| RpcErr::BadParams(error.to_string()))
}

/// Transactions as the transaction and block getters answer them.
#[cfg(test)]
mod getter_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::{
        eth::block::{
            GetBlockByHashRequest, GetBlockByNumberRequest, GetBlockTransactionCountRequest,
            GetUncleCountRequest,
        },
        test_utils::context_without_p2p,
        types::receipt::RpcReceiptTxInfo,
    };
    use ethrex_common::types::{
        Block, BlockBody, EIP1559Transaction, EIP4844Transaction, EIP7702Transaction, Frame,
        FrameTransaction, Genesis, LegacyTransaction, MempoolTransaction,
    };
    use ethrex_crypto::NativeCrypto;
    use ethrex_storage::EngineType;
    use serde_json::json;

    const SENDER: Address = Address::repeat_byte(0x11);

    /// A frame transaction with a `max_gas` of 167_986: `12_000 + 2 * 475` of fixed costs,
    /// 36 of data and 155_000 of budgets. It tips at most 2 per gas.
    fn frame_transaction(nonce: u64, max_fee: u64, blobs: usize) -> Transaction {
        Transaction::FrameTransaction(FrameTransaction {
            chain_id: U256::one(),
            nonce,
            sender: SENDER,
            frames: vec![
                Frame {
                    mode: 1,
                    flags: 3,
                    target: SENDER,
                    gas_limit: 50_000,
                    ..Default::default()
                },
                Frame {
                    mode: 2,
                    target: Address::repeat_byte(0x22),
                    gas_limit: 80_000,
                    state_gas_limit: 25_000,
                    data: Bytes::from_static(&[0, 1, 2]),
                    ..Default::default()
                },
            ],
            max_fee: U256::from(max_fee),
            max_priority_fee_per_gas: U256::from(2),
            blob_versioned_hashes: vec![H256::repeat_byte(0x01); blobs],
            ..Default::default()
        })
    }

    /// A frame transaction of each kind the `gasPrice` tells apart, with that price in a
    /// block of base fee 7 and blob base fee 3, where `max_gas` costs 1_175_902.
    fn priced_transactions() -> Vec<(Transaction, &'static str)> {
        vec![
            // The budget leaves 562_202 for the tip, over 3 per gas: it tips its 2.
            (frame_transaction(0, 1_738_104, 0), "0x9"),
            // A blob takes 393_216 of that, leaving 168_986: it tips 1.
            (frame_transaction(1, 1_738_104, 1), "0x8"),
            // The budget is below the base fees, as in no valid block: what it pays per gas.
            (frame_transaction(2, 1_000_000, 0), "0x5"),
        ]
    }

    /// A store on the Hegota genesis whose canonical block 1 holds `transactions`, at base
    /// fee 7 and blob base fee 3, with that block's hash.
    async fn store_with_block(transactions: Vec<Transaction>) -> (Store, BlockHash) {
        let genesis: Genesis =
            serde_json::from_str(include_str!("../../../../fixtures/genesis/l1-hegota.json"))
                .unwrap();
        let mut store = Store::new("test-store", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let block = block_one(7, transactions, vec![]);
        assert_eq!(
            block_blob_base_fee(&block.header, &store.get_chain_config()),
            U256::from(3)
        );
        let hash = block.hash();
        store.add_block(block).await.unwrap();
        make_canonical(&store, hash).await;
        (store, hash)
    }

    fn block_one(
        base_fee_per_gas: u64,
        transactions: Vec<Transaction>,
        ommers: Vec<BlockHeader>,
    ) -> Block {
        let header = BlockHeader {
            parent_hash: H256::repeat_byte(1),
            number: 1,
            timestamp: 1_800_000_000,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(base_fee_per_gas),
            // `e ** (5_600_000 / 5_007_716)` is 3.05.
            excess_blob_gas: Some(5_600_000),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        let body = BlockBody {
            transactions,
            ommers,
            withdrawals: None,
        };
        Block::new(header, body)
    }

    /// Makes block `hash`, of number 1, the canonical one.
    async fn make_canonical(store: &Store, hash: BlockHash) {
        store
            .forkchoice_update(vec![], 1, hash, None, None)
            .await
            .unwrap();
    }

    fn eip1559(nonce: u64, max_fee_per_gas: u64, max_priority_fee_per_gas: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x33)),
            signature_r: U256::one(),
            signature_s: U256::one(),
            ..Default::default()
        })
    }

    /// Transactions with a fee cap per gas, with their cap and the `gasPrice` they have in a
    /// block of base fee 7: the base fee and the tip, up to the cap.
    fn fee_market_transactions() -> Vec<(Transaction, &'static str, &'static str)> {
        vec![
            (eip1559(0, 100, 2), "0x64", "0x9"),
            (
                Transaction::EIP4844Transaction(EIP4844Transaction {
                    chain_id: 1,
                    nonce: 1,
                    max_fee_per_gas: 50,
                    max_priority_fee_per_gas: 3,
                    gas: 21_000,
                    max_fee_per_blob_gas: U256::from(9),
                    blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
                    signature_r: U256::one(),
                    signature_s: U256::one(),
                    ..Default::default()
                }),
                "0x32",
                "0xa",
            ),
            (
                Transaction::EIP7702Transaction(EIP7702Transaction {
                    chain_id: 1,
                    nonce: 2,
                    max_fee_per_gas: 40,
                    max_priority_fee_per_gas: 4,
                    gas_limit: 21_000,
                    signature_r: U256::one(),
                    signature_s: U256::one(),
                    ..Default::default()
                }),
                "0x28",
                "0xb",
            ),
            // The cap leaves 2 of the tip of 5.
            (eip1559(3, 9, 5), "0x9", "0x9"),
        ]
    }

    /// The text a public endpoint answers `method` with.
    async fn raw(context: &RpcApiContext, method: &str, params: &Value) -> String {
        let request = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap();
        match crate::rpc::dispatch_public_request(&request, context.clone())
            .await
            .unwrap()
        {
            RpcOutput::Raw(raw) => String::from_utf8(raw.to_vec()).unwrap(),
            RpcOutput::Value(value) => panic!("{method} answered with a tree: {value}"),
        }
    }

    /// What `method` answers, which SHALL be the same text built and from the result cache,
    /// and as the typed handler builds it.
    async fn answer<R>(context: &RpcApiContext, method: &str, params: Value) -> String
    where
        R: TypedRpcHandler,
        R::Output: Serialize,
    {
        let context = crate::test_utils::with_fresh_caches(context);
        let built = raw(&context, method, &params).await;
        assert_eq!(raw(&context, method, &params).await, built, "{method}");
        let params = params
            .as_array()
            .unwrap()
            .iter()
            .map(|param| serde_json::value::to_raw_value(param).unwrap())
            .collect();
        let typed = R::parse(&Some(params)).unwrap();
        let typed = typed.handle_typed(context.clone()).await.unwrap();
        assert_eq!(serde_json::to_string(&typed).unwrap(), built, "{method}");
        built
    }

    /// Every getter of a transaction in a block SHALL answer a frame transaction with what
    /// `GASPRICE` returns in that block as its one `gasPrice`, and with the rest of the
    /// fields of a transaction object, which name no recipient.
    #[tokio::test]
    async fn frame_transactions_in_a_block_are_priced_at_its_base_fees() {
        let priced = priced_transactions();
        let transactions = priced.iter().map(|(tx, _)| tx.clone()).collect();
        let (store, block_hash) = store_with_block(transactions).await;
        let context = context_without_p2p(store);

        let mut answers = Vec::new();
        for (index, (tx, gas_price)) in priced.iter().enumerate() {
            let by_hash =
                answer_everywhere(&context, tx.hash(&NativeCrypto), index, block_hash).await;
            assert_eq!(by_hash.matches(r#""gasPrice":"#).count(), 1, "{by_hash}");
            let json: Value = serde_json::from_str(&by_hash).unwrap();
            assert_eq!(json["gasPrice"], *gas_price, "{by_hash}");
            assert_eq!(json["gas"], "0x29032");
            assert_eq!(json.get("to"), Some(&Value::Null));
            assert_eq!(json["value"], "0x0");
            assert_eq!(json["input"], "0x");
            assert_eq!(json["from"], format!("{SENDER:#x}"));
            assert_eq!(json["blockHash"], json!(block_hash));
            assert!(json.get("sender").is_none());
            answers.push(by_hash);
        }

        let by_number = answer::<GetBlockByNumberRequest>(
            &context,
            "eth_getBlockByNumber",
            json!(["0x1", true]),
        )
        .await;
        let by_hash = answer::<GetBlockByHashRequest>(
            &context,
            "eth_getBlockByHash",
            json!([block_hash, true]),
        )
        .await;
        assert_eq!(by_hash, by_number);
        // The block holds each transaction as the transaction getters answer it.
        let transactions = format!(r#""transactions":[{}]"#, answers.join(","));
        assert!(by_number.contains(&transactions), "{by_number}");
    }

    /// What the three getters of one transaction answer for the one of hash `hash` at `index`
    /// of block 1, of hash `block_hash`, which SHALL be the same.
    async fn answer_everywhere(
        context: &RpcApiContext,
        hash: H256,
        index: usize,
        block_hash: BlockHash,
    ) -> String {
        let index = format!("{index:#x}");
        let by_hash = answer::<GetTransactionByHashRequest>(
            context,
            "eth_getTransactionByHash",
            json!([hash]),
        )
        .await;
        let by_number_and_index = answer::<GetTransactionByBlockNumberAndIndexRequest>(
            context,
            "eth_getTransactionByBlockNumberAndIndex",
            json!(["0x1", index]),
        )
        .await;
        let by_hash_and_index = answer::<GetTransactionByBlockHashAndIndexRequest>(
            context,
            "eth_getTransactionByBlockHashAndIndex",
            json!([block_hash, index]),
        )
        .await;
        assert_eq!(by_number_and_index, by_hash);
        assert_eq!(by_hash_and_index, by_hash);
        by_hash
    }

    /// Every getter of a transaction in a block SHALL answer one with a fee cap per gas with
    /// what it pays per gas there as its one `gasPrice`, the price its receipt gives, and with
    /// its cap apart. One the block's base fee is above, as in no valid block, keeps its cap,
    /// and one with a gas price of its own keeps that.
    #[tokio::test]
    async fn fee_market_transactions_in_a_block_are_priced_at_its_base_fee() {
        let legacy = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 5,
            gas_price: U256::from(20),
            gas: 21_000,
            v: U256::from(27),
            r: U256::one(),
            s: U256::one(),
            ..Default::default()
        });
        let mut priced: Vec<(Transaction, Option<&str>, &str)> = fee_market_transactions()
            .into_iter()
            .map(|(tx, cap, gas_price)| (tx, Some(cap), gas_price))
            .collect();
        for (tx, _, gas_price) in &priced {
            let info =
                RpcReceiptTxInfo::from_transaction(tx.clone(), 0, 21_000, U256::from(3), Some(7))
                    .unwrap();
            assert_eq!(format!("{:#x}", info.effective_gas_price), *gas_price);
        }
        priced.push((eip1559(4, 5, 1), Some("0x5"), "0x5"));
        priced.push((legacy, None, "0x14"));

        let transactions = priced.iter().map(|(tx, _, _)| tx.clone()).collect();
        let (store, block_hash) = store_with_block(transactions).await;
        let context = context_without_p2p(store);
        let mut answers = Vec::new();
        for (index, (tx, cap, gas_price)) in priced.iter().enumerate() {
            let answer =
                answer_everywhere(&context, tx.hash(&NativeCrypto), index, block_hash).await;
            assert_eq!(answer.matches(r#""gasPrice":"#).count(), 1, "{answer}");
            let json: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(json["gasPrice"], *gas_price, "{answer}");
            assert_eq!(json.get("maxFeePerGas"), cap.map(Value::from).as_ref());
            answers.push(answer);
        }
        // The block holds each transaction as the transaction getters answer it.
        let transactions = format!(r#""transactions":[{}]"#, answers.join(","));
        for block in [
            answer::<GetBlockByNumberRequest>(
                &context,
                "eth_getBlockByNumber",
                json!(["0x1", true]),
            )
            .await,
            answer::<GetBlockByHashRequest>(
                &context,
                "eth_getBlockByHash",
                json!([block_hash, true]),
            )
            .await,
        ] {
            assert!(block.contains(&transactions), "{block}");
        }
    }

    /// A pending transaction with a fee cap per gas SHALL be answered with the cap as its
    /// `gasPrice`, by hash and in the contents of the pool.
    #[tokio::test]
    async fn a_pending_fee_market_transaction_is_priced_at_its_cap() {
        let (store, _) = store_with_block(vec![]).await;
        let context = context_without_p2p(store);
        for (tx, cap, gas_price) in fee_market_transactions() {
            // The last one's price in the block is its cap.
            assert!(cap != gas_price || tx.nonce() == 3);
            let hash = tx.hash(&NativeCrypto);
            let nonce = tx.nonce().to_string();
            context
                .blockchain
                .mempool
                .add_transaction(
                    hash,
                    SENDER,
                    MempoolTransaction::new(tx, SENDER).unwrap(),
                    None,
                    None,
                )
                .unwrap();
            let request = GetTransactionByHashRequest {
                transaction_hash: hash,
            };
            let pending = request.handle(context.clone()).await.unwrap();
            assert_eq!(pending["gasPrice"], cap);
            assert_eq!(pending["maxFeePerGas"], cap);
            assert_eq!(pending["blockHash"], Value::Null);
            let content = crate::mempool::content(context.clone()).unwrap();
            let sender = pending["from"].as_str().unwrap();
            let pooled = &content["pending"][sender][&nonce];
            assert_eq!(pooled["hash"], json!(hash));
            assert_eq!(pooled["gasPrice"], cap);
        }
    }

    /// Two blocks of number 1: the canonical one holds one transaction and no uncle, at base
    /// fee 7, and the other two transactions and an uncle, at base fee 20.
    async fn store_with_sibling_blocks() -> (Store, Block, Block) {
        let (store, _) = store_with_block(vec![]).await;
        let canonical = block_one(7, vec![eip1559(0, 100, 2)], vec![]);
        let sibling = block_one(
            20,
            vec![eip1559(0, 100, 3), eip1559(1, 100, 4)],
            vec![BlockHeader::default()],
        );
        for block in [&canonical, &sibling] {
            store.add_block(block.clone()).await.unwrap();
        }
        make_canonical(&store, canonical.hash()).await;
        (store, canonical, sibling)
    }

    /// The getters that take a block hash SHALL answer from the block of that hash, also when
    /// another one is canonical at its height, and with the same once it is canonical.
    #[tokio::test]
    async fn a_block_hash_names_its_own_block_when_another_is_canonical() {
        let (store, canonical, sibling) = store_with_sibling_blocks().await;
        let context = context_without_p2p(store.clone());

        for canonical_hash in [canonical.hash(), sibling.hash()] {
            make_canonical(&store, canonical_hash).await;
            for (block, gas_prices, uncles) in [
                (&canonical, vec!["0x9"], "0x0"),
                (&sibling, vec!["0x17", "0x18"], "0x1"),
            ] {
                let hash = block.hash();
                let mut answers = Vec::new();
                for (index, (tx, gas_price)) in
                    block.body.transactions.iter().zip(&gas_prices).enumerate()
                {
                    let position = json!([hash, format!("{index:#x}")]);
                    let transaction = answer::<GetTransactionByBlockHashAndIndexRequest>(
                        &context,
                        "eth_getTransactionByBlockHashAndIndex",
                        position.clone(),
                    )
                    .await;
                    let json: Value = serde_json::from_str(&transaction).unwrap();
                    assert_eq!(json["hash"], json!(tx.hash(&NativeCrypto)));
                    assert_eq!(json["blockHash"], json!(hash));
                    assert_eq!(json["blockNumber"], "0x1");
                    assert_eq!(json["transactionIndex"], format!("{index:#x}"));
                    assert_eq!(json["gasPrice"], *gas_price);
                    answers.push(transaction);

                    let raw = answer::<GetRawTransactionByBlockAndIndex>(
                        &context,
                        "eth_getRawTransactionByBlockHashAndIndex",
                        position,
                    )
                    .await;
                    let encoded = hex::encode(tx.encode_canonical_to_vec());
                    assert_eq!(raw, format!(r#""0x{encoded}""#));
                }
                let full = answer::<GetBlockByHashRequest>(
                    &context,
                    "eth_getBlockByHash",
                    json!([hash, true]),
                )
                .await;
                let transactions = format!(r#""transactions":[{}]"#, answers.join(","));
                assert!(full.contains(&transactions), "{full}");

                // Past its last transaction, wherever the other block's ends.
                let past = json!([hash, format!("{:#x}", answers.len())]);
                let transaction = answer::<GetTransactionByBlockHashAndIndexRequest>(
                    &context,
                    "eth_getTransactionByBlockHashAndIndex",
                    past.clone(),
                )
                .await;
                assert_eq!(transaction, "null");
                let raw = answer::<GetRawTransactionByBlockAndIndex>(
                    &context,
                    "eth_getRawTransactionByBlockHashAndIndex",
                    past,
                )
                .await;
                assert_eq!(raw, "null");

                let count = answer::<GetBlockTransactionCountRequest>(
                    &context,
                    "eth_getBlockTransactionCountByHash",
                    json!([hash]),
                )
                .await;
                assert_eq!(count, format!(r#""{:#x}""#, answers.len()));
                let count = answer::<GetUncleCountRequest>(
                    &context,
                    "eth_getUncleCountByBlockHash",
                    json!([hash]),
                )
                .await;
                assert_eq!(count, format!(r#""{uncles}""#));
            }
        }
    }

    /// A block hash whose header is stored without a body SHALL be pruned history below the
    /// earliest block with history and not found from there on, whichever block is canonical
    /// at its height, and an unknown hash not found.
    #[tokio::test]
    async fn a_block_hash_without_its_body_is_pruned_history_below_the_earliest_block() {
        let (store, _, _) = store_with_sibling_blocks().await;
        let context = context_without_p2p(store.clone());
        let bodiless = block_one(30, vec![], vec![]).header;
        let hash = bodiless.hash();
        store.add_block_headers(vec![bodiless]).await.unwrap();

        let reads = |hash: H256| {
            [
                (
                    "eth_getTransactionByBlockHashAndIndex",
                    json!([hash, "0x0"]),
                ),
                (
                    "eth_getRawTransactionByBlockHashAndIndex",
                    json!([hash, "0x0"]),
                ),
                ("eth_getBlockTransactionCountByHash", json!([hash])),
                ("eth_getUncleCountByBlockHash", json!([hash])),
                ("eth_getBlockByHash", json!([hash, true])),
            ]
        };
        for (earliest, is_pruned) in [(2, true), (1, false)] {
            store.update_earliest_block_number(earliest).await.unwrap();
            for (method, params) in reads(hash) {
                let request = serde_json::from_value(json!({
                    "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
                }))
                .unwrap();
                let result = crate::rpc::dispatch_public_request(&request, context.clone()).await;
                if is_pruned {
                    assert!(
                        matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                        "{method} gave {result:?}"
                    );
                } else {
                    assert_eq!(raw(&context, method, &params).await, "null", "{method}");
                }
            }
            for (method, params) in reads(H256::repeat_byte(0xbd)) {
                assert_eq!(raw(&context, method, &params).await, "null", "{method}");
            }
        }
    }

    /// A pending frame transaction SHALL be answered with the most its budget pays per gas
    /// as its `gasPrice`, by hash and in the contents of the pool, and summarized there as
    /// a transaction without a recipient.
    #[tokio::test]
    async fn a_pending_frame_transaction_is_priced_by_its_budget() {
        let (store, _) = store_with_block(vec![]).await;
        let context = context_without_p2p(store);
        let tx = frame_transaction(0, 1_738_104, 1);
        let hash = tx.hash(&NativeCrypto);
        context
            .blockchain
            .mempool
            .add_transaction(
                hash,
                SENDER,
                MempoolTransaction::new(tx, SENDER).unwrap(),
                None,
                None,
            )
            .unwrap();

        let request = GetTransactionByHashRequest {
            transaction_hash: hash,
        };
        let pending = request.handle(context.clone()).await.unwrap();
        assert_eq!(pending["gasPrice"], "0xa");
        assert_eq!(pending["gas"], "0x29032");
        assert_eq!(pending.get("to"), Some(&Value::Null));
        assert_eq!(pending["blockHash"], Value::Null);
        let answered = match request.handle_raw(context.clone()).await.unwrap() {
            RpcOutput::Raw(raw) => serde_json::from_slice(&raw).unwrap(),
            RpcOutput::Value(value) => value,
        };
        assert_eq!(answered, pending);

        let sender = format!("{SENDER:#x}");
        let content = crate::mempool::content(context.clone()).unwrap();
        assert_eq!(content["pending"][&sender]["0"], pending);
        let params = vec![serde_json::value::to_raw_value(&sender).unwrap()];
        let content_from = crate::mempool::content_from(&Some(params), context.clone()).unwrap();
        assert_eq!(content_from["pending"]["0"], pending);
        let inspected = crate::mempool::inspect(context.clone()).unwrap();
        assert_eq!(
            inspected["pending"][&sender]["0"],
            "contract creation: 0 wei + 167986 gas × 10 wei"
        );
    }
}

#[cfg(test)]
mod override_parse_tests {
    use super::*;
    use crate::test_utils::raw_params;
    use serde_json::json;

    fn make_tx() -> Value {
        json!({
            "from": "0x000000000000000000000000000000000000beef",
            "to": "0x000000000000000000000000000000000000cafe",
            "data": "0x"
        })
    }

    /// A call object naming its calldata twice under one name is refused rather than called
    /// with the last of the two. Named once, by either name or by both alike, it is accepted.
    #[test]
    fn a_call_naming_its_input_or_data_twice_is_refused() {
        let parse = |fields: &str| {
            let request: crate::utils::RpcRequest = serde_json::from_str(&format!(
                r#"{{"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [
                    {{"to": "0x000000000000000000000000000000000000cafe", {fields}}}, "latest"]}}"#
            ))
            .unwrap();
            CallRequest::parse(&request.params).map(|request| request.transaction.input)
        };
        for (field, fields) in [
            ("input", r#""input": "0x01", "input": "0x02""#),
            ("input", r#""input": "0x01", "input": "0x01""#),
            (
                "input",
                r#""input": "0x01", "data": "0x01", "input": "0x01""#,
            ),
            ("data", r#""data": "0x01", "data": "0x02""#),
            ("data", r#""data": "0x01", "data": "0x01""#),
            ("data", r#""data": "0x01", "input": "0x01", "data": "0x02""#),
        ] {
            let error = parse(fields).expect_err(fields).to_string();
            assert!(
                error.contains(&format!("duplicate field `{field}`")),
                "{fields}: {error}"
            );
        }
        for fields in [
            r#""input": "0x01""#,
            r#""data": "0x01""#,
            r#""input": "0x01", "data": "0x01""#,
        ] {
            assert_eq!(parse(fields).unwrap().as_ref(), [0x01], "{fields}");
        }
        assert!(parse(r#""input": "0x01", "data": "0x02""#).is_err());
    }

    #[test]
    fn call_request_accepts_state_override_3rd_param() {
        let params = Some(vec![
            make_tx(),
            json!("latest"),
            json!({
                "0x000000000000000000000000000000000000beef": {"balance": "0xff"}
            }),
        ]);
        let req = CallRequest::parse(&raw_params(&params)).unwrap();
        assert!(req.state_overrides.is_some());
        assert!(req.block_overrides.is_none());
    }

    #[test]
    fn call_request_accepts_block_override_4th_param() {
        let params = Some(vec![
            make_tx(),
            json!("latest"),
            json!({}),
            json!({"number": "0x1234"}),
        ]);
        let req = CallRequest::parse(&raw_params(&params)).unwrap();
        assert_eq!(req.block_overrides.as_ref().unwrap().number, Some(0x1234));
    }

    #[test]
    fn call_request_rejects_5_params() {
        let params = Some(vec![
            make_tx(),
            json!("latest"),
            json!({}),
            json!({}),
            json!(null),
        ]);
        match CallRequest::parse(&raw_params(&params)) {
            Err(e) => assert!(format!("{e}").contains("Expected"), "{e}"),
            Ok(_) => panic!("expected BadParams"),
        }
    }

    #[test]
    fn estimate_gas_request_accepts_4_params() {
        let params = Some(vec![
            make_tx(),
            json!("latest"),
            json!({}),
            json!({"time": "0x65000000"}),
        ]);
        let req = EstimateGasRequest::parse(&raw_params(&params)).unwrap();
        assert!(req.block_overrides.is_some());
    }

    #[test]
    fn create_access_list_accepts_3_params() {
        let params = Some(vec![
            make_tx(),
            json!("latest"),
            json!({"0x000000000000000000000000000000000000beef": {"balance": "0x1"}}),
        ]);
        let req = CreateAccessListRequest::parse(&raw_params(&params)).unwrap();
        assert!(req.state_overrides.is_some());
    }

    #[test]
    fn create_access_list_rejects_4_params() {
        let params = Some(vec![make_tx(), json!("latest"), json!({}), json!({})]);
        match CreateAccessListRequest::parse(&raw_params(&params)) {
            Err(e) => assert!(format!("{e}").contains("Expected"), "{e}"),
            Ok(_) => panic!("expected BadParams"),
        }
    }

    #[test]
    fn estimate_gas_request_accepts_block_hash() {
        let hash = "0xd226371d0b1551adb03fb52b71f08e3e11247fe9b1af994768af8cdaa8e7dcd7";
        let params = Some(vec![make_tx(), json!(hash)]);
        let req = EstimateGasRequest::parse(&raw_params(&params)).unwrap();
        assert!(matches!(req.block, Some(BlockIdentifierOrHash::Hash(_))));
    }

    #[test]
    fn create_access_list_accepts_block_hash() {
        let hash = "0xd226371d0b1551adb03fb52b71f08e3e11247fe9b1af994768af8cdaa8e7dcd7";
        let params = Some(vec![make_tx(), json!(hash)]);
        let req = CreateAccessListRequest::parse(&raw_params(&params)).unwrap();
        assert!(matches!(req.block, Some(BlockIdentifierOrHash::Hash(_))));
    }

    #[test]
    fn null_state_override_param_is_no_op() {
        let params = Some(vec![make_tx(), json!("latest"), json!(null), json!(null)]);
        let req = CallRequest::parse(&raw_params(&params)).unwrap();
        assert!(req.state_overrides.is_none());
        assert!(req.block_overrides.is_none());
    }
}

#[cfg(test)]
mod call_nonce_tests {
    use std::str::FromStr;

    use crate::rpc::map_http_requests;
    use crate::test_utils::default_context_with_storage;
    use crate::utils::RpcRequest;
    use ethrex_common::Address;
    use ethrex_common::types::Genesis;
    use ethrex_storage::{EngineType, Store};
    use serde_json::{Value, json};

    /// Funded EOA from fixtures/genesis/l1.json.
    const SENDER: &str = "0x00000a8d3f37af8def18832962ee008d8dca4f7b";

    /// In-memory store from the l1 test genesis with `SENDER`'s account nonce
    /// bumped, so call objects can be exercised against a sender whose
    /// on-chain nonce is nonzero.
    async fn setup_store_with_sender_nonce(nonce: u64) -> Store {
        let genesis: &str = include_str!("../../../../fixtures/genesis/l1.json");
        let mut genesis: Genesis =
            serde_json::from_str(genesis).expect("Fatal: test config is invalid");
        genesis
            .alloc
            .get_mut(&Address::from_str(SENDER).unwrap())
            .expect("test sender missing from genesis")
            .nonce = nonce;
        let mut store =
            Store::new("test-store", EngineType::InMemory).expect("Fail to create in-memory db");
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    async fn run_eth_call(call_object: Value) -> Value {
        let storage = setup_store_with_sender_nonce(5).await;
        let context = default_context_with_storage(storage).await;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_call",
            "params": [call_object, "latest"],
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await.unwrap()
    }

    /// A call object without `nonce` must not be rejected for senders whose
    /// account nonce is nonzero: the env defaults the tx nonce to 0, which the
    /// hook used to enforce against the state nonce.
    #[tokio::test]
    async fn eth_call_ignores_missing_nonce() {
        let result = run_eth_call(json!({
            "from": SENDER,
            "to": "0xc100000000000000000000000000000000000000",
            "value": "0x1",
        }))
        .await;
        assert_eq!(result, Value::String("0x".to_string()));
    }

    /// An explicit stale nonce is ignored too: no client validates the sender
    /// nonce on eth_call, even when the call object supplies one.
    #[tokio::test]
    async fn eth_call_ignores_explicit_stale_nonce() {
        let result = run_eth_call(json!({
            "from": SENDER,
            "to": "0xc100000000000000000000000000000000000000",
            "value": "0x1",
            "nonce": "0x0",
        }))
        .await;
        assert_eq!(result, Value::String("0x".to_string()));
    }
}

#[cfg(test)]
mod estimate_gas_fee_cap_tests {
    use std::str::FromStr;

    use crate::rpc::map_http_requests;
    use crate::test_utils::default_context_with_storage;
    use crate::utils::RpcRequest;
    use ethrex_common::types::Genesis;
    use ethrex_common::{Address, U256};
    use ethrex_storage::{EngineType, Store};
    use serde_json::{Value, json};

    /// Funded EOA from fixtures/genesis/l1.json.
    const SENDER: &str = "0x00000a8d3f37af8def18832962ee008d8dca4f7b";
    /// 0.01 ETH: enough for any real fill, far short of the fee cap times the
    /// genesis block gas limit (1 gwei * 25M = 0.025 ETH).
    const SENDER_BALANCE: u64 = 10_000_000_000_000_000;
    const ONE_GWEI: &str = "0x3b9aca00";
    /// Eight bytes of calldata, carried by every test that asserts on the recap.
    ///
    /// Without it the request is a plain transfer, which the short circuit above the recap
    /// answers with `TRANSACTION_GAS` before the cap is ever computed — so the test would
    /// pass whatever the recap does, which is the opposite of what it is for.
    const CALLDATA: &str = "0x0102030405060708";
    /// 21000 + eight non-zero bytes at the EIP-7623 floor.
    const WITH_CALLDATA: &str = "0x5348";

    async fn setup_store_with_poor_sender() -> Store {
        let genesis: &str = include_str!("../../../../fixtures/genesis/l1.json");
        let mut genesis: Genesis =
            serde_json::from_str(genesis).expect("Fatal: test config is invalid");
        genesis
            .alloc
            .get_mut(&Address::from_str(SENDER).unwrap())
            .expect("test sender missing from genesis")
            .balance = U256::from(SENDER_BALANCE);
        let mut store =
            Store::new("test-store", EngineType::InMemory).expect("Fail to create in-memory db");
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    async fn run_estimate_gas(call_object: Value) -> Value {
        let storage = setup_store_with_poor_sender().await;
        let context = default_context_with_storage(storage).await;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_estimateGas",
            "params": [call_object, "latest"],
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await.unwrap()
    }

    /// A 1559 call object carries its fee cap in `maxFeePerGas`, leaving the legacy
    /// `gasPrice` to deserialize to zero. The estimation ceiling used to be recapped by
    /// `gasPrice` alone, so such a request kept the whole block's gas limit as its
    /// ceiling while the balance check measured that ceiling against `maxFeePerGas` —
    /// failing `InsufficientAccountFunds` for every sender holding less than a full
    /// block's worth of gas at its own fee cap.
    #[tokio::test]
    async fn estimate_gas_recaps_a_1559_request_by_its_max_fee_per_gas() {
        // Calldata so the plain-transfer short circuit above the recap cannot answer this
        // request: it returns TRANSACTION_GAS without ever reaching the cap, which would
        // make the test pass for a reason unrelated to what it is asserting.
        let result = run_estimate_gas(json!({
            "from": SENDER,
            "to": SENDER,
            "value": "0x1",
            "input": CALLDATA,
            "maxFeePerGas": ONE_GWEI,
            "maxPriorityFeePerGas": "0x0",
        }))
        .await;
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }

    /// A call object may carry both fee fields — `GenericTransaction` has no conflict
    /// check, and `calculate_gas_price_for_generic` resolves `env.gas_price` legacy-first
    /// while `env.tx_max_fee_per_gas` comes straight from `maxFeePerGas`, so the two can
    /// hold different numbers. The balance check reads the max fee, so the recap must too:
    /// capping against 2 gwei while the check demands 3 gwei would leave a ceiling the
    /// sender cannot afford, which is this PR's bug in a second guise.
    #[tokio::test]
    async fn estimate_gas_recaps_by_the_max_fee_when_both_fees_are_set() {
        let result = run_estimate_gas(json!({
            "from": SENDER,
            "to": SENDER,
            "value": "0x1",
            "input": CALLDATA,
            "gasPrice": "0x77359400",      // 2 gwei
            "maxFeePerGas": "0xb2d05e00",  // 3 gwei
        }))
        .await;
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }

    /// The legacy path keeps recapping by `gasPrice`, which is the only fee such a
    /// request states.
    #[tokio::test]
    async fn estimate_gas_recaps_a_legacy_request_by_its_gas_price() {
        let result = run_estimate_gas(json!({
            "from": SENDER,
            "to": SENDER,
            "value": "0x1",
            "input": CALLDATA,
            "gasPrice": ONE_GWEI,
        }))
        .await;
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }

    /// Blob gas is priced in its own market, and `validate_sufficient_balance` adds
    /// `max_fee_per_blob_gas * GAS_PER_BLOB * blobs` to what the sender must hold. Balance
    /// committed there cannot also pay for execution gas, so the recap has to spend it
    /// too: one blob at 45 gwei is ~0.0059 ETH against this sender's 0.01, so a ceiling
    /// computed from the full balance is one the check then rejects.
    #[tokio::test]
    async fn estimate_gas_recaps_blob_cost_out_of_the_available_balance() {
        let result = run_estimate_gas(json!({
            "from": SENDER,
            "to": SENDER,
            "value": "0x1",
            "input": CALLDATA,
            "maxFeePerGas": ONE_GWEI,
            "maxPriorityFeePerGas": "0x0",
            "maxFeePerBlobGas": "0xa7a358200",  // 45 gwei
            "blobVersionedHashes": [
                "0x0100000000000000000000000000000000000000000000000000000000000001"
            ],
        }))
        .await;
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }

    /// A call object with no blob fields must be unaffected: nothing is subtracted, so the
    /// whole balance still backs the ceiling.
    #[tokio::test]
    async fn a_request_without_blobs_loses_no_balance_to_them() {
        let result = run_estimate_gas(json!({
            "from": SENDER,
            "to": SENDER,
            "value": "0x1",
            "input": CALLDATA,
            "maxFeePerGas": ONE_GWEI,
            "maxPriorityFeePerGas": "0x0",
        }))
        .await;
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }

    /// A request that states no fee at all asks not to be capped, and must not divide
    /// by a zero fee cap on the way there.
    #[tokio::test]
    async fn estimate_gas_without_any_fee_is_not_recapped() {
        let result = run_estimate_gas(json!({
            "from": SENDER,
            "to": SENDER,
            "value": "0x1",
            "input": CALLDATA,
        }))
        .await;
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }
}

/// The plain-transfer short circuit: which requests may skip estimation entirely.
///
/// Separate from `estimate_gas_fee_cap_tests` because it is a different subject — that
/// module is about the balance the ceiling is capped against, this one about whether the
/// ceiling is computed at all — and because these need only the stock genesis, with no
/// balance staged on the sender.
#[cfg(test)]
mod plain_transfer_short_circuit_tests {
    use crate::rpc::map_http_requests;
    use crate::test_utils::default_context_with_storage;
    use crate::utils::RpcRequest;
    use ethrex_common::types::Genesis;
    use ethrex_storage::{EngineType, Store};
    use serde_json::{Value, json};

    /// Funded EOA from fixtures/genesis/l1.json.
    const SENDER: &str = "0x00000a8d3f37af8def18832962ee008d8dca4f7b";
    /// Another genesis EOA: an account that exists and has no code, which is the case the
    /// short circuit is for and the one the old condition missed.
    const CODE_LESS_ACCOUNT: &str = "0x00002132ce94eefb06eb15898c1aabd94feb0ac2";
    /// Absent from genesis entirely, so it has no code either.
    const ABSENT_ACCOUNT: &str = "0x00000000000000000000000000000000deadbeef";
    /// The beacon deposit contract from the l1 genesis, which reverts on an empty call.
    const CONTRACT: &str = "0x00000000219ab540356cbb839cbe05303d7705fa";
    const CALLDATA: &str = "0x0102030405060708";
    /// 21000 + eight non-zero bytes at the EIP-7623 floor.
    const WITH_CALLDATA: &str = "0x5348";

    async fn stock_store() -> Store {
        let genesis: &str = include_str!("../../../../fixtures/genesis/l1.json");
        let genesis: Genesis =
            serde_json::from_str(genesis).expect("Fatal: test config is invalid");
        let mut store =
            Store::new("test-store", EngineType::InMemory).expect("Fail to create in-memory db");
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    async fn estimate(call_object: Value) -> Result<Value, crate::utils::RpcErr> {
        let context = default_context_with_storage(stock_store().await).await;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_estimateGas",
            "params": [call_object, "latest"],
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await
    }

    /// A transfer to an ordinary funded account is what the short circuit exists for, and
    /// what it used to miss: the recipient exists, so the old `code.is_none()` was false
    /// and every such request ran the binary search instead of answering at once.
    #[tokio::test]
    async fn a_transfer_to_a_code_less_account_short_circuits() {
        let result = estimate(json!({
            "from": SENDER,
            "to": CODE_LESS_ACCOUNT,
            "value": "0x1",
        }))
        .await
        .unwrap();
        assert_eq!(result, Value::String("0x5208".to_string()));
    }

    /// An account absent from state has no code either, so it keeps taking the same path.
    #[tokio::test]
    async fn a_transfer_to_an_absent_account_short_circuits() {
        let result = estimate(json!({
            "from": SENDER,
            "to": ABSENT_ACCOUNT,
            "value": "0x1",
        }))
        .await
        .unwrap();
        assert_eq!(result, Value::String("0x5208".to_string()));
    }

    /// Calldata is not free, so a call carrying it is not a plain transfer however
    /// code-less the recipient: 21000 would under-report by the per-byte cost.
    #[tokio::test]
    async fn calldata_is_not_a_plain_transfer() {
        let result = estimate(json!({
            "from": SENDER,
            "to": ABSENT_ACCOUNT,
            "value": "0x1",
            "input": CALLDATA,
        }))
        .await
        .unwrap();
        assert_eq!(result, Value::String(WITH_CALLDATA.to_string()));
    }

    /// An empty call to a contract runs its fallback, which the short circuit must not
    /// price at 21000. The deposit contract from the l1 genesis reverts on an empty call,
    /// so the estimate is an error rather than a number.
    #[tokio::test]
    async fn an_empty_call_to_a_contract_is_not_a_plain_transfer() {
        assert!(
            estimate(json!({
                "from": SENDER,
                "to": CONTRACT,
                "value": "0x0",
            }))
            .await
            .is_err(),
            "an empty call to the deposit contract must not be priced as a transfer"
        );
    }
}

#[cfg(test)]
mod simulation_gas_cap_tests {
    use std::str::FromStr;

    use crate::rpc::{DEFAULT_RPC_GAS_CAP, map_http_requests};
    use crate::test_utils::default_context_with_storage;
    use crate::utils::{RpcErr, RpcRequest};
    use ethrex_common::U256;
    use ethrex_common::types::Genesis;
    use ethrex_storage::{EngineType, Store};
    use serde_json::{Value, json};

    /// Osaka at genesis, 25M block gas limit.
    const OSAKA_GENESIS: &str = include_str!("../../../../fixtures/genesis/l1.json");
    /// Amsterdam at genesis, 25M block gas limit.
    const AMSTERDAM_GENESIS: &str = include_str!("../../../../fixtures/genesis/l1-bal.json");
    /// Funded EOA present in both genesis files.
    const SENDER: &str = "0x00000a8d3f37af8def18832962ee008d8dca4f7b";
    /// Where the State Override Set places the contract under test.
    const CONTRACT: &str = "0x000000000000000000000000000000000000c0de";
    /// `GAS PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN`: returns the gas left at the first opcode.
    const GAS_LEFT_CODE: &str = "0x5a5f5260205ff3";
    /// Returns the gas left at entry when it is at least 10,000,000, reverts otherwise:
    /// `GAS PUSH4 10000000 DUP2 LT PUSH1 0x11 JUMPI PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN
    /// JUMPDEST PUSH0 PUSH0 REVERT`. The threshold sits under the Osaka per-transaction
    /// allowance (2^24), so only the RPC gas cap can put it out of reach.
    const NEEDS_10M_CODE: &str = "0x5a630098968081106011575f5260205ff35b5f5ffd";
    /// Same shape with a 20,000,000 threshold, above the EIP-8037 execution cap (2^24).
    const NEEDS_20M_CODE: &str = "0x5a6301312d0081106011575f5260205ff35b5f5ffd";
    /// What a call with no calldata has paid by the time `GAS` reports: the intrinsic
    /// 21,000 plus the 2 gas of the `GAS` opcode itself.
    const ENTRY_OVERHEAD: u64 = 21_000 + 2;
    const UNBOUNDED_GAS: &str = "0xffffffffffffffff";

    async fn store_from(genesis: &str) -> Store {
        let genesis: Genesis = serde_json::from_str(genesis).expect("test genesis is invalid");
        let mut store =
            Store::new("test-store", EngineType::InMemory).expect("Fail to create in-memory db");
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    fn call_object(gas: Option<&str>) -> Value {
        let mut object = json!({ "from": SENDER, "to": CONTRACT });
        if let Some(gas) = gas {
            object["gas"] = json!(gas);
        }
        object
    }

    fn overrides(code: &str) -> Value {
        json!({ CONTRACT: { "code": code } })
    }

    /// Runs `method` with `params` on a context from `genesis` whose RPC gas cap is
    /// `rpc_gas_cap`.
    async fn run(
        genesis: &str,
        rpc_gas_cap: u64,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Value, RpcErr> {
        let mut context = default_context_with_storage(store_from(genesis).await).await;
        context.rpc_gas_cap = rpc_gas_cap;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await
    }

    fn word(value: &Value) -> u64 {
        let word = U256::from_str(value.as_str().expect("hex string output")).unwrap();
        u64::try_from(word).expect("fits a u64")
    }

    /// `eth_call` runs with `min(gas, cap)`, so the gas it reports at entry is the cap
    /// minus the intrinsic cost however much the request asks for.
    #[tokio::test]
    async fn eth_call_runs_with_at_most_the_rpc_gas_cap() {
        let params = |gas| vec![call_object(gas), json!("latest"), overrides(GAS_LEFT_CODE)];

        let output = run(
            OSAKA_GENESIS,
            DEFAULT_RPC_GAS_CAP,
            "eth_call",
            params(Some(UNBOUNDED_GAS)),
        )
        .await
        .unwrap();
        assert_eq!(word(&output), DEFAULT_RPC_GAS_CAP - ENTRY_OVERHEAD);

        let output = run(
            OSAKA_GENESIS,
            1_000_000,
            "eth_call",
            params(Some(UNBOUNDED_GAS)),
        )
        .await
        .unwrap();
        assert_eq!(word(&output), 1_000_000 - ENTRY_OVERHEAD);

        // The default gas of a call object without `gas` is bounded too.
        let output = run(OSAKA_GENESIS, 1_000_000, "eth_call", params(None))
            .await
            .unwrap();
        assert_eq!(word(&output), 1_000_000 - ENTRY_OVERHEAD);
    }

    /// `rpc.gascap` 0 disables the cap: the request's gas is used as is.
    #[tokio::test]
    async fn rpc_gas_cap_zero_leaves_the_requested_gas_alone() {
        let params = vec![
            call_object(Some("0x1312d00")), // 20,000,000
            json!("latest"),
            overrides(GAS_LEFT_CODE),
        ];
        let output = run(OSAKA_GENESIS, 0, "eth_call", params).await.unwrap();
        assert_eq!(word(&output), 20_000_000 - ENTRY_OVERHEAD);
    }

    /// The `eth_estimateGas` search ceiling is `min(gas, allowance, cap)`: a contract that
    /// needs 10M gas is estimable under the default cap and unreachable under a 5M one.
    #[tokio::test]
    async fn estimate_gas_ceiling_is_bounded_by_the_rpc_gas_cap() {
        let params = || {
            vec![
                call_object(Some(UNBOUNDED_GAS)),
                json!("latest"),
                overrides(NEEDS_10M_CODE),
            ]
        };

        let estimate = run(
            OSAKA_GENESIS,
            DEFAULT_RPC_GAS_CAP,
            "eth_estimateGas",
            params(),
        )
        .await
        .unwrap();
        let estimate = word(&estimate);
        assert!(
            (10_000_000 + ENTRY_OVERHEAD..=16_777_216).contains(&estimate),
            "estimate {estimate} must cover the 10M the contract needs and stay within the Osaka allowance"
        );

        let error = run(OSAKA_GENESIS, 5_000_000, "eth_estimateGas", params())
            .await
            .unwrap_err();
        assert!(
            matches!(error, RpcErr::Revert { .. }),
            "with a 5M cap the contract can never get its 10M, got {error:?}"
        );
    }

    /// `eth_createAccessList` reports the revert a capped run hits.
    #[tokio::test]
    async fn create_access_list_runs_with_at_most_the_rpc_gas_cap() {
        let params = || {
            vec![
                call_object(Some(UNBOUNDED_GAS)),
                json!("latest"),
                overrides(NEEDS_10M_CODE),
            ]
        };

        let result = run(
            OSAKA_GENESIS,
            DEFAULT_RPC_GAS_CAP,
            "eth_createAccessList",
            params(),
        )
        .await
        .unwrap();
        assert!(result.get("error").is_none(), "unexpected error: {result}");

        let result = run(OSAKA_GENESIS, 5_000_000, "eth_createAccessList", params())
            .await
            .unwrap();
        assert!(
            result.get("error").is_some(),
            "the capped run must revert: {result}"
        );
    }

    /// `debug_traceCall` is a simulation RPC too: the traced call runs with the cap.
    #[tokio::test]
    async fn trace_call_runs_with_at_most_the_rpc_gas_cap() {
        let params = vec![
            call_object(Some(UNBOUNDED_GAS)),
            json!("latest"),
            json!({ "tracer": "callTracer" }),
            overrides(GAS_LEFT_CODE),
        ];
        let frame = run(OSAKA_GENESIS, 1_000_000, "debug_traceCall", params)
            .await
            .unwrap();
        assert_eq!(word(&frame["gas"]), 1_000_000);
        assert_eq!(word(&frame["output"]), 1_000_000 - ENTRY_OVERHEAD);
    }

    /// After Amsterdam a transaction spends at most 2^24 gas on execution (EIP-8037) and the
    /// rest of its limit funds the state-gas reservoir. `eth_call` lifts that cap, as geth
    /// does, so a read-only call needing 20M gas of computation succeeds with a 25M limit;
    /// `eth_estimateGas` and `eth_createAccessList` keep it, since a transaction with their
    /// answer could not run.
    #[tokio::test]
    async fn eth_call_spends_its_whole_gas_limit_on_execution_after_amsterdam() {
        let params = || {
            vec![
                call_object(Some("0x17d7840")), // 25,000,000, the block gas limit
                json!("latest"),
                overrides(NEEDS_20M_CODE),
            ]
        };

        let output = run(AMSTERDAM_GENESIS, DEFAULT_RPC_GAS_CAP, "eth_call", params())
            .await
            .unwrap();
        assert!(
            word(&output) >= 20_000_000,
            "eth_call must have more than 2^24 execution gas, had {}",
            word(&output)
        );

        let error = run(
            AMSTERDAM_GENESIS,
            DEFAULT_RPC_GAS_CAP,
            "eth_estimateGas",
            params(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, RpcErr::Revert { .. }),
            "no transaction can execute this with 20M, got {error:?}"
        );

        let result = run(
            AMSTERDAM_GENESIS,
            DEFAULT_RPC_GAS_CAP,
            "eth_createAccessList",
            params(),
        )
        .await
        .unwrap();
        assert!(
            result.get("error").is_some(),
            "the capped run must revert: {result}"
        );
    }
}
