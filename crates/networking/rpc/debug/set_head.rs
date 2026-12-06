use ethrex_blockchain::fork_choice::apply_fork_choice_for_blockchain;
use ethrex_common::types::BlockNumber;
use serde_json::{Value, value::RawValue};

use crate::{RpcApiContext, RpcErr, RpcHandler};

/// `debug_setHead`: rewinds the canonical head to the given block number.
///
/// Testing/debugging utility, mirroring geth's `debug_setHead`. Combined with
/// `testing_buildBlockV1` it lets a test reposition the head and build a new
/// block on top of it.
pub struct SetHeadRequest {
    pub block_number: BlockNumber,
}

impl RpcHandler for SetHeadRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams(format!(
                "Expected 1 param and {} were provided",
                params.len()
            )));
        }
        // Accepts a hex string or a plain JSON number.
        let block_number = if let Ok(hex) = serde_json::from_str::<String>(params[0].get()) {
            let trimmed = hex.strip_prefix("0x").unwrap_or(&hex);
            BlockNumber::from_str_radix(trimmed, 16)
                .map_err(|err| RpcErr::BadParams(format!("invalid block number: {err}")))?
        } else {
            serde_json::from_str::<u64>(params[0].get())
                .map_err(|_| RpcErr::BadParams("invalid block number".to_owned()))?
        };
        Ok(Self { block_number })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let block_hash = context
            .storage
            .get_canonical_block_hash(self.block_number)
            .await?
            .ok_or_else(|| {
                RpcErr::ServerError(format!(
                    "block {} not found in canonical chain",
                    self.block_number
                ))
            })?;

        // Point head, safe and finalized at the target block, rewinding the
        // canonical chain to it.
        // apply_fork_choice refuses to rewind below the stored finalized block
        // number. Surface this as ServerError (-32000) so callers know they passed
        // an invalid target rather than interpreting it as a server bug (-32603).
        // `None`: use the finality-bounded default reorg cap (no operator override).
        apply_fork_choice_for_blockchain(
            &context.blockchain,
            block_hash,
            block_hash,
            block_hash,
            None,
        )
        .await
        .map_err(|err| RpcErr::ServerError(format!("cannot set head: {err}")))?;

        Ok(Value::Null)
    }
}
