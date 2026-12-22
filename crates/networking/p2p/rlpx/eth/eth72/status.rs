use crate::rlpx::{
    error::PeerConnectionError,
    eth::{
        status::{StatusDataPost68, StatusMessage},
        update::BlockRangeUpdate,
    },
    message::RLPxMessage,
};
use bytes::BufMut;
use ethrex_common::types::{BlockHash, ForkId};
use ethrex_rlp::error::{RLPDecodeError, RLPEncodeError};
use ethrex_storage::Store;

#[derive(Debug, Clone)]
pub struct StatusMessage72(pub(crate) StatusDataPost68);

impl RLPxMessage for StatusMessage72 {
    const CODE: u8 = 0x00;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        self.0.encode(buf)
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        StatusDataPost68::decode(msg_data, 72).map(Self)
    }
}

impl StatusMessage72 {
    pub async fn new(storage: &Store) -> Result<Self, PeerConnectionError> {
        StatusDataPost68::new(72, storage).await.map(Self)
    }
}

impl StatusMessage for StatusMessage72 {
    fn get_network_id(&self) -> u64 {
        self.0.network_id
    }

    fn get_eth_version(&self) -> u8 {
        self.0.eth_version
    }

    fn get_fork_id(&self) -> ForkId {
        self.0.fork_id.clone()
    }

    fn get_genesis(&self) -> BlockHash {
        self.0.genesis
    }

    fn get_block_range(&self) -> Option<BlockRangeUpdate> {
        Some(self.0.block_range())
    }
}
