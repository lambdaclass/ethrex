use ethrex_common::types::BlockHash;
use ethrex_common::types::block_execution_witness::RpcExecutionWitness;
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
        // rest of block validation, and it trusts the parent's state. A block this node
        // has not executed, a stored-but-unexecuted `ACCEPTED` stash or an executed side
        // block whose in-memory validation record a restart dropped, is first executed
        // with full validation, as `newPayload` would, on a parent that is itself
        // canonical or executed here; an invalid block is refused, and nothing of it is
        // persisted.
        if !context
            .storage
            .is_block_validated_async(block.header.number, block.hash(), block.header.state_root)
            .await?
        {
            let parent_validated = match context
                .storage
                .get_block_header_by_hash(block.header.parent_hash)?
            {
                Some(parent) => {
                    context
                        .storage
                        .is_block_validated_async(
                            parent.number,
                            block.header.parent_hash,
                            parent.state_root,
                        )
                        .await?
                }
                None => false,
            };
            if !parent_validated {
                return Err(RpcErr::Internal(
                    "Block was not executed by this node, and neither was its parent".to_string(),
                ));
            }
            let blockchain = context.blockchain.clone();
            let to_execute = block.clone();
            tokio::task::spawn_blocking(move || blockchain.add_block(to_execute))
                .await
                .map_err(|e| RpcErr::Internal(format!("Block execution task failed: {e}")))?
                .map_err(|e| RpcErr::Internal(format!("Block failed validation: {e}")))?;
        }

        let execution_witness = context
            .blockchain
            .generate_witness_for_blocks(&[block])
            .await
            .map_err(|e| RpcErr::Internal(format!("Failed to build execution witness {e}")))?;

        let rpc_execution_witness = RpcExecutionWitness::try_from(execution_witness)
            .map_err(|e| RpcErr::Internal(format!("Failed to create rpc execution witness {e}")))?;

        serde_json::to_value(rpc_execution_witness)
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }
}
