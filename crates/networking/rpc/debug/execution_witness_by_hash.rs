use ethrex_common::types::block_execution_witness::RpcExecutionWitness;
use ethrex_common::types::{Block, BlockHash, BlockHeader};
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{RpcApiContext, RpcErr, RpcHandler};

pub struct ExecutionWitnessByBlockHashRequest {
    pub block_hash: BlockHash,
}

impl RpcHandler for ExecutionWitnessByBlockHashRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams(format!(
                "Expected one param and {} were provided",
                params.len()
            )));
        }

        let block_hash: BlockHash = serde_json::from_str(params[0].get())
            .map_err(|e| RpcErr::BadParams(format!("Invalid block hash: {e}")))?;

        Ok(ExecutionWitnessByBlockHashRequest { block_hash })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!(
            "Requested execution witness for block hash: {:?}",
            self.block_hash
        );

        let block = context
            .storage
            .get_block_by_hash(self.block_hash)
            .await?
            .ok_or(RpcErr::Internal("Block not found".to_string()))?;

        // Check if we have a cached witness for this block
        if let Some(json_bytes) = context
            .storage
            .get_witness_json_bytes(block.header.number, block.hash())?
        {
            return serde_json::from_slice(&json_bytes)
                .map_err(|e| RpcErr::Internal(format!("Failed to parse cached witness: {e}")));
        }

        // Witness generation re-executes the block on its parent's state and stores the
        // result. It checks the computed state root against the header, but none of the
        // rest of block validation, and it trusts the parent's state. So a block this node
        // has no record of executing (a stored-but-unexecuted `ACCEPTED` stash, or an
        // executed side block whose in-memory validation record a restart dropped) is
        // first executed with full validation, as `newPayload` would, together with any
        // unrecorded ancestors back to one that is canonical or executed here. An invalid
        // block is refused, and nothing of it is persisted.
        //
        // Both store the block's state, which must not race a deep-reorg apply pass: it
        // swaps the layer cache, and a write landing across the swap would clobber the
        // overlay. So the work holds deep reorgs off (a pass in flight or waiting makes
        // this request fail, to be retried; a pass that starts meanwhile waits for it),
        // and runs on a task of its own that keeps the hold until the writes are done,
        // even if this request is dropped. The hold is not the reorg slot, so the Engine
        // API keeps validating and canonicalizing blocks while it lives.
        let task_context = context.clone();
        let execution_witness = tokio::spawn(async move {
            let blockchain = task_context.blockchain.clone();
            let Some(_deep_reorgs_held_off) = blockchain.try_hold_off_deep_reorgs() else {
                return Err(RpcErr::Internal(
                    "A reorg is being applied; retry the request".to_string(),
                ));
            };
            if !is_validated(&task_context, &block.header).await? {
                execute_from_a_validated_ancestor(&task_context, &block).await?;
            }
            blockchain
                .generate_witness_for_blocks(&[block])
                .await
                .map_err(|e| RpcErr::Internal(format!("Failed to build execution witness {e}")))
        })
        .await
        .map_err(|e| RpcErr::Internal(format!("Witness task failed: {e}")))??;

        let rpc_execution_witness = RpcExecutionWitness::try_from(execution_witness)
            .map_err(|e| RpcErr::Internal(format!("Failed to create rpc execution witness {e}")))?;

        serde_json::to_value(rpc_execution_witness)
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// How many unrecorded ancestors [`execute_from_a_validated_ancestor`] walks back through
/// before it gives up.
const MAX_UNRECORDED_ANCESTORS: usize = 128;

async fn is_validated(context: &RpcApiContext, header: &BlockHeader) -> Result<bool, RpcErr> {
    Ok(context
        .storage
        .is_block_validated_async(header.number, header.hash(), header.state_root)
        .await?)
}

/// Executes `block` with full validation (the `newPayload` pipeline, which also checks the
/// body against the header's commitments), after its unrecorded ancestors, oldest first,
/// starting on the nearest ancestor that is canonical or executed here. Blocks are loaded
/// one at a time.
async fn execute_from_a_validated_ancestor(
    context: &RpcApiContext,
    block: &Block,
) -> Result<(), RpcErr> {
    let mut unrecorded = Vec::new();
    let mut parent_hash = block.header.parent_hash;
    loop {
        let Some(parent) = context.storage.get_block_header_by_hash(parent_hash)? else {
            return Err(RpcErr::Internal(
                "Block was not executed by this node, and an ancestor is unknown".to_string(),
            ));
        };
        if is_validated(context, &parent).await? {
            break;
        }
        if unrecorded.len() == MAX_UNRECORDED_ANCESTORS {
            return Err(RpcErr::Internal(format!(
                "Block was not executed by this node, nor were its last {MAX_UNRECORDED_ANCESTORS} ancestors"
            )));
        }
        unrecorded.push(parent_hash);
        parent_hash = parent.parent_hash;
    }
    for hash in unrecorded.into_iter().rev() {
        let ancestor = context
            .storage
            .get_block_by_hash(hash)
            .await?
            .ok_or_else(|| RpcErr::Internal(format!("Body of ancestor {hash:#x} not found")))?;
        execute_validated(context, ancestor).await?;
    }
    execute_validated(context, block.clone()).await
}

async fn execute_validated(context: &RpcApiContext, block: Block) -> Result<(), RpcErr> {
    let blockchain = context.blockchain.clone();
    let hash = block.hash();
    tokio::task::spawn_blocking(move || blockchain.add_block_pipeline(block, None))
        .await
        .map_err(|e| RpcErr::Internal(format!("Block execution task failed: {e}")))?
        .map_err(|e| RpcErr::Internal(format!("Block {hash:#x} failed validation: {e}")))
}
