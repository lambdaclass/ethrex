use std::sync::Arc;

use bytes::Bytes;
use ethrex_rlp::encode::RLPEncode;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    cache::{BlockReceiptsJson, join_on_build_pool, map_in_order},
    response::{HexQuantity, RpcOutput},
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler, TypedRpcHandler},
    types::{
        block::{RpcBlock, RpcHeader},
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag},
        receipt::{RpcReceipt, RpcReceiptBlockInfo, RpcReceiptTxInfo},
    },
    utils::RpcErr,
};
use ethrex_common::{
    H256, U256,
    types::{
        Block, BlockBody, BlockHash, BlockHeader, BlockNumber, Receipt, Transaction, blob_base_fee,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use tokio::sync::OwnedSemaphorePermit;

pub struct GetBlockByNumberRequest {
    pub block: BlockIdentifier,
    pub hydrated: bool,
}

pub struct GetBlockByHashRequest {
    pub block: BlockHash,
    pub hydrated: bool,
}

pub struct GetHeaderByNumberRequest {
    pub block: BlockIdentifier,
}

pub struct GetHeaderByHashRequest {
    pub block: BlockHash,
}

pub struct GetBlockTransactionCountRequest {
    pub block: BlockIdentifierOrHash,
}

pub struct GetBlockReceiptsRequest {
    pub block: BlockIdentifierOrHash,
}

#[derive(Clone, Debug)]
pub struct GetRawHeaderRequest {
    pub block: BlockIdentifier,
}

pub struct GetRawBlockRequest {
    pub block: BlockIdentifier,
}

pub struct GetRawReceipts {
    pub block: BlockIdentifier,
}

/// `eth_getUncleCountByBlockHash` / `eth_getUncleCountByBlockNumber`.
pub struct GetUncleCountRequest {
    pub block: BlockIdentifierOrHash,
}

pub struct BlockNumberRequest;
pub struct GetBlobBaseFee;

impl RpcHandler for GetBlockByNumberRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetBlockByNumberRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 2 params".to_owned()));
        };
        Ok(GetBlockByNumberRequest {
            block: BlockIdentifier::parse_param(&params[0], 0)?,
            hydrated: serde_json::from_str(params[1].get())?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let block = self.handle_typed(&context).await?;
        serde_json::to_value(&block).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetBlockByNumberRequest {
    type Output = Option<RpcBlock>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Option<RpcBlock>, RpcErr> {
        let storage = &context.storage;
        debug!("Requested block with number: {}", self.block);
        let number = self.block.resolve_block_number(storage).await?;
        let Some(hash) = canonical_hash_at(storage, number).await? else {
            return Ok(None);
        };
        let Some((header, body)) = block_parts(storage, hash).await? else {
            return Ok(None);
        };
        RpcBlock::build(header, body, hash, self.hydrated).map(Some)
    }
}

impl RawRpcHandler for GetBlockByNumberRequest {
    /// A block named by number or as the latest, canonical and kept serialized, is answered
    /// from memory, without yielding when its canonical hash is cached (a hash that is not
    /// is read on a blocking thread); any other is resolved, read and built in a boxed
    /// future, so a kept block is answered without allocating that future. A canonical hash
    /// found for a block that is not kept is not read again.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!("Requested block with number: {}", self.block);
        let in_memory_hash = match self.block.number_in_memory(&context.storage) {
            Some(number) => context.storage.get_canonical_block_hash(number).await?,
            None => None,
        };
        if let Some(hash) = in_memory_hash
            && let Some(block) = context.result_cache.cached_block(&hash, self.hydrated)
        {
            return Ok(RpcOutput::Raw(block));
        }
        Box::pin(async move {
            let hash = match in_memory_hash {
                Some(hash) => hash,
                None => {
                    let number = self.block.resolve_block_number(&context.storage).await?;
                    let Some(hash) = canonical_hash_at(&context.storage, number).await? else {
                        return Ok(null_output());
                    };
                    hash
                }
            };
            serialized_block(context, hash, self.hydrated).await
        })
        .await
    }
}

impl RpcHandler for GetBlockByHashRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetBlockByHashRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 2 params".to_owned()));
        };
        Ok(GetBlockByHashRequest {
            block: serde_json::from_str(params[0].get())?,
            hydrated: serde_json::from_str(params[1].get())?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let block = self.handle_typed(&context).await?;
        serde_json::to_value(&block).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetBlockByHashRequest {
    type Output = Option<RpcBlock>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Option<RpcBlock>, RpcErr> {
        let storage = &context.storage;
        debug!("Requested block with hash: {:#x}", self.block);
        let Some((header, body)) = block_parts(storage, self.block).await? else {
            return Ok(None);
        };
        RpcBlock::build(header, body, self.block, self.hydrated).map(Some)
    }
}

impl RawRpcHandler for GetBlockByHashRequest {
    /// A block kept serialized is answered from memory before any await; any other is read
    /// and built in a boxed future, so a kept block is answered without allocating that
    /// future.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!("Requested block with hash: {:#x}", self.block);
        if let Some(block) = context
            .result_cache
            .cached_block(&self.block, self.hydrated)
        {
            return Ok(RpcOutput::Raw(block));
        }
        Box::pin(serialized_block(context, self.block, self.hydrated)).await
    }
}

impl RpcHandler for GetHeaderByNumberRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetHeaderByNumberRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(GetHeaderByNumberRequest {
            block: BlockIdentifier::parse_param(&params[0], 0)?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let header = self.handle_typed(&context).await?;
        serde_json::to_value(header).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetHeaderByNumberRequest {
    type Output = Option<RpcHeader>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Option<RpcHeader>, RpcErr> {
        let storage = &context.storage;
        debug!("Requested header with number: {}", self.block);
        // Per the spec, the pending tag returns null instead of aliasing latest.
        if matches!(self.block, BlockIdentifier::Tag(BlockTag::Pending)) {
            return Ok(None);
        }
        let block_number = match self.block.resolve_block_number(storage).await? {
            Some(block_number) => block_number,
            _ => return Ok(None),
        };
        let header = match storage.get_block_header(block_number)? {
            Some(header) => header,
            _ => return Ok(None),
        };
        let hash = header.hash();
        Ok(Some(RpcHeader { hash, header }))
    }
}

impl RpcHandler for GetHeaderByHashRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetHeaderByHashRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(GetHeaderByHashRequest {
            block: serde_json::from_str(params[0].get())?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let header = self.handle_typed(&context).await?;
        serde_json::to_value(header).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetHeaderByHashRequest {
    type Output = Option<RpcHeader>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Option<RpcHeader>, RpcErr> {
        let storage = &context.storage;
        debug!("Requested header with hash: {:#x}", self.block);
        let Some(header) = storage.get_block_header_by_hash(self.block)? else {
            return Ok(None);
        };
        Ok(Some(RpcHeader {
            hash: self.block,
            header,
        }))
    }
}

impl RpcHandler for GetBlockTransactionCountRequest {
    fn parse(
        params: &Option<Vec<Box<RawValue>>>,
    ) -> Result<GetBlockTransactionCountRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(GetBlockTransactionCountRequest {
            block: BlockIdentifierOrHash::parse_param(&params[0], 0)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let count = self.handle_typed(&context).await?;
        Ok(count.map_or(Value::Null, Value::String))
    }
}

impl TypedRpcHandler for GetBlockTransactionCountRequest {
    type Output = Option<String>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Option<String>, RpcErr> {
        debug!("Requested transaction count for block: {}", self.block);
        let Some(block_body) = body_of_block(&context.storage, &self.block).await? else {
            return Ok(None);
        };
        let transaction_count = block_body.transactions.len();

        Ok(Some(format!("{transaction_count:#x}")))
    }
}

impl RpcHandler for GetUncleCountRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetUncleCountRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(GetUncleCountRequest {
            block: BlockIdentifierOrHash::parse_param(&params[0], 0)?,
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let count = self.handle_typed(&context).await?;
        Ok(count.map_or(Value::Null, Value::String))
    }
}

impl TypedRpcHandler for GetUncleCountRequest {
    type Output = Option<String>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Option<String>, RpcErr> {
        debug!("Requested uncle count for block: {}", self.block);
        // Post-merge every canonical block has an empty ommers list, so this is
        // always `0x0` in practice. It is still derived from the stored body
        // rather than hardcoded, so pre-merge history read from a synced archive
        // answers truthfully. An unknown block yields `null`, matching the
        // transaction-count getters and the other clients.
        let Some(block_body) = body_of_block(&context.storage, &self.block).await? else {
            return Ok(None);
        };
        let uncle_count = block_body.ommers.len();

        Ok(Some(format!("{uncle_count:#x}")))
    }
}

impl RpcHandler for GetBlockReceiptsRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetBlockReceiptsRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(GetBlockReceiptsRequest {
            block: BlockIdentifierOrHash::parse_param(&params[0], 0)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let receipts = self.handle_typed(&context).await?;
        serde_json::to_value(&receipts).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetBlockReceiptsRequest {
    type Output = Option<Vec<RpcReceipt>>;

    async fn handle_typed(
        &self,
        context: &RpcApiContext,
    ) -> Result<Option<Vec<RpcReceipt>>, RpcErr> {
        let storage = &context.storage;
        debug!("Requested receipts for block: {}", self.block);
        let Some(hash) = block_hash_of(storage, &self.block).await? else {
            return Ok(None);
        };
        let Some((header, body)) = block_parts(storage, hash).await? else {
            return Ok(None);
        };
        get_all_block_rpc_receipts(header, body, storage)
            .await
            .map(Some)
    }
}

impl RawRpcHandler for GetBlockReceiptsRequest {
    /// The receipts of a block named by hash, by number or as the latest, kept serialized,
    /// are answered from memory, without yielding when the block's canonical hash is cached
    /// (a hash that is not is read on a blocking thread); any others are resolved, read and
    /// built in a boxed future, so kept receipts are answered without allocating that
    /// future. A block hash found for receipts that are not kept is not read again.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!("Requested receipts for block: {}", self.block);
        let kept_hash = match &self.block {
            BlockIdentifierOrHash::Hash(hash) => Some(*hash),
            BlockIdentifierOrHash::Identifier(id) => match id.number_in_memory(&context.storage) {
                Some(number) => context.storage.get_canonical_block_hash(number).await?,
                None => None,
            },
        };
        if let Some(receipts) =
            kept_hash.and_then(|hash| context.result_cache.cached_receipts(&hash))
        {
            return Ok(RpcOutput::Raw(receipts.all()));
        }
        Box::pin(async move {
            let storage = &context.storage;
            let hash = match kept_hash {
                Some(hash) => Some(hash),
                None => block_hash_of(storage, &self.block).await?,
            };
            let Some(hash) = hash else {
                return Ok(null_output());
            };
            let receipts = context
                .result_cache
                .block_receipts(hash, serialize_block_receipts(context, hash))
                .await?;
            Ok(receipts.map_or_else(null_output, |receipts| RpcOutput::Raw(receipts.all())))
        })
        .await
    }
}

impl RpcHandler for GetRawHeaderRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetRawHeaderRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(GetRawHeaderRequest {
            block: BlockIdentifier::parse_param(&params[0], 0)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!(
            "Requested raw header for block with identifier: {}",
            self.block
        );
        let block_number = match self.block.resolve_block_number(&context.storage).await? {
            Some(block_number) => block_number,
            _ => return Ok(Value::Null),
        };
        let header = context
            .storage
            .get_block_header(block_number)?
            .ok_or(RpcErr::ServerError("Header not found".to_owned()))?;

        let str_encoded = format!("0x{}", hex::encode(header.encode_to_vec()));
        Ok(Value::String(str_encoded))
    }
}

impl RpcHandler for GetRawBlockRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetRawBlockRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };

        Ok(GetRawBlockRequest {
            block: BlockIdentifier::parse_param(&params[0], 0)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Requested raw block: {}", self.block);
        let block_number = match self.block.resolve_block_number(&context.storage).await? {
            Some(block_number) => block_number,
            _ => return Ok(Value::Null),
        };
        let header = context.storage.get_block_header(block_number)?;
        let body = get_block_body(&context.storage, block_number).await?;
        let (header, body) = match (header, body) {
            (Some(header), Some(body)) => (header, body),
            _ => return Ok(Value::Null),
        };
        let block = Block::new(header, body).encode_to_vec();

        serde_json::to_value(format!("0x{}", hex::encode(block)))
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl RpcHandler for GetRawReceipts {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };

        Ok(GetRawReceipts {
            block: BlockIdentifier::parse_param(&params[0], 0)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let storage = &context.storage;
        let block_number = match self.block.resolve_block_number(storage).await? {
            Some(block_number) => block_number,
            _ => return Ok(Value::Null),
        };
        let header = match storage.get_block_header(block_number)? {
            Some(header) => header,
            None => return Ok(Value::Null),
        };
        let receipts: Vec<String> = get_all_block_receipts(header, storage)
            .await?
            .iter()
            .map(|receipt| {
                format!(
                    "0x{}",
                    hex::encode(receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto))
                )
            })
            .collect();
        serde_json::to_value(receipts).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl RpcHandler for BlockNumberRequest {
    fn parse(_params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(Self {})
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let number = self.handle_typed(&context).await?;
        Ok(Value::String(format!("{:#x}", number.0)))
    }
}

impl TypedRpcHandler for BlockNumberRequest {
    type Output = HexQuantity;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<HexQuantity, RpcErr> {
        debug!("Requested latest block number");
        Ok(HexQuantity(context.storage.get_latest_block_number()?))
    }
}

impl RpcHandler for GetBlobBaseFee {
    fn parse(_params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(Self {})
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(&context).await.map(Value::String)
    }
}

impl TypedRpcHandler for GetBlobBaseFee {
    type Output = String;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<String, RpcErr> {
        debug!("Requested blob gas price");
        let header = context.storage.try_get_latest_block_header()?;
        let config = context.storage.chain_config_ref();
        let blob_base_fee = blob_base_fee(&header, config).ok_or_else(no_blob_base_fee)?;

        Ok(format!("{blob_base_fee:#x}"))
    }
}

/// `4444` for a block below the earliest one whose body and receipts are kept.
/// Returns `4444` (`PrunedHistoryUnavailable`) when `number` lies below the node's retained
/// block-body floor. Genesis (`0`) is always retained.
pub(crate) async fn ensure_history_retained(
    storage: &Store,
    number: BlockNumber,
) -> Result<(), RpcErr> {
    if number == 0 || number > storage.get_latest_block_number()? {
        return Ok(());
    }
    let earliest = storage.get_earliest_block_number().await?;
    let body_floor = earliest.max(storage.get_body_floor().await?.unwrap_or(earliest));
    if number < body_floor {
        return Err(pruned_history(number, body_floor));
    }
    Ok(())
}

/// Returns `4444` (`PrunedHistoryUnavailable`) when `number` lies below the node's retained
/// receipts/logs floor. When an explicit persisted `receipt_floor` is recorded, blocks from
/// `receipt_floor` upward (inclusive) are permitted; otherwise falls back to the legacy
/// snap-pivot check (`number <= earliest`). Genesis (`0`) is always retained.
pub(crate) async fn ensure_receipts_retained(
    storage: &Store,
    number: BlockNumber,
) -> Result<(), RpcErr> {
    if number == 0 || number > storage.get_latest_block_number()? {
        return Ok(());
    }
    let earliest = storage.get_earliest_block_number().await?;
    if let Some(receipt_floor) = storage.get_receipt_floor().await? {
        let floor = earliest.max(receipt_floor);
        if number < floor {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "receipts of block {number} are unavailable, receipts are available from block {floor}"
            )));
        }
        return Ok(());
    }
    if number < earliest {
        return Err(pruned_history(number, earliest));
    }
    if number == earliest {
        return Err(RpcErr::PrunedHistoryUnavailable(format!(
            "receipts of block {number} are unavailable, receipts are available from block {}",
            number + 1
        )));
    }
    Ok(())
}

/// Returns `4444` (`PrunedHistoryUnavailable`) when `number` lies below an explicitly persisted
/// `receipt_floor` (or below `earliest` / `body_floor`). Used before header-bloom filtering in
/// `eth_getLogs` so queries crossing an explicit receipt floor never return partial empty logs.
pub(crate) async fn ensure_logs_retained(
    storage: &Store,
    number: BlockNumber,
) -> Result<(), RpcErr> {
    ensure_history_retained(storage, number).await?;
    if number == 0 || number > storage.get_latest_block_number()? {
        return Ok(());
    }
    if let Some(receipt_floor) = storage.get_receipt_floor().await?
        && number < receipt_floor
    {
        return Err(RpcErr::PrunedHistoryUnavailable(format!(
            "logs of block {number} are unavailable, receipts are available from block {receipt_floor}"
        )));
    }
    Ok(())
}

pub(crate) fn pruned_history(number: BlockNumber, earliest: BlockNumber) -> RpcErr {
    RpcErr::PrunedHistoryUnavailable(format!(
        "history of block {number} is unavailable, the earliest block with history is {earliest}"
    ))
}

pub(crate) async fn get_block_body(
    storage: &Store,
    number: BlockNumber,
) -> Result<Option<BlockBody>, RpcErr> {
    if let Some(body) = storage.get_block_body(number).await? {
        return Ok(Some(body));
    }
    ensure_history_retained(storage, number).await?;
    // Backfill may have stored the body and lowered the earliest block since the first read.
    Ok(storage.get_block_body(number).await?)
}

/// `null`, the result for a block or receipts not found.
fn null_output() -> RpcOutput {
    RpcOutput::Raw(Bytes::from_static(b"null"))
}

/// The canonical hash of block `number`. A number without one below the earliest block with
/// history is pruned history, as reading its body would report.
async fn canonical_hash_at(
    storage: &Store,
    number: Option<BlockNumber>,
) -> Result<Option<BlockHash>, RpcErr> {
    let Some(number) = number else {
        return Ok(None);
    };
    if let Some(hash) = storage.get_canonical_block_hash(number).await? {
        return Ok(Some(hash));
    }
    ensure_history_retained(storage, number).await?;
    Ok(None)
}

/// The hash of the block `block` names: a hash names its own block, canonical or not, and a
/// number or tag the canonical block at that height (see [`canonical_hash_at`]).
async fn block_hash_of(
    storage: &Store,
    block: &BlockIdentifierOrHash,
) -> Result<Option<BlockHash>, RpcErr> {
    match block {
        BlockIdentifierOrHash::Hash(hash) => Ok(Some(*hash)),
        BlockIdentifierOrHash::Identifier(id) => {
            canonical_hash_at(storage, id.resolve_block_number(storage).await?).await
        }
    }
}

/// The body of the block `block` names (see [`block_hash_of`]), or `None` if the block or its
/// body is missing. A body missing below the earliest block with history is pruned history.
async fn body_of_block(
    storage: &Store,
    block: &BlockIdentifierOrHash,
) -> Result<Option<BlockBody>, RpcErr> {
    let Some(hash) = block_hash_of(storage, block).await? else {
        return Ok(None);
    };
    if let Some(body) = storage.get_block_body_by_hash(hash).await? {
        return Ok(Some(body));
    }
    let Some(number) = storage.get_block_number(hash).await? else {
        return Ok(None);
    };
    ensure_history_retained(storage, number).await?;
    // As in `get_block_body`.
    Ok(storage.get_block_body_by_hash(hash).await?)
}

/// The header and body of block `hash`, or `None` if either is missing. A body missing below
/// the earliest block with history is pruned history.
async fn block_parts(
    storage: &Store,
    hash: BlockHash,
) -> Result<Option<(BlockHeader, BlockBody)>, RpcErr> {
    let Some(header) = storage.get_block_header_by_hash(hash)? else {
        return Ok(None);
    };
    let body = match storage.get_block_body_by_hash(hash).await? {
        Some(body) => Some(body),
        None => {
            ensure_history_retained(storage, header.number).await?;
            // As in `get_block_body`.
            storage.get_block_body_by_hash(hash).await?
        }
    };
    Ok(body.map(|body| (header, body)))
}

/// What [`serialized_block`] found of a block in its first hop.
enum BlockRead {
    /// The block, serialized.
    Built(Bytes),
    /// The block's header is not stored.
    MissingHeader,
    /// The block's body is not stored; its header is handed back.
    MissingBody(Box<BlockHeader>),
}

/// The block `hash` serialized, from the result cache or read and built.
///
/// The header and the body are both read where the block is built, off the async workers,
/// in one hop, which waits only for a build permit, never for the permits of scans over
/// many blocks. A body not found there is looked for again as [`block_parts`] looks for it:
/// missing below the earliest block with history it is pruned history, and backfill may
/// have stored it since.
async fn serialized_block(
    context: &RpcApiContext,
    hash: BlockHash,
    hydrated: bool,
) -> Result<RpcOutput, RpcErr> {
    let build = async {
        let storage = &context.storage;
        let reader = storage.clone();
        let read_and_built = run_build(context, false, move || {
            let Some(header) = reader.get_block_header_by_hash(hash)? else {
                return Ok(BlockRead::MissingHeader);
            };
            match reader.get_block_body_by_hash_sync(hash)? {
                Some(body) => serialize_block(header, body, hash, hydrated).map(BlockRead::Built),
                None => Ok(BlockRead::MissingBody(Box::new(header))),
            }
        })
        .await?;
        let header = match read_and_built {
            BlockRead::Built(block) => return Ok(Some(block)),
            BlockRead::MissingHeader => return Ok(None),
            BlockRead::MissingBody(header) => *header,
        };
        ensure_history_retained(storage, header.number).await?;
        let Some(body) = storage.get_block_body_by_hash(hash).await? else {
            return Ok(None);
        };
        let inline = body.transactions.is_empty();
        run_build(context, inline, move || {
            serialize_block(header, body, hash, hydrated)
        })
        .await
        .map(Some)
    };
    let block = context.result_cache.block(hash, hydrated, build).await?;
    Ok(block.map_or_else(null_output, RpcOutput::Raw))
}

/// Block `hash` serialized as `eth_getBlockByHash` answers it, with full transactions if
/// `hydrated`. Without them the transactions are only hashed, which takes too little to be
/// worth the build pool; with them each one's sender is recovered, on the build pool for a
/// large block. Call from a blocking context.
fn serialize_block(
    header: BlockHeader,
    body: BlockBody,
    hash: BlockHash,
    hydrated: bool,
) -> Result<Bytes, RpcErr> {
    if hydrated {
        RpcBlock::serialize_hydrated_in_parallel(header, body, hash).map(Bytes::from)
    } else {
        serialize_result(&RpcBlock::build(header, body, hash, false)?)
    }
}

/// The receipts of block `hash`, read and built serialized.
///
/// The block is read and its receipts built on a blocking thread once a build permit is
/// free, header included, as [`block_receipts_json`] does; a body not found there is looked
/// for again as [`block_parts`] looks for it.
async fn serialize_block_receipts(
    context: &RpcApiContext,
    hash: BlockHash,
) -> Result<Option<Arc<BlockReceiptsJson>>, RpcErr> {
    let storage = &context.storage;
    let read_and_build = || {
        let reader = storage.clone();
        run_build(context, false, move || block_receipts_json(&reader, hash))
    };
    let receipts = match read_and_build().await? {
        BlockReceiptsRead::MissingBody(number) => {
            ensure_history_retained(storage, number).await?;
            read_and_build().await?
        }
        read => read,
    };
    match receipts {
        BlockReceiptsRead::Built(json) => Ok(Some(json)),
        BlockReceiptsRead::MissingHeader | BlockReceiptsRead::MissingBody(_) => Ok(None),
        BlockReceiptsRead::CountMismatch {
            number,
            expected,
            found,
        } => {
            ensure_receipts_retained(storage, number).await?;
            Err(RpcErr::Internal(format!(
                "Expected {expected} receipts, got {found}"
            )))
        }
    }
}

/// What [`block_receipts_json`] found of a block.
enum BlockReceiptsRead {
    /// The block's receipts, serialized.
    Built(Arc<BlockReceiptsJson>),
    /// The block's header is not stored.
    MissingHeader,
    /// The block's body is not stored; the block's number is handed back.
    MissingBody(BlockNumber),
    /// The receipts of block `number` are not as many as its transactions.
    CountMismatch {
        number: BlockNumber,
        expected: usize,
        found: usize,
    },
}

/// Reads block `hash` and builds its receipts serialized: the header first, then the body
/// and the receipts at once on the build pool, and each receipt built and serialized there,
/// in parallel for a large block, the array then joined at its exact length. What was read
/// is checked as [`block_parts`] and [`block_receipts_of`] check it, in the same order: the
/// header, then the body, then the genesis block, which has no receipts, then the
/// receipts, then their count. Call from a blocking context.
fn block_receipts_json(storage: &Store, hash: BlockHash) -> Result<BlockReceiptsRead, RpcErr> {
    let Some(header) = storage.get_block_header_by_hash(hash)? else {
        return Ok(BlockReceiptsRead::MissingHeader);
    };
    let genesis = header.parent_hash.is_zero();
    let (body, receipts) = join_on_build_pool(
        || storage.get_block_body_by_hash_sync(hash),
        || {
            if genesis {
                Ok(Vec::new())
            } else {
                storage.get_receipts_for_block_sync(&hash)
            }
        },
    );
    let Some(body) = body? else {
        return Ok(BlockReceiptsRead::MissingBody(header.number));
    };
    if genesis {
        return BlockReceiptsJson::serialize::<RpcReceipt>(&[])
            .map(|json| BlockReceiptsRead::Built(Arc::new(json)));
    }
    let blob_base_fee = blob_base_fee(&header, storage.chain_config_ref());
    let mut receipts = receipts?;
    let expected = body.transactions.len();
    // Only as many receipts count as the block has transactions, as when they were read up
    // to that count.
    receipts.truncate(expected);
    if receipts.len() != expected {
        return Ok(BlockReceiptsRead::CountMismatch {
            number: header.number,
            expected,
            found: receipts.len(),
        });
    }
    let receipts = build_block_rpc_receipts(
        header,
        body.transactions,
        receipts,
        blob_base_fee,
        true,
        serialize_receipt,
    )?;
    Ok(BlockReceiptsRead::Built(Arc::new(
        BlockReceiptsJson::from_serialized(&receipts),
    )))
}

/// `receipt` serialized, into a buffer sized for a typical receipt with its logs up front,
/// rather than one grown from empty as it is written.
fn serialize_receipt(receipt: RpcReceipt) -> Result<Vec<u8>, RpcErr> {
    let mut json = Vec::with_capacity(768 + receipt.logs.len() * 384);
    serde_json::to_writer(&mut json, &receipt)
        .map_err(|error| RpcErr::Internal(error.to_string()))?;
    Ok(json)
}

/// Runs a single-block result build on a blocking thread once a build permit is free, or
/// right here when `inline`, for a block without transactions, whose build is cheap.
pub(crate) async fn run_build<T: Send + 'static>(
    context: &RpcApiContext,
    inline: bool,
    build: impl FnOnce() -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    if inline {
        return build();
    }
    let permit = context.result_cache.build_permit().await?;
    on_blocking_thread(permit, build).await
}

/// Runs a scan over many blocks, or what finishes one, on a blocking thread once a scan
/// permit is free, or right here when `inline`, for a scan cheap enough. Scans have
/// permits of their own, so they never wait for a permit behind single-block builds nor
/// hold one up; their reads still share the build pool's threads with those builds.
pub(crate) async fn run_scan<T: Send + 'static>(
    context: &RpcApiContext,
    inline: bool,
    scan: impl FnOnce() -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    if inline {
        return scan();
    }
    let permit = context.result_cache.scan_permit().await?;
    on_blocking_thread(permit, scan).await
}

/// Runs `work` on a blocking thread of the async runtime, holding `permit` there until it
/// ends, and gives its result. Dropping the returned future does not stop `work`, which
/// keeps its permit until it ends: a dropped request cannot let more work run than the
/// permits allow.
pub(crate) async fn on_blocking_thread<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    work: impl FnOnce() -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|error| RpcErr::Internal(error.to_string()))?
}

/// `value` serialized, without spare capacity: a cache charges results by their length.
pub(crate) fn serialize_result<T: serde::Serialize>(value: &T) -> Result<Bytes, RpcErr> {
    let mut json =
        serde_json::to_vec(value).map_err(|error| RpcErr::Internal(error.to_string()))?;
    json.shrink_to_fit();
    Ok(Bytes::from(json))
}

/// The error for a block whose blob base fee is past `U256::MAX`, which has no value to report.
pub(crate) fn no_blob_base_fee() -> RpcErr {
    RpcErr::Internal("the blob base fee does not fit in 256 bits".to_owned())
}

/// Fetches the RPC receipts of every transaction in a block (for `eth_getBlockReceipts`).
pub async fn get_all_block_rpc_receipts(
    header: BlockHeader,
    body: BlockBody,
    storage: &Store,
) -> Result<Vec<RpcReceipt>, RpcErr> {
    let Some((receipts, blob_base_fee)) =
        block_receipts_of(&header, body.transactions.len(), storage).await?
    else {
        return Ok(Vec::new());
    };
    build_block_rpc_receipts(
        header,
        body.transactions,
        receipts,
        blob_base_fee,
        false,
        Ok,
    )
}

/// The receipts of `header`'s block, checked against its `tx_count` transactions, and the
/// blob base fee those of blob transactions report. `None` for the genesis block, which has
/// no receipts.
async fn block_receipts_of(
    header: &BlockHeader,
    tx_count: usize,
    storage: &Store,
) -> Result<Option<(Vec<Receipt>, Option<U256>)>, RpcErr> {
    // Check if this is the genesis block
    if header.parent_hash.is_zero() {
        return Ok(None);
    }
    let blob_base_fee = blob_base_fee(header, storage.chain_config_ref());
    let receipts = storage
        .get_receipts_for_block_from_index(&header.hash(), 0, Some(tx_count))
        .await?;
    // Return 500 on receipt count mismatch — this indicates data corruption
    // (missing receipts for a block that exists).
    if receipts.len() != tx_count {
        ensure_receipts_retained(storage, header.number).await?;
        return Err(RpcErr::Internal(format!(
            "Expected {} receipts, got {}",
            tx_count,
            receipts.len()
        )));
    }
    Ok(Some((receipts, blob_base_fee)))
}

/// Builds the RPC receipts of a block from its transactions and their receipts, consuming
/// both, and hands each to `finish`, which gives what is returned for it. `in_parallel`
/// recovers a large block's senders and runs `finish` in parallel, and must only be set in
/// a blocking context.
fn build_block_rpc_receipts<T: Send>(
    header: BlockHeader,
    transactions: Vec<Transaction>,
    receipts: Vec<Receipt>,
    blob_base_fee: Option<U256>,
    in_parallel: bool,
    finish: impl Fn(RpcReceipt) -> Result<T, RpcErr> + Send + Sync,
) -> Result<Vec<T>, RpcErr> {
    let base_fee_per_gas = header.base_fee_per_gas;
    let block_timestamp = header.timestamp;
    let block_info = RpcReceiptBlockInfo::from_block_header(header);
    // A receipt's own gas and first log index follow from the receipts before it.
    let mut last_cumulative_gas_used = 0;
    let mut current_log_index = 0;
    let parts: Vec<_> = transactions
        .into_iter()
        .zip(receipts)
        .map(|(tx, receipt)| {
            let gas_used = receipt.cumulative_gas_used - last_cumulative_gas_used;
            last_cumulative_gas_used += gas_used;
            let first_log_index = current_log_index;
            current_log_index += receipt.logs.len() as u64;
            (tx, receipt, gas_used, first_log_index)
        })
        .collect();
    let build = |index: usize, (tx, receipt, gas_used, first_log_index)| {
        let tx_info = RpcReceiptTxInfo::from_transaction(
            tx,
            index as u64,
            gas_used,
            blob_base_fee,
            base_fee_per_gas,
        )?;
        finish(RpcReceipt::new(
            receipt,
            tx_info,
            block_info.clone(),
            first_log_index,
            block_timestamp,
        ))
    };
    if in_parallel {
        map_in_order(parts, build)
    } else {
        parts
            .into_iter()
            .enumerate()
            .map(|(index, part)| build(index, part))
            .collect()
    }
}

/// Fetches the RPC receipt of the transaction at `index` in a block whose body is at hand,
/// or `None` if the block has no such transaction. `eth_getTransactionReceipt` reads only
/// that transaction instead (see [`transaction_rpc_receipt`]) and shares the rest.
///
/// The receipt's gas used and first log index depend on the receipts before it,
/// so receipts `0..=index` are read, but only the target transaction's sender and
/// hash are computed: the transactions before it contribute nothing else to the
/// result, and recovering each of their senders made the cost of the call grow
/// with the transaction's position in the block.
#[cfg(test)]
pub async fn get_block_rpc_receipt(
    header: BlockHeader,
    mut body: BlockBody,
    storage: &Store,
    index: u64,
) -> Result<Option<RpcReceipt>, RpcErr> {
    let tx_position = index as usize;
    let tx =
        (tx_position < body.transactions.len()).then(|| body.transactions.swap_remove(tx_position));
    rpc_receipt_of(header, tx, None, storage, index).await
}

/// The RPC receipt of transaction `transaction_hash`, at `index` in block `block_hash` (for
/// `eth_getTransactionReceipt`), reading the block's header and that one transaction
/// rather than the whole body, or `None` if either is missing. The hash is the one the
/// transaction was found by, so it is not computed again.
pub(crate) async fn transaction_rpc_receipt(
    storage: &Store,
    block_hash: BlockHash,
    index: u64,
    transaction_hash: H256,
) -> Result<Option<RpcReceipt>, RpcErr> {
    let Some(header) = storage.get_block_header_by_hash(block_hash)? else {
        return Ok(None);
    };
    let Some(tx) = storage
        .get_transaction_by_location(block_hash, index)
        .await?
    else {
        return Ok(None);
    };
    rpc_receipt_of(header, Some(tx), Some(transaction_hash), storage, index).await
}

/// [`get_block_rpc_receipt`] given the block's transaction at `index`, and its hash if
/// known, or `None` if it has no such transaction.
async fn rpc_receipt_of(
    header: BlockHeader,
    tx: Option<Transaction>,
    tx_hash: Option<H256>,
    storage: &Store,
    index: u64,
) -> Result<Option<RpcReceipt>, RpcErr> {
    // Check if this is the genesis block
    if header.parent_hash.is_zero() {
        return Ok(None);
    }
    let blob_base_fee = blob_base_fee(&header, storage.chain_config_ref());
    let base_fee_per_gas = header.base_fee_per_gas;
    let block_number = header.number;
    let block_hash = header.hash();
    let block_timestamp = header.timestamp;
    let block_info = RpcReceiptBlockInfo::from_block_header(header);
    let fetch_count = (index + 1) as usize;
    let mut receipts = storage
        .get_receipts_for_block_from_index(&block_hash, 0, Some(fetch_count))
        .await?;
    // Return 500 on receipt count mismatch — this indicates data corruption
    // (missing receipts for a block that exists).
    if receipts.len() != fetch_count {
        ensure_receipts_retained(storage, block_number).await?;
        return Err(RpcErr::Internal(format!(
            "Expected {} receipts, got {}",
            fetch_count,
            receipts.len()
        )));
    }
    let Some(tx) = tx else {
        return Ok(None);
    };
    let Some(receipt) = receipts.pop() else {
        return Ok(None);
    };
    let previous_cumulative_gas_used = receipts
        .last()
        .map_or(0, |previous| previous.cumulative_gas_used);
    let first_log_index = receipts
        .iter()
        .map(|previous| previous.logs.len() as u64)
        .sum();
    let gas_used = receipt.cumulative_gas_used - previous_cumulative_gas_used;
    let tx_hash = tx_hash.unwrap_or_else(|| tx.hash(&NativeCrypto));
    let tx_info = RpcReceiptTxInfo::from_transaction_with_hash(
        tx,
        tx_hash,
        index,
        gas_used,
        blob_base_fee,
        base_fee_per_gas,
    )?;
    Ok(Some(RpcReceipt::new(
        receipt,
        tx_info,
        block_info,
        first_log_index,
        block_timestamp,
    )))
}

pub async fn get_all_block_receipts(
    header: BlockHeader,
    storage: &Store,
) -> Result<Vec<Receipt>, RpcErr> {
    // Check if this is the genesis block
    if header.parent_hash.is_zero() {
        return Ok(Vec::new());
    }
    let block_hash = header.hash();
    let receipts = storage.get_receipts_for_block(&block_hash).await?;
    // `get_receipts_for_block` returns a bare Vec, so a block whose receipts are
    // absent is indistinguishable from a block that genuinely has none. Returning
    // the empty list would be a wrong answer rather than a reported failure, so
    // check it against the block's own transaction count. This mirrors the
    // mismatch check the by-index receipt path already performs.
    let expected = match storage.get_block_body_by_hash(block_hash).await? {
        Some(body) => body.transactions.len(),
        // No body means the block's history is not retained; without it there is
        // nothing to validate the receipt count against.
        None => {
            ensure_history_retained(storage, header.number).await?;
            return Err(RpcErr::Internal(format!(
                "Body unavailable for block {block_hash:#x}, cannot serve its receipts"
            )));
        }
    };
    if receipts.len() != expected {
        ensure_receipts_retained(storage, header.number).await?;
        return Err(RpcErr::Internal(format!(
            "Expected {expected} receipts for block {block_hash:#x}, got {}",
            receipts.len()
        )));
    }
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_utils::setup_store;
    use ethrex_common::{
        Address, Bytes, H256, U256,
        types::{EIP1559Transaction, Log, Transaction, TxKind, TxType},
    };
    use ethrex_crypto::{Crypto, NativeCrypto};

    fn signed_tx(secret: &secp256k1::SecretKey, nonce: u64) -> Transaction {
        let mut tx = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(2_000_000_000u64),
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0xaa)),
            value: U256::one(),
            ..Default::default()
        };
        let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
            .signing_payload()
            .unwrap()
            .unwrap();
        let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, secret)
            .serialize_compact();
        tx.signature_r = U256::from_big_endian(&signature[..32]);
        tx.signature_s = U256::from_big_endian(&signature[32..]);
        tx.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
        Transaction::EIP1559Transaction(tx)
    }

    /// Stores a block of `tx_count` signed transactions whose receipts carry
    /// `index % 3` logs each and differing gas, and returns its header and body.
    async fn store_block(store: &Store, tx_count: u64) -> (BlockHeader, BlockBody) {
        let secret = secp256k1::SecretKey::from_byte_array(&[0x11; 32]).unwrap();
        let transactions = (0..tx_count).map(|i| signed_tx(&secret, i)).collect();
        let mut cumulative_gas_used = 0;
        let receipts = (0..tx_count)
            .map(|i| {
                let logs = (0..i % 3)
                    .map(|j| Log {
                        address: Address::repeat_byte(j as u8),
                        topics: vec![H256::repeat_byte(i as u8)],
                        data: Bytes::from(vec![j as u8; 32]),
                    })
                    .collect();
                cumulative_gas_used += 21_000 + i * 100;
                Receipt::new(TxType::EIP1559, i % 4 != 0, cumulative_gas_used, logs)
            })
            .collect();
        let header = BlockHeader {
            parent_hash: H256::repeat_byte(1),
            number: 1,
            base_fee_per_gas: Some(1_000_000_000),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            timestamp: 1000,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let body = BlockBody {
            transactions,
            ommers: vec![],
            withdrawals: None,
        };
        let block = Block::new(header.clone(), body.clone());
        let hash = block.hash();
        store.add_block(block).await.unwrap();
        store.add_receipts(hash, receipts).await.unwrap();
        (header, body)
    }

    #[tokio::test]
    async fn single_receipt_matches_the_block_receipts() {
        let store = setup_store().await;
        let tx_count = 10;
        let (header, body) = store_block(&store, tx_count).await;
        let all = get_all_block_rpc_receipts(header.clone(), body.clone(), &store)
            .await
            .unwrap();
        assert_eq!(all.len(), tx_count as usize);
        for (index, expected) in all.iter().enumerate() {
            let single = get_block_rpc_receipt(header.clone(), body.clone(), &store, index as u64)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(&single).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "receipt {index}"
            );
        }
    }

    #[tokio::test]
    async fn single_receipt_beyond_the_block_is_an_error() {
        let store = setup_store().await;
        let (header, body) = store_block(&store, 3).await;
        assert!(
            get_block_rpc_receipt(header, body, &store, 3)
                .await
                .is_err()
        );
    }

    /// The blob base fee of a block can be past 64 bits, and past 256. A receipt reports it in
    /// full, with the blob gas used, for a transaction with blobs, an EIP-4844 or an EIP-8141
    /// one. It does not need it for the others, which every block can have.
    #[tokio::test]
    async fn blob_gas_is_only_in_the_receipts_of_transactions_with_blobs() {
        use ethrex_common::types::{EIP4844Transaction, FrameTransaction};
        let store = setup_store().await;
        let secret = secp256k1::SecretKey::from_byte_array(&[0x11; 32]).unwrap();
        let plain = signed_tx(&secret, 0);
        let blob = Transaction::EIP4844Transaction(EIP4844Transaction {
            max_fee_per_gas: U256::from(2_000_000_000u64),
            max_fee_per_blob_gas: U256::MAX,
            blob_versioned_hashes: vec![H256::zero(); 2],
            signature_r: U256::one(),
            signature_s: U256::one(),
            ..Default::default()
        });
        let frame = |blobs| {
            Transaction::FrameTransaction(FrameTransaction {
                sender: Address::repeat_byte(0x81),
                max_fee_per_gas: 2_000_000_000,
                max_fee_per_blob_gas: U256::MAX,
                blob_versioned_hashes: vec![H256::zero(); blobs],
                ..Default::default()
            })
        };
        // Each transaction, and the blob gas it uses.
        let without_blobs = [(plain, None), (frame(0), None)];
        let with_blobs = [(blob, Some("0x40000")), (frame(3), Some("0x60000"))];
        for (number, excess_blob_gas) in [(1, 0), (2, 300_000_000), (3, u64::MAX)] {
            let header = BlockHeader {
                parent_hash: H256::repeat_byte(1),
                number,
                base_fee_per_gas: Some(1_000_000_000),
                excess_blob_gas: Some(excess_blob_gas),
                blob_gas_used: Some(0),
                timestamp: 1000,
                gas_limit: 30_000_000,
                ..Default::default()
            };
            let fee = blob_base_fee(&header, store.chain_config_ref());
            assert_eq!(fee.is_none(), number == 3);
            assert_eq!(fee.is_some_and(|fee| fee > u64::MAX.into()), number == 2);
            for has_blobs in [false, true] {
                let mut block_txs = without_blobs.to_vec();
                if has_blobs {
                    block_txs.extend(with_blobs.clone());
                }
                let (transactions, blob_gas): (Vec<_>, Vec<_>) = block_txs.into_iter().unzip();
                let receipts: Vec<_> = (1..)
                    .zip(&transactions)
                    .map(|(count, tx)| Receipt::new(tx.tx_type(), true, 21_000 * count, vec![]))
                    .collect();
                let body = BlockBody {
                    transactions,
                    ommers: vec![],
                    withdrawals: None,
                };
                let header = BlockHeader {
                    extra_data: vec![u8::from(has_blobs)].into(),
                    ..header.clone()
                };
                let hash = header.hash();
                let block = Block::new(header.clone(), body.clone());
                store.add_block(block).await.unwrap();
                store.add_receipts(hash, receipts).await.unwrap();

                let whole_block =
                    get_all_block_rpc_receipts(header.clone(), body.clone(), &store).await;
                let serialized = block_receipts_json(&store, hash);
                if has_blobs && fee.is_none() {
                    assert!(whole_block.is_err() && serialized.is_err());
                } else {
                    let whole_block = serde_json::to_value(whole_block.unwrap()).unwrap();
                    let BlockReceiptsRead::Built(serialized) = serialized.unwrap() else {
                        panic!("the block's receipts are stored");
                    };
                    let serialized: Value = serde_json::from_slice(&serialized.all()).unwrap();
                    assert_eq!(serialized, whole_block);
                    let fee = fee.map(|fee| format!("{fee:#x}"));
                    for (receipt, blob_gas) in whole_block.as_array().unwrap().iter().zip(&blob_gas)
                    {
                        let field = |name| receipt.get(name).and_then(Value::as_str);
                        assert_eq!(field("blobGasUsed"), *blob_gas);
                        assert_eq!(field("blobGasPrice"), blob_gas.and(fee.as_deref()));
                    }
                }
                for (index, blob_gas) in (0..).zip(&blob_gas) {
                    let receipt =
                        get_block_rpc_receipt(header.clone(), body.clone(), &store, index).await;
                    if blob_gas.is_some() && fee.is_none() {
                        assert!(receipt.is_err());
                        continue;
                    }
                    let tx_info = receipt.unwrap().unwrap().tx_info;
                    let used = tx_info.blob_gas_used.map(|used| format!("{used:#x}"));
                    assert_eq!(used.as_deref(), *blob_gas);
                    assert_eq!(tx_info.blob_gas_price, blob_gas.and(fee));
                }
            }
        }
    }

    async fn dispatch(
        context: &RpcApiContext,
        method: &str,
        params: serde_json::Value,
    ) -> Result<Value, RpcErr> {
        let request: crate::utils::RpcRequest = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap();
        crate::rpc::map_http_requests(&request, context.clone()).await
    }

    fn block_history_reads(number: &str, hash: &str) -> Vec<(&'static str, serde_json::Value)> {
        use serde_json::json;
        vec![
            ("eth_getBlockByNumber", json!([number, false])),
            ("eth_getBlockByNumber", json!([number, true])),
            ("eth_getBlockByHash", json!([hash, true])),
            ("eth_getBlockTransactionCountByNumber", json!([number])),
            ("eth_getBlockTransactionCountByHash", json!([hash])),
            ("eth_getUncleCountByBlockNumber", json!([number])),
            ("eth_getUncleCountByBlockHash", json!([hash])),
            (
                "eth_getTransactionByBlockNumberAndIndex",
                json!([number, "0x0"]),
            ),
            (
                "eth_getTransactionByBlockHashAndIndex",
                json!([hash, "0x0"]),
            ),
            (
                "eth_getRawTransactionByBlockNumberAndIndex",
                json!([number, "0x0"]),
            ),
            (
                "eth_getRawTransactionByBlockHashAndIndex",
                json!([hash, "0x0"]),
            ),
            ("eth_getBlockReceipts", json!([number])),
            ("eth_getBlockReceipts", json!([hash])),
            ("debug_getRawBlock", json!([number])),
            ("debug_getRawReceipts", json!([number])),
            (
                "eth_getLogs",
                json!([{"fromBlock": number, "toBlock": number}]),
            ),
            ("eth_getLogs", json!([{"blockHash": hash}])),
            ("eth_feeHistory", json!(["0x1", number, [50.0]])),
        ]
    }

    /// Block 1 is header-only (or body without receipts if `body_of_block_one`), block 2 full.
    async fn store_with_history_from_block_two(
        store: &Store,
        body_of_block_one: bool,
    ) -> (BlockHash, Block, Receipt) {
        let secret = secp256k1::SecretKey::from_byte_array(&[0x11; 32]).unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let block_one = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let block_one_hash = block_one.hash();
        if body_of_block_one {
            let body = BlockBody {
                transactions: vec![signed_tx(&secret, 0)],
                ommers: vec![],
                withdrawals: None,
            };
            store.add_block(Block::new(block_one, body)).await.unwrap();
        } else {
            store.add_block_headers(vec![block_one]).await.unwrap();
        }

        let log = Log {
            address: Address::repeat_byte(0xaa),
            topics: vec![H256::repeat_byte(1)],
            data: Bytes::new(),
        };
        let block_two = BlockHeader {
            parent_hash: block_one_hash,
            number: 2,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };
        let body = BlockBody {
            transactions: vec![signed_tx(&secret, 1)],
            ommers: vec![],
            withdrawals: None,
        };
        let block_two = Block::new(block_two, body);
        let block_two_hash = block_two.hash();
        let receipt = Receipt::new(TxType::EIP1559, true, 21_000, vec![log]);
        store.add_block(block_two.clone()).await.unwrap();
        store
            .add_receipts(block_two_hash, vec![receipt.clone()])
            .await
            .unwrap();
        store
            .forkchoice_update(vec![(1, block_one_hash)], 2, block_two_hash, None, None)
            .await
            .unwrap();
        store.update_earliest_block_number(2).await.unwrap();
        (block_one_hash, block_two, receipt)
    }

    #[tokio::test]
    async fn reads_of_a_block_without_its_body_are_pruned_history() {
        use serde_json::json;
        let store = setup_store().await;
        let (block_one, block_two, receipt) =
            store_with_history_from_block_two(&store, false).await;
        let context = crate::test_utils::context_without_p2p(store);

        for (method, params) in block_history_reads("0x1", &format!("{block_one:#x}")) {
            let result = dispatch(&context, method, params.clone()).await;
            assert!(
                matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                "{method} {params} gave {result:?}"
            );
        }

        let other_address = format!("{:#x}", Address::repeat_byte(0xbb));
        for bloom_excluded in [
            json!([{"fromBlock": "0x1", "toBlock": "0x1", "address": other_address}]),
            json!([{"fromBlock": "0x1", "toBlock": "0x2", "address": other_address}]),
            json!([{"blockHash": format!("{block_one:#x}"), "address": other_address}]),
        ] {
            let result = dispatch(&context, "eth_getLogs", bloom_excluded.clone()).await;
            assert!(
                matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                "{bloom_excluded} gave {result:?}"
            );
        }

        let fee_history = dispatch(&context, "eth_feeHistory", json!(["0x2", "0x2", []]))
            .await
            .unwrap();
        assert_eq!(fee_history["oldestBlock"], "0x1");
        assert_eq!(fee_history["gasUsedRatio"], json!([0.0, 0.0]));
        let with_rewards = dispatch(&context, "eth_feeHistory", json!(["0x2", "0x2", [50.0]]))
            .await
            .unwrap();
        assert_eq!(with_rewards["oldestBlock"], "0x2");
        assert_eq!(with_rewards["gasUsedRatio"], json!([0.0]));
        assert_eq!(with_rewards["reward"], json!([["0x1"]]));
        let below_earliest = dispatch(&context, "eth_feeHistory", json!(["0x1", "0x1", []]))
            .await
            .unwrap();
        assert_eq!(below_earliest["oldestBlock"], "0x1");
        assert_eq!(below_earliest["gasUsedRatio"], json!([0.0]));
        assert_eq!(below_earliest["baseFeePerGas"].as_array().unwrap().len(), 2);

        let hash = json!(format!("{:#x}", block_two.hash()));
        let tx = &block_two.body.transactions[0];
        let tx_hash = json!(format!("{:#x}", tx.hash(&NativeCrypto)));
        let log_address = json!(format!("{:#x}", Address::repeat_byte(0xaa)));
        let raw_tx = json!(format!("0x{}", hex::encode(tx.encode_canonical_to_vec())));
        let raw_block = json!(format!("0x{}", hex::encode(block_two.encode_to_vec())));
        let raw_receipts = json!([format!(
            "0x{}",
            hex::encode(receipt.encode_inner_with_bloom(&NativeCrypto))
        )]);
        for (method, params) in block_history_reads("0x2", &format!("{:#x}", block_two.hash())) {
            let result = dispatch(&context, method, params.clone()).await;
            let value = result.unwrap_or_else(|err| panic!("{method} {params} gave {err:?}"));
            let answered = match method {
                "eth_getBlockByNumber" | "eth_getBlockByHash" => {
                    let first_tx = &value["transactions"][0];
                    value["hash"] == hash && (*first_tx == tx_hash || first_tx["hash"] == tx_hash)
                }
                "eth_getBlockTransactionCountByNumber" | "eth_getBlockTransactionCountByHash" => {
                    value == "0x1"
                }
                "eth_getUncleCountByBlockNumber" | "eth_getUncleCountByBlockHash" => value == "0x0",
                "eth_getTransactionByBlockNumberAndIndex"
                | "eth_getTransactionByBlockHashAndIndex" => {
                    value["hash"] == tx_hash && value["blockHash"] == hash
                }
                "eth_getRawTransactionByBlockNumberAndIndex"
                | "eth_getRawTransactionByBlockHashAndIndex" => value == raw_tx,
                "eth_getBlockReceipts" => {
                    value[0]["transactionHash"] == tx_hash
                        && value[0]["logs"][0]["address"] == log_address
                }
                "debug_getRawBlock" => value == raw_block,
                "debug_getRawReceipts" => value == raw_receipts,
                "eth_getLogs" => {
                    value[0]["transactionHash"] == tx_hash
                        && value[0]["blockHash"] == hash
                        && value[0]["address"] == log_address
                }
                "eth_feeHistory" => {
                    value["oldestBlock"] == "0x2" && value["reward"] == json!([["0x1"]])
                }
                _ => unreachable!("{method}"),
            };
            assert!(answered, "{method} {params} gave {value}");
        }
    }

    #[tokio::test]
    async fn reads_of_an_unknown_block_are_unchanged() {
        let store = setup_store().await;
        store_with_history_from_block_two(&store, false).await;
        let context = crate::test_utils::context_without_p2p(store);
        let unknown_hash = format!("{:#x}", H256::repeat_byte(0xbd));

        for (method, params) in block_history_reads("0x10", &unknown_hash) {
            let result = dispatch(&context, method, params.clone()).await;
            match method {
                "eth_getLogs" => assert!(
                    matches!(
                        result,
                        Err(RpcErr::InvalidParams(_) | RpcErr::ServerError(_))
                    ),
                    "{method} {params} gave {result:?}"
                ),
                "eth_feeHistory" => assert!(result.is_ok(), "{method} {params} gave {result:?}"),
                _ => assert_eq!(result.unwrap(), Value::Null, "{method} {params}"),
            }
        }
    }

    /// Once every mounted segment above the genesis one is pruned, the blocks they held SHALL read
    /// as pruned and not as unknown, and so SHALL those that shared the genesis block's own.
    #[tokio::test]
    async fn blocks_pruned_from_mounted_history_are_pruned_history() {
        use ethrex_rlp::encode::RLPEncode;
        use ethrex_storage::{
            history_file::{HistoryComponent, HistoryFileWriter},
            history_router::{
                HISTORY_GENERATION_SCHEMA_VERSION, HistoryGenerationManifest,
                MountedHistorySegmentDescriptor, objects_dir, publish_history_generation,
            },
        };

        let store = setup_store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let mut headers = vec![genesis.clone()];
        for number in 1..=5 {
            headers.push(BlockHeader {
                parent_hash: headers.last().unwrap().hash(),
                number,
                gas_limit: 30_000_000,
                base_fee_per_gas: Some(1_000_000_000),
                ..Default::default()
            });
        }
        let body = BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: None,
        };
        // Blocks 0 to 3 are in history files, two to a file; 4 and 5 are in the database.
        store
            .add_block_headers(headers[1..4].to_vec())
            .await
            .unwrap();
        for header in &headers[4..] {
            let block = Block::new(header.clone(), body.clone());
            store.add_block(block).await.unwrap();
        }
        let canonical = headers[1..5].iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, 5, headers[5].hash(), None, None)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(objects_dir(dir.path())).unwrap();
        let segment = |first: usize| {
            let last = first + 1;
            let write = |name: &str, component, payload: Vec<u8>| {
                let object = format!("{first}.{name}");
                let path = objects_dir(dir.path()).join(&object);
                let mut writer =
                    HistoryFileWriter::create(&path, component, 1, genesis.hash(), 64, 1).unwrap();
                for header in &headers[first..=last] {
                    writer
                        .push_block(header.number, header.hash(), payload.clone())
                        .unwrap();
                }
                writer.finish().unwrap();
                object
            };
            MountedHistorySegmentDescriptor {
                id: format!("blocks-{first}-{last}"),
                first_block: headers[first].number,
                last_block: headers[last].number,
                parent_hash: headers[first].parent_hash,
                first_hash: headers[first].hash(),
                last_hash: headers[last].hash(),
                bodies_object: write("bodies", HistoryComponent::Bodies, body.encode_to_vec()),
                bodies_sha256: String::new(),
                receipts_object: write("receipts", HistoryComponent::Receipts, vec![]),
                receipts_sha256: String::new(),
                bals_object: None,
                bals_sha256: None,
            }
        };
        let manifest = HistoryGenerationManifest {
            schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
            generation: 1,
            chain_id: 1,
            genesis_hash: genesis.hash(),
            first_block: 0,
            last_block: 3,
            body_floor: 0,
            receipt_floor: 0,
            tx_index_floor: None,
            verified_through: 3,
            genesis_segment: None,
            segments: vec![segment(0), segment(2)],
            locator_dir: None,
        };
        let router = publish_history_generation(dir.path(), &manifest, false).unwrap();
        store.set_mounted_history(Some(router)).unwrap();
        store
            .publish_mounted_history_bounds(0, 0, None, 3, 1)
            .await
            .unwrap();
        let context = crate::test_utils::context_without_p2p(store.clone());
        let read = async |method: &str, number: u64| {
            let params = match method {
                "eth_getBlockByNumber" => serde_json::json!([format!("{number:#x}"), true]),
                _ => serde_json::json!([format!("{number:#x}")]),
            };
            dispatch(&context, method, params).await
        };
        let methods = ["eth_getBlockByNumber", "eth_getBlockReceipts"];
        for method in methods {
            for number in 0..=5 {
                let result = read(method, number).await.unwrap();
                assert!(!result.is_null(), "{method} {number} before pruning");
            }
        }

        store
            .prune_mounted_history(dir.path(), 4, false)
            .await
            .unwrap()
            .expect("mounted history");

        for method in methods {
            for number in 0..=5 {
                let result = read(method, number).await;
                if (1..4).contains(&number) {
                    assert!(
                        matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                        "{method} {number} gave {result:?}"
                    );
                } else {
                    assert!(!result.unwrap().is_null(), "{method} {number}");
                }
            }
        }
    }

    /// Earliest 1 is the snap pivot: its body is stored, its receipts are not.
    #[tokio::test]
    async fn missing_receipts_are_pruned_history_up_to_the_earliest_block() {
        let store = setup_store().await;
        let (block_one, _, _) = store_with_history_from_block_two(&store, true).await;
        let tx_hash =
            store.get_block_body(1).await.unwrap().unwrap().transactions[0].hash(&NativeCrypto);
        let context = crate::test_utils::context_without_p2p(store.clone());
        let receipt_reads = [
            (
                "eth_getTransactionReceipt",
                serde_json::json!([format!("{tx_hash:#x}")]),
            ),
            ("eth_getBlockReceipts", serde_json::json!(["0x1"])),
            ("debug_getRawReceipts", serde_json::json!(["0x1"])),
            (
                "eth_getLogs",
                serde_json::json!([{"fromBlock": "0x1", "toBlock": "0x1"}]),
            ),
            (
                "eth_getLogs",
                serde_json::json!([{"blockHash": format!("{block_one:#x}")}]),
            ),
            ("eth_feeHistory", serde_json::json!(["0x1", "0x1", [50.0]])),
        ];

        for earliest in [2, 1] {
            store.update_earliest_block_number(earliest).await.unwrap();
            for (method, params) in receipt_reads.clone() {
                let result = dispatch(&context, method, params.clone()).await;
                assert!(
                    matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                    "earliest {earliest}: {method} {params} gave {result:?}"
                );
            }
            // Rewards of a longer range start at the first block with receipts.
            let rewards = dispatch(
                &context,
                "eth_feeHistory",
                serde_json::json!(["0x2", "0x2", [50.0]]),
            )
            .await
            .unwrap();
            assert_eq!(rewards["oldestBlock"], "0x2", "earliest {earliest}");
            assert_eq!(rewards["reward"], serde_json::json!([["0x1"]]));
        }
        let Err(RpcErr::PrunedHistoryUnavailable(message)) =
            dispatch(&context, "eth_getBlockReceipts", serde_json::json!(["0x1"])).await
        else {
            unreachable!()
        };
        assert!(
            message.ends_with("receipts are available from block 2"),
            "{message}"
        );

        store.update_earliest_block_number(0).await.unwrap();
        for (method, params) in receipt_reads {
            let result = dispatch(&context, method, params.clone()).await;
            assert!(
                matches!(result, Err(RpcErr::Internal(_))),
                "{method} {params} gave {result:?}"
            );
        }
    }

    /// The result a public endpoint sends for `method`, serialized.
    async fn raw(
        context: &RpcApiContext,
        method: &str,
        params: serde_json::Value,
    ) -> Result<Bytes, RpcErr> {
        let request: crate::utils::RpcRequest = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap();
        match crate::rpc::dispatch_public_request(&request, context).await? {
            RpcOutput::Raw(raw) => Ok(raw),
            RpcOutput::Value(value) => panic!("{method} answered with a tree: {value}"),
        }
    }

    /// Stores a block of `tx_count` transactions, makes it the head and returns it.
    async fn canonical_block(store: &Store, tx_count: u64) -> Block {
        let (header, body) = store_block(store, tx_count).await;
        let block = Block::new(header, body);
        store
            .forkchoice_update(vec![], 1, block.hash(), None, None)
            .await
            .unwrap();
        block
    }

    /// A block large enough for the build pool SHALL be served byte for byte as building
    /// it gives, by hash and by number, with and without full transactions, and its
    /// receipts as building them gives; without full transactions it SHALL be built without
    /// handing anything to the build pool, with them on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_blocks_serialize_as_built_and_hashes_skip_the_build_pool() {
        use crate::cache::{PARALLEL_BUILD_MIN_TXS, pool_dispatches};
        use serde_json::json;
        let store = setup_store().await;
        let block = canonical_block(&store, 2 * PARALLEL_BUILD_MIN_TXS as u64).await;
        let hash = block.hash();
        let hash_param = format!("{hash:#x}");
        let context = crate::test_utils::context_without_p2p(store.clone());

        for hydrated in [false, true] {
            let expected = serde_json::to_vec(
                &RpcBlock::build(block.header.clone(), block.body.clone(), hash, hydrated).unwrap(),
            )
            .unwrap();
            let before = pool_dispatches();
            let built =
                serialize_block(block.header.clone(), block.body.clone(), hash, hydrated).unwrap();
            assert_eq!(built, expected, "hydrated: {hydrated}");
            assert_eq!(
                pool_dispatches() - before,
                usize::from(hydrated),
                "hydrated: {hydrated}"
            );
            let by_hash = raw(
                &context,
                "eth_getBlockByHash",
                json!([hash_param, hydrated]),
            );
            assert_eq!(by_hash.await.unwrap(), expected, "by hash, {hydrated}");
            let by_number = raw(&context, "eth_getBlockByNumber", json!(["0x1", hydrated]));
            assert_eq!(by_number.await.unwrap(), expected, "by number, {hydrated}");
        }

        let all = get_all_block_rpc_receipts(block.header.clone(), block.body.clone(), &store)
            .await
            .unwrap();
        let expected = serde_json::to_vec(&all).unwrap();
        for params in [json!(["0x1"]), json!([hash_param])] {
            let receipts = raw(&context, "eth_getBlockReceipts", params.clone());
            assert_eq!(receipts.await.unwrap(), expected, "{params}");
        }
    }

    /// A build or scan whose request is dropped while its blocking work runs SHALL keep its
    /// permit until that work ends, so dropped requests cannot run more work at once than
    /// the permits allow.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_builds_and_scans_keep_their_permits_until_their_work_ends() {
        use std::time::{Duration, Instant};
        let store = setup_store().await;
        let context = crate::test_utils::context_without_p2p(store);
        for scan in [false, true] {
            let available = || {
                if scan {
                    context.result_cache.available_scan_permits()
                } else {
                    context.result_cache.available_build_permits()
                }
            };
            let before = available();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let request = tokio::spawn({
                let context = (*context).clone();
                async move {
                    let work = move || {
                        entered_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                        Ok(())
                    };
                    if scan {
                        run_scan(&context, false, work).await
                    } else {
                        run_build(&context, false, work).await
                    }
                }
            });
            tokio::task::spawn_blocking(move || entered_rx.recv())
                .await
                .unwrap()
                .unwrap();
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
            assert_eq!(
                available(),
                before - 1,
                "scan {scan}: the work keeps its permit"
            );

            release_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while available() != before {
                assert!(
                    Instant::now() < deadline,
                    "scan {scan}: the permit comes back"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    /// Block and receipt reads SHALL be answered while scans over many blocks hold every
    /// scan permit, and a log scan SHALL wait for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_reads_never_wait_for_scan_permits() {
        use serde_json::json;
        use std::time::Duration;
        let store = setup_store().await;
        let block = canonical_block(&store, 3).await;
        let hash_param = format!("{:#x}", block.hash());
        let context = crate::test_utils::context_without_p2p(store);
        let scans = context.result_cache.take_all_scan_permits();

        let reads = [
            ("eth_getBlockByHash", json!([hash_param, false])),
            ("eth_getBlockByHash", json!([hash_param, true])),
            ("eth_getBlockByNumber", json!(["0x1", true])),
            ("eth_getBlockReceipts", json!([hash_param])),
        ];
        for (method, params) in reads {
            let read = raw(&context, method, params.clone());
            let answered = tokio::time::timeout(Duration::from_secs(10), read)
                .await
                .unwrap_or_else(|_| panic!("{method} {params} waited for a scan permit"))
                .unwrap();
            assert_ne!(&answered[..], b"null", "{method} {params}");
        }
        let logs = raw(
            &context,
            "eth_getLogs",
            json!([{"fromBlock": "0x0", "toBlock": "0x1"}]),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), logs)
                .await
                .is_err(),
            "a log scan ran without a scan permit"
        );
        drop(scans);
        let logs = raw(
            &context,
            "eth_getLogs",
            json!([{"fromBlock": "0x0", "toBlock": "0x1"}]),
        );
        tokio::time::timeout(Duration::from_secs(10), logs)
            .await
            .expect("a log scan waited with scan permits free")
            .unwrap();
    }

    /// Blocks and receipts served from the result cache SHALL be byte for byte what
    /// serializing them uncached gives, and each transaction receipt cut out of a block's
    /// cached receipts SHALL be byte for byte the one built for that transaction alone.
    #[tokio::test]
    async fn cached_results_match_uncached_byte_for_byte() {
        use serde_json::json;
        let store = setup_store().await;
        let block = canonical_block(&store, 12).await;
        let hash = block.hash();
        let hash_param = format!("{hash:#x}");
        let context = crate::test_utils::context_without_p2p(store.clone());

        for hydrated in [false, true] {
            let expected = serde_json::to_vec(
                &RpcBlock::build(block.header.clone(), block.body.clone(), hash, hydrated).unwrap(),
            )
            .unwrap();
            for _ in 0..2 {
                let by_number = raw(&context, "eth_getBlockByNumber", json!(["0x1", hydrated]));
                assert_eq!(by_number.await.unwrap(), expected, "by number, {hydrated}");
                let by_hash = raw(
                    &context,
                    "eth_getBlockByHash",
                    json!([hash_param, hydrated]),
                );
                assert_eq!(by_hash.await.unwrap(), expected, "by hash, {hydrated}");
            }
        }

        // Each receipt built alone, before the block's receipts are cached.
        let singles: Vec<Bytes> = {
            let mut singles = Vec::new();
            for tx in &block.body.transactions {
                let tx_hash = format!("{:#x}", tx.hash(&NativeCrypto));
                let single = raw(&context, "eth_getTransactionReceipt", json!([tx_hash]));
                singles.push(single.await.unwrap());
            }
            singles
        };
        assert!(context.result_cache.cached_receipts(&hash).is_none());

        let all = get_all_block_rpc_receipts(block.header.clone(), block.body.clone(), &store)
            .await
            .unwrap();
        let expected = serde_json::to_vec(&all).unwrap();
        for _ in 0..2 {
            let receipts = raw(&context, "eth_getBlockReceipts", json!(["0x1"]));
            assert_eq!(receipts.await.unwrap(), expected);
        }
        let cached = context.result_cache.cached_receipts(&hash).unwrap();
        for (index, (tx, single)) in block.body.transactions.iter().zip(&singles).enumerate() {
            assert_eq!(*single, serde_json::to_vec(&all[index]).unwrap(), "{index}");
            assert_eq!(cached.receipt(index).unwrap(), *single, "{index}");
            let tx_hash = format!("{:#x}", tx.hash(&NativeCrypto));
            let sliced = raw(&context, "eth_getTransactionReceipt", json!([tx_hash]));
            assert_eq!(sliced.await.unwrap(), *single, "{index}");
        }
        // Unknown blocks and transactions are null, and not kept.
        let unknown = format!("{:#x}", H256::repeat_byte(0xee));
        for (method, params) in [
            ("eth_getBlockByNumber", json!(["0x7", true])),
            ("eth_getBlockByHash", json!([unknown, false])),
            ("eth_getBlockReceipts", json!(["0x7"])),
            ("eth_getTransactionReceipt", json!([unknown])),
        ] {
            assert_eq!(
                raw(&context, method, params).await.unwrap(),
                "null",
                "{method}"
            );
        }
    }

    /// After a reorg a block number SHALL resolve to the new canonical block, while each
    /// block hash keeps answering with its own block and receipts, cached or not.
    #[tokio::test]
    async fn a_reorg_never_serves_the_replaced_block() {
        use serde_json::json;
        let store = setup_store().await;
        let first = canonical_block(&store, 3).await;
        let context = crate::test_utils::context_without_p2p(store.clone());
        let first_block = raw(&context, "eth_getBlockByNumber", json!(["0x1", false]));
        let first_block = first_block.await.unwrap();
        let first_receipts = raw(&context, "eth_getBlockReceipts", json!(["0x1"]))
            .await
            .unwrap();

        // A fresh hash cell: the header it copies has its hash cached.
        let sibling = BlockHeader {
            timestamp: first.header.timestamp + 1,
            hash: Default::default(),
            ..first.header.clone()
        };
        let sibling = Block::new(sibling, first.body.clone());
        let sibling_hash = sibling.hash();
        assert_ne!(sibling_hash, first.hash());
        let receipts = store.get_receipts_for_block(&first.hash()).await.unwrap();
        store.add_block(sibling.clone()).await.unwrap();
        store.add_receipts(sibling_hash, receipts).await.unwrap();
        store
            .forkchoice_update(vec![], 1, sibling_hash, None, None)
            .await
            .unwrap();

        let expected = serde_json::to_vec(
            &RpcBlock::build(
                sibling.header.clone(),
                sibling.body.clone(),
                sibling_hash,
                false,
            )
            .unwrap(),
        )
        .unwrap();
        let by_number = raw(&context, "eth_getBlockByNumber", json!(["0x1", false]));
        assert_eq!(by_number.await.unwrap(), expected);
        let receipts = raw(&context, "eth_getBlockReceipts", json!(["0x1"]))
            .await
            .unwrap();
        assert_ne!(receipts, first_receipts);
        assert!(
            serde_json::from_slice::<Value>(&receipts).unwrap()[0]["blockHash"]
                == json!(format!("{sibling_hash:#x}"))
        );
        let replaced = raw(
            &context,
            "eth_getBlockByHash",
            json!([format!("{:#x}", first.hash()), false]),
        );
        assert_eq!(replaced.await.unwrap(), first_block);

        // Receipts by hash: the replaced block's are its own, never the canonical block's at
        // its height, from the cache, built afresh, or through the tree-building path.
        let by_hash = |hash: BlockHash| json!([format!("{hash:#x}")]);
        let replaced_receipts = raw(&context, "eth_getBlockReceipts", by_hash(first.hash()));
        assert_eq!(replaced_receipts.await.unwrap(), first_receipts);
        let fresh = crate::test_utils::context_without_p2p(store.clone());
        let replaced_receipts = raw(&fresh, "eth_getBlockReceipts", by_hash(first.hash()));
        assert_eq!(replaced_receipts.await.unwrap(), first_receipts);
        let canonical_receipts = raw(&fresh, "eth_getBlockReceipts", by_hash(sibling_hash));
        assert_eq!(canonical_receipts.await.unwrap(), receipts);
        for (hash, expected) in [(first.hash(), &first_receipts), (sibling_hash, &receipts)] {
            let request: crate::utils::RpcRequest = serde_json::from_value(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_getBlockReceipts",
                "params": by_hash(hash),
            }))
            .unwrap();
            let typed = crate::rpc::map_eth_requests(&request, fresh.clone()).await;
            assert_eq!(
                typed.unwrap(),
                serde_json::from_slice::<Value>(expected).unwrap()
            );
        }
    }

    /// Every history read of a block without its body, of one without its receipts, of a
    /// full block and of an unknown one SHALL be answered on the public endpoints as the
    /// `Value` path answers it, pruned history and `null`s included, wherever the earliest
    /// block with history is.
    #[tokio::test]
    async fn public_history_reads_match_the_value_path() {
        for body_of_block_one in [false, true] {
            let store = setup_store().await;
            let (block_one, block_two, _) =
                store_with_history_from_block_two(&store, body_of_block_one).await;
            let context = crate::test_utils::context_without_p2p(store.clone());
            for earliest in [2, 1, 0] {
                store.update_earliest_block_number(earliest).await.unwrap();
                for (number, hash) in [
                    ("0x1", block_one),
                    ("0x2", block_two.hash()),
                    ("0x10", H256::repeat_byte(0xbd)),
                ] {
                    for (method, params) in block_history_reads(number, &format!("{hash:#x}")) {
                        let request: crate::utils::RpcRequest =
                            serde_json::from_value(serde_json::json!({
                                "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
                            }))
                            .unwrap();
                        let direct = crate::rpc::dispatch_public_request(&request, &context).await;
                        let value = dispatch(&context, method, params.clone()).await;
                        let label = format!(
                            "body {body_of_block_one} earliest {earliest}: {method} {params}"
                        );
                        match (direct, value) {
                            (Ok(RpcOutput::Raw(raw)), Ok(value)) => assert_eq!(
                                serde_json::from_slice::<Value>(&raw).unwrap(),
                                value,
                                "{label}"
                            ),
                            (Ok(RpcOutput::Value(direct)), Ok(value)) => {
                                assert_eq!(direct, value, "{label}")
                            }
                            (Err(direct), Err(value)) => {
                                assert_eq!(format!("{direct:?}"), format!("{value:?}"), "{label}")
                            }
                            (direct, value) => panic!("{label}: {direct:?} vs {value:?}"),
                        }
                    }
                }
            }
        }
    }

    /// A fee history with rewards over a block whose body is not stored, at or above the
    /// earliest block with history, SHALL fail as it always did on either path, and one
    /// without rewards SHALL not need the body.
    #[tokio::test]
    async fn fee_history_rewards_over_a_missing_body_fail() {
        use serde_json::json;
        let store = setup_store().await;
        store_with_history_from_block_two(&store, false).await;
        store.update_earliest_block_number(1).await.unwrap();
        let context = crate::test_utils::context_without_p2p(store);
        let params = json!(["0x2", "0x2", [50.0]]);
        for result in [
            dispatch(&context, "eth_feeHistory", params.clone())
                .await
                .map(|_| ()),
            raw(&context, "eth_feeHistory", params).await.map(|_| ()),
        ] {
            assert!(
                matches!(&result, Err(RpcErr::Internal(message)) if message == "Could not get body for block 1"),
                "{result:?}"
            );
        }
        let without_rewards = raw(&context, "eth_feeHistory", json!(["0x2", "0x2", []]))
            .await
            .unwrap();
        let without_rewards: Value = serde_json::from_slice(&without_rewards).unwrap();
        assert_eq!(without_rewards["oldestBlock"], "0x1");
        assert_eq!(without_rewards["gasUsedRatio"], json!([0.0, 0.0]));
    }

    /// The public endpoints SHALL report pruned history and missing receipts as the other
    /// paths do, and keep nothing for them.
    #[tokio::test]
    async fn raw_reads_report_pruned_history() {
        use serde_json::json;
        let store = setup_store().await;
        let (block_one, _, _) = store_with_history_from_block_two(&store, false).await;
        let context = crate::test_utils::context_without_p2p(store);
        for (method, params) in [
            ("eth_getBlockByNumber", json!(["0x1", false])),
            ("eth_getBlockByNumber", json!(["0x1", true])),
            (
                "eth_getBlockByHash",
                json!([format!("{block_one:#x}"), true]),
            ),
            ("eth_getBlockReceipts", json!(["0x1"])),
            ("eth_getBlockReceipts", json!([format!("{block_one:#x}")])),
        ] {
            let result = raw(&context, method, params.clone()).await;
            assert!(
                matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                "{method} {params} gave {result:?}"
            );
        }
        assert!(context.result_cache.cached_receipts(&block_one).is_none());

        let store = setup_store().await;
        let (block_one, _, _) = store_with_history_from_block_two(&store, true).await;
        let tx_hash =
            store.get_block_body(1).await.unwrap().unwrap().transactions[0].hash(&NativeCrypto);
        let context = crate::test_utils::context_without_p2p(store.clone());
        for earliest in [2, 1, 0] {
            store.update_earliest_block_number(earliest).await.unwrap();
            for (method, params) in [
                ("eth_getBlockReceipts", json!(["0x1"])),
                ("eth_getBlockReceipts", json!([format!("{block_one:#x}")])),
                (
                    "eth_getTransactionReceipt",
                    json!([format!("{tx_hash:#x}")]),
                ),
            ] {
                let result = raw(&context, method, params.clone()).await;
                let expected = if earliest == 0 {
                    matches!(result, Err(RpcErr::Internal(_)))
                } else {
                    matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_)))
                };
                assert!(
                    expected,
                    "earliest {earliest}: {method} {params} gave {result:?}"
                );
            }
        }
        assert!(context.result_cache.cached_receipts(&block_one).is_none());
    }

    /// A transaction's receipt asked for alone SHALL be kept with its location and answered
    /// from them again, without reading the location index, the block or its receipts;
    /// once a reorg takes the block off the canonical chain the kept location SHALL never be
    /// served: the receipt and the transaction are answered from the new canonical block,
    /// or `null` when no canonical block holds them, and the location is forgotten.
    #[tokio::test]
    async fn a_kept_transaction_location_is_never_served_after_a_reorg() {
        use crate::eth::transaction::resolve_tx_location_cached;
        use ethrex_storage::api::tables::{BODIES, TRANSACTION_LOCATIONS};
        use serde_json::json;

        let store = setup_store().await;
        let first = canonical_block(&store, 3).await;
        let context = crate::test_utils::context_without_p2p(store.clone());
        let tx_hashes: Vec<H256> = first
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        let param = |hash: &H256| json!([format!("{hash:#x}")]);

        let mut receipts = Vec::new();
        let mut transactions = Vec::new();
        for (index, tx_hash) in tx_hashes.iter().enumerate() {
            receipts.push(
                raw(&context, "eth_getTransactionReceipt", param(tx_hash))
                    .await
                    .unwrap(),
            );
            transactions.push(
                raw(&context, "eth_getTransactionByHash", param(tx_hash))
                    .await
                    .unwrap(),
            );
            assert_eq!(
                context.result_cache.cached_tx_location(tx_hash),
                Some((1, first.hash(), index as u64))
            );
        }
        assert_eq!(context.result_cache.kept_tx_receipts(), tx_hashes.len());
        assert!(
            context
                .result_cache
                .cached_receipts(&first.hash())
                .is_none()
        );

        // Served from memory: neither the location index nor the body is read again.
        for tx_hash in &tx_hashes {
            store
                .delete(TRANSACTION_LOCATIONS, tx_hash.as_bytes().to_vec())
                .unwrap();
        }
        store.delete(BODIES, first.hash().encode_to_vec()).unwrap();
        for (index, tx_hash) in tx_hashes.iter().enumerate() {
            let receipt = raw(&context, "eth_getTransactionReceipt", param(tx_hash));
            assert_eq!(receipt.await.unwrap(), receipts[index], "{index}");
            let transaction = raw(&context, "eth_getTransactionByHash", param(tx_hash));
            assert_eq!(transaction.await.unwrap(), transactions[index], "{index}");
        }
        assert!(
            context
                .result_cache
                .cached_receipts(&first.hash())
                .is_none()
        );
        store
            .add_block_body(first.hash(), first.body.clone())
            .await
            .unwrap();
        store
            .add_transaction_locations(
                tx_hashes
                    .iter()
                    .enumerate()
                    .map(|(index, tx_hash)| (*tx_hash, 1, first.hash(), index as u64))
                    .collect(),
            )
            .await
            .unwrap();

        // A sibling holding the same transactions becomes canonical at the same height.
        let sibling = Block::new(
            BlockHeader {
                timestamp: first.header.timestamp + 1,
                hash: Default::default(),
                ..first.header.clone()
            },
            first.body.clone(),
        );
        let sibling_hash = sibling.hash();
        let block_receipts = store.get_receipts_for_block(&first.hash()).await.unwrap();
        store.add_block(sibling.clone()).await.unwrap();
        store
            .add_receipts(sibling_hash, block_receipts)
            .await
            .unwrap();
        store
            .forkchoice_update(vec![], 1, sibling_hash, None, None)
            .await
            .unwrap();
        for (index, tx_hash) in tx_hashes.iter().enumerate() {
            let receipt = raw(&context, "eth_getTransactionReceipt", param(tx_hash))
                .await
                .unwrap();
            let receipt: Value = serde_json::from_slice(&receipt).unwrap();
            assert_eq!(receipt["blockHash"], json!(format!("{sibling_hash:#x}")));
            let transaction = raw(&context, "eth_getTransactionByHash", param(tx_hash))
                .await
                .unwrap();
            let transaction: Value = serde_json::from_slice(&transaction).unwrap();
            assert_eq!(
                transaction["blockHash"],
                json!(format!("{sibling_hash:#x}"))
            );
            assert_eq!(
                context.result_cache.cached_tx_location(tx_hash),
                Some((1, sibling_hash, index as u64))
            );
        }

        // An empty sibling becomes canonical: no canonical block holds the transactions.
        let empty = Block::new(
            BlockHeader {
                timestamp: first.header.timestamp + 2,
                hash: Default::default(),
                ..first.header.clone()
            },
            BlockBody::default(),
        );
        let empty_hash = empty.hash();
        store.add_block(empty).await.unwrap();
        store
            .forkchoice_update(vec![], 1, empty_hash, None, None)
            .await
            .unwrap();
        for tx_hash in &tx_hashes {
            for method in ["eth_getTransactionReceipt", "eth_getTransactionByHash"] {
                assert_eq!(
                    raw(&context, method, param(tx_hash)).await.unwrap(),
                    "null",
                    "{method}"
                );
            }
            assert!(context.result_cache.cached_tx_location(tx_hash).is_none());
            assert!(
                resolve_tx_location_cached(&store, &context.result_cache, *tx_hash)
                    .unwrap()
                    .is_none()
            );
        }
    }
}
