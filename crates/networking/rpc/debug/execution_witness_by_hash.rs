use ethrex_common::types::BlockHash;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    RpcApiContext, RpcErr, RpcHandler,
    debug::execution_witness::{block_witness_json, output_into_value},
    response::RpcOutput,
    rpc::RawRpcHandler,
};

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
        output_into_value(self.handle_raw(context).await?)
    }
}

impl RawRpcHandler for ExecutionWitnessByBlockHashRequest {
    /// A witness kept in memory is answered before any await; any other is read, waited for
    /// or built in a boxed future, which reads the block's header only to find the witness in
    /// the database.
    async fn handle_raw(&self, context: RpcApiContext) -> Result<RpcOutput, RpcErr> {
        if let Some(json) = context.storage.witness_cache().get(&self.block_hash) {
            return Ok(RpcOutput::Raw(json));
        }
        Box::pin(async move {
            debug!(
                "Requested execution witness for block hash: {:?}",
                self.block_hash
            );
            block_witness_json(&context, None, self.block_hash)
                .await
                .map(RpcOutput::Raw)
        })
        .await
    }
}
