use ethrex_common::types::ForkId;
use ethrex_storage::{Store, error::StoreError};

use crate::rlpx::{error::PeerConnectionError, eth::status::StatusMessage, p2p::Capability};

pub fn validate_status<ST: StatusMessage>(
    msg_data: ST,
    storage: &Store,
    eth_capability: &Capability,
) -> Result<(), PeerConnectionError> {
    //Check networkID
    let chain_config = storage.get_chain_config();
    if msg_data.get_network_id() != chain_config.chain_id {
        return Err(PeerConnectionError::HandshakeError(
            "Network Id does not match".to_string(),
        ));
    }
    //Check Protocol Version
    if msg_data.get_eth_version() != eth_capability.version {
        return Err(PeerConnectionError::HandshakeError(
            "Eth protocol version does not match".to_string(),
        ));
    }
    //Check Genesis
    let genesis_header = storage
        .get_block_header(0)?
        .ok_or(PeerConnectionError::NotFound("Genesis Block".to_string()))?;
    let genesis_hash = genesis_header.hash();
    if msg_data.get_genesis() != genesis_hash {
        return Err(PeerConnectionError::HandshakeError(
            "Genesis does not match".to_string(),
        ));
    }
    // Check ForkID
    if !is_fork_id_valid(storage, &msg_data.get_fork_id())? {
        return Err(PeerConnectionError::HandshakeError(
            "Invalid Fork Id".to_string(),
        ));
    }
    // Check the block range advertised by eth/69+, as BlockRangeUpdate does
    if let Some(block_range) = msg_data.get_block_range() {
        block_range
            .validate()
            .map_err(|_| PeerConnectionError::HandshakeError("Invalid block range".to_string()))?;
    }
    Ok(())
}

/// Validates the fork id from a remote node is valid.
pub fn is_fork_id_valid(storage: &Store, remote_fork_id: &ForkId) -> Result<bool, StoreError> {
    let chain_config = storage.get_chain_config();
    let genesis_header = storage
        .get_block_header(0)?
        .ok_or(StoreError::Custom("Latest block not in DB".to_string()))?;
    let latest_block_number = storage.get_latest_block_number()?;
    let latest_block_header = storage
        .get_block_header(latest_block_number)?
        .ok_or(StoreError::Custom("Latest block not in DB".to_string()))?;
    let local_fork_id = ForkId::new(
        chain_config,
        genesis_header.clone(),
        latest_block_header.timestamp,
        latest_block_number,
    );
    Ok(local_fork_id.is_valid(
        remote_fork_id.clone(),
        latest_block_number,
        latest_block_header.timestamp,
        chain_config,
        genesis_header,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::eth::status::{StatusMessage68, StatusMessage69, StatusMessage70};
    use ethrex_common::{H256, types::Genesis};
    use ethrex_storage::EngineType;

    async fn store() -> Store {
        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store
            .add_initial_state(Genesis::default())
            .await
            .expect("load genesis");
        store
    }

    fn assert_rejected(result: Result<(), PeerConnectionError>) {
        assert!(
            matches!(result, Err(PeerConnectionError::HandshakeError(_))),
            "expected a handshake error, got {result:?}"
        );
    }

    #[tokio::test]
    async fn eth69_status_with_valid_range_passes() {
        let store = store().await;
        let status = StatusMessage69::new(&store).await.expect("status");
        validate_status(status, &store, &Capability::eth(69)).expect("valid status");
    }

    #[tokio::test]
    async fn eth69_status_with_earliest_above_latest_is_rejected() {
        let store = store().await;
        let mut status = StatusMessage69::new(&store).await.expect("status");
        status.0.earliest_block = status.0.latest_block + 1;
        assert_rejected(validate_status(status, &store, &Capability::eth(69)));
    }

    #[tokio::test]
    async fn eth69_status_with_zero_latest_hash_is_rejected() {
        let store = store().await;
        let mut status = StatusMessage69::new(&store).await.expect("status");
        status.0.latest_block_hash = H256::zero();
        assert_rejected(validate_status(status, &store, &Capability::eth(69)));
    }

    #[tokio::test]
    async fn eth70_status_with_earliest_above_latest_is_rejected() {
        let store = store().await;
        let mut status = StatusMessage70::new(&store).await.expect("status");
        status.earliest_block = status.latest_block + 1;
        assert_rejected(validate_status(status, &store, &Capability::eth(70)));
    }

    #[tokio::test]
    async fn eth68_status_has_no_range_to_check() {
        let store = store().await;
        let status = StatusMessage68::new(&store).expect("status");
        validate_status(status, &store, &Capability::eth(68)).expect("valid status");
    }
}
