pub use super::eth68::status::StatusMessage68;
pub use super::eth69::status::StatusMessage69;
pub use super::eth70::status::StatusMessage70;
pub use super::eth71::status::StatusMessage71;
use crate::rlpx::{
    error::PeerConnectionError,
    utils::{snappy_compress, snappy_decompress},
};
use bytes::BufMut;
use ethrex_common::types::{BlockHash, ForkId};
use ethrex_rlp::{
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use ethrex_storage::Store;

pub trait StatusMessage {
    fn get_network_id(&self) -> u64;

    fn get_eth_version(&self) -> u8;

    fn get_fork_id(&self) -> ForkId;

    fn get_genesis(&self) -> BlockHash;
}

/// Checks the range of blocks that a peer announces in an eth/69+ status, by the rule of the
/// later `BlockRangeUpdate` messages. A peer whose range fails it is disconnected.
pub(super) fn check_block_range(
    earliest_block: u64,
    latest_block: u64,
    latest_block_hash: &BlockHash,
) -> Result<(), RLPDecodeError> {
    if earliest_block > latest_block || latest_block_hash.is_zero() {
        return Err(RLPDecodeError::Custom(format!(
            "invalid block range in status: earliest {earliest_block}, latest {latest_block} {latest_block_hash:#x}"
        )));
    }
    Ok(())
}

/// Finishes decoding a status from eth/69 on. A later version may append fields to its list, so
/// the ones left in it are ignored, but nothing may follow the list.
pub(super) fn finish_status(decoder: Decoder<'_>) -> Result<(), RLPDecodeError> {
    if !decoder.finish_unchecked().is_empty() {
        return Err(RLPDecodeError::MalformedData);
    }
    Ok(())
}

/// The earliest block to announce in a status whose latest block is `latest_block`.
///
/// This is the earliest block that the node can serve. Advertising 0 unconditionally claims
/// history from genesis, which is already untrue on any snap-synced node (earliest is the
/// pivot) and becomes materially wrong once history pruning lands: peers select us for
/// ranges we cannot answer. The stored value can be past the latest block, and peers
/// disconnect on such a range.
pub(super) async fn announced_earliest_block(
    storage: &Store,
    latest_block: u64,
) -> Result<u64, PeerConnectionError> {
    Ok(storage.get_earliest_block_number().await?.min(latest_block))
}

/// Shared status data for eth/69+ protocols (eth/69, eth/70, eth/71, ...).
/// The wire format is identical; only the version field differs.
#[derive(Debug, Clone)]
pub struct StatusDataPost68 {
    pub eth_version: u8,
    pub network_id: u64,
    pub genesis: BlockHash,
    pub fork_id: ForkId,
    pub earliest_block: u64,
    pub latest_block: u64,
    pub latest_block_hash: BlockHash,
}

impl StatusDataPost68 {
    pub async fn new(eth_version: u8, storage: &Store) -> Result<Self, PeerConnectionError> {
        let chain_config = storage.get_chain_config();
        let network_id = chain_config.chain_id;

        let genesis_header = storage
            .get_block_header(0)?
            .ok_or(PeerConnectionError::NotFound("Genesis Block".to_string()))?;
        let latest_block = storage.get_latest_block_number()?;
        let block_header =
            storage
                .get_block_header(latest_block)?
                .ok_or(PeerConnectionError::NotFound(format!(
                    "Block {latest_block}"
                )))?;

        let earliest_block = announced_earliest_block(storage, latest_block).await?;

        let genesis = genesis_header.hash();
        let latest_block_hash = block_header.hash();
        let fork_id = ForkId::new(
            chain_config,
            genesis_header,
            block_header.timestamp,
            latest_block,
        );

        Ok(Self {
            eth_version,
            network_id,
            genesis,
            fork_id,
            earliest_block,
            latest_block,
            latest_block_hash,
        })
    }

    pub fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.eth_version)
            .encode_field(&self.network_id)
            .encode_field(&self.genesis)
            .encode_field(&self.fork_id)
            .encode_field(&self.earliest_block)
            .encode_field(&self.latest_block)
            .encode_field(&self.latest_block_hash)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    #[allow(clippy::as_conversions)]
    pub fn decode(msg_data: &[u8], expected_version: u8) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (eth_version, decoder): (u32, _) = decoder.decode_field("protocolVersion")?;

        if eth_version != expected_version as u32 {
            return Err(RLPDecodeError::IncompatibleProtocol(format!(
                "Received message is encoded in eth version {} when negotiated eth version was {}",
                eth_version, expected_version
            )));
        }

        let (network_id, decoder): (u64, _) = decoder.decode_field("networkId")?;
        let (genesis, decoder): (BlockHash, _) = decoder.decode_field("genesis")?;
        let (fork_id, decoder): (ForkId, _) = decoder.decode_field("forkId")?;
        let (earliest_block, decoder): (u64, _) = decoder.decode_field("earliestBlock")?;
        let (latest_block, decoder): (u64, _) = decoder.decode_field("latestBlock")?;
        let (latest_block_hash, decoder): (BlockHash, _) = decoder.decode_field("latestHash")?;
        finish_status(decoder)?;
        check_block_range(earliest_block, latest_block, &latest_block_hash)?;

        Ok(Self {
            eth_version: eth_version as u8,
            network_id,
            genesis,
            fork_id,
            earliest_block,
            latest_block,
            latest_block_hash,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::{
        eth::{
            eth70::status::StatusMessage70, eth72::status::StatusMessage72,
            update::BlockRangeUpdate,
        },
        message::RLPxMessage,
    };
    use ethrex_common::types::BlockHeader;
    use ethrex_storage::EngineType;

    /// An in-memory store whose canonical chain ends at block `latest`, and whose earliest
    /// retained block has been moved to `earliest`, which is the shape a snap-synced (and,
    /// later, a pruned) node presents.
    async fn store_with_range(earliest: u64, latest: u64) -> Store {
        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store
            .add_initial_state(ethrex_common::types::Genesis::default())
            .await
            .expect("load genesis");
        let mut headers = vec![
            store
                .get_block_header(0)
                .expect("read genesis")
                .expect("genesis"),
        ];
        for number in 1..=latest {
            headers.push(BlockHeader {
                number,
                parent_hash: headers.last().map(BlockHeader::hash).expect("parent"),
                ..Default::default()
            });
        }
        if let Some(head) = headers.last().filter(|head| head.number > 0) {
            let canonical = headers.iter().map(|h| (h.number, h.hash())).collect();
            store
                .add_block_headers(headers[1..].to_vec())
                .await
                .expect("store headers");
            store
                .forkchoice_update(canonical, head.number, head.hash(), None, None)
                .await
                .expect("canonical chain");
        }
        store
            .update_earliest_block_number(earliest)
            .await
            .expect("set earliest");
        store
    }

    /// The range each status version, and the block range update, announces for `store`:
    /// earliest, latest and latest hash.
    async fn announced_ranges(store: &Store) -> Vec<(u64, u64, BlockHash)> {
        let mut ranges = Vec::new();
        for eth_version in [69, 71, 72] {
            let status = StatusDataPost68::new(eth_version, store)
                .await
                .expect("status");
            ranges.push((
                status.earliest_block,
                status.latest_block,
                status.latest_block_hash,
            ));
        }
        let status = StatusMessage70::new(store).await.expect("status");
        ranges.push((
            status.earliest_block,
            status.latest_block,
            status.latest_block_hash,
        ));
        let update = BlockRangeUpdate::new(store)
            .await
            .expect("block range update");
        ranges.push((
            update.earliest_block,
            update.latest_block,
            update.latest_block_hash,
        ));
        ranges
    }

    /// Encodes and decodes a status with the given range, under every version that has one.
    fn decode_range(
        earliest_block: u64,
        latest_block: u64,
        latest_block_hash: BlockHash,
    ) -> Vec<Result<(), RLPDecodeError>> {
        let fork_id = ForkId {
            fork_hash: Default::default(),
            fork_next: 0,
        };
        let data = |eth_version| StatusDataPost68 {
            eth_version,
            network_id: 1,
            genesis: BlockHash::repeat_byte(1),
            fork_id: fork_id.clone(),
            earliest_block,
            latest_block,
            latest_block_hash,
        };
        let encoded = |encode: &dyn Fn(&mut Vec<u8>) -> Result<(), RLPEncodeError>| {
            let mut buf = vec![];
            encode(&mut buf).expect("encode");
            buf
        };
        let status70 = StatusMessage70 {
            eth_version: 70,
            network_id: 1,
            genesis: BlockHash::repeat_byte(1),
            fork_id: fork_id.clone(),
            earliest_block,
            latest_block,
            latest_block_hash,
        };
        vec![
            StatusDataPost68::decode(&encoded(&|buf| data(69).encode(buf)), 69).map(|_| ()),
            StatusMessage70::decode(&encoded(&|buf| status70.encode(buf))).map(|_| ()),
            StatusDataPost68::decode(&encoded(&|buf| data(71).encode(buf)), 71).map(|_| ()),
            StatusMessage72::decode(&encoded(&|buf| data(72).encode(buf))).map(|_| ()),
        ]
    }

    /// A range is the blocks from `earliest` to `latest`, and the hash of `latest`: it is
    /// valid when it is not empty and the hash names a block.
    #[test]
    fn a_status_with_an_invalid_block_range_is_rejected() {
        let hash = BlockHash::repeat_byte(0xaa);
        // A node at genesis, and one that keeps only its latest block.
        for (earliest, latest) in [(0, 0), (0, 7), (7, 7)] {
            let results = decode_range(earliest, latest, hash);
            assert!(results.iter().all(Result::is_ok), "{earliest} to {latest}");
        }
        for (earliest, latest, hash) in [
            (1, 0, hash),
            (8, 7, hash),
            (u64::MAX, 7, hash),
            (0, 0, BlockHash::zero()),
            (0, 7, BlockHash::zero()),
        ] {
            let results = decode_range(earliest, latest, hash);
            assert!(
                results.iter().all(Result::is_err),
                "{earliest} to {latest} {hash:#x}"
            );
        }
    }

    /// Fields after the known ones, inside the list of a status, are ignored under every version
    /// that has a block range. Bytes after that list are not part of the status.
    #[test]
    fn a_status_may_have_more_fields_but_nothing_after_its_list() {
        for eth_version in [69u8, 70, 71, 72] {
            let decode = |more_fields: &[u8], after: &[u8]| {
                let mut status = vec![];
                Encoder::new(&mut status)
                    .encode_field(&eth_version)
                    .encode_field(&1u64)
                    .encode_field(&BlockHash::repeat_byte(1))
                    .encode_field(&ForkId {
                        fork_hash: Default::default(),
                        fork_next: 0,
                    })
                    .encode_field(&0u64)
                    .encode_field(&7u64)
                    .encode_field(&BlockHash::repeat_byte(0xaa))
                    .encode_raw(more_fields)
                    .finish();
                status.extend_from_slice(after);
                let body = snappy_compress(status).expect("compress");
                match eth_version {
                    70 => StatusMessage70::decode(&body).map(|status| status.latest_block),
                    72 => StatusMessage72::decode(&body).map(|status| status.0.latest_block),
                    _ => StatusDataPost68::decode(&body, eth_version)
                        .map(|status| status.latest_block),
                }
            };
            // No field, a number, an empty string, and a number followed by a list.
            for more_fields in [&[][..], &[0x09], &[0x80], &[0x09, 0xc2, 0x01, 0x02]] {
                assert_eq!(decode(more_fields, &[]), Ok(7), "eth/{eth_version}");
                for after in [&[0x00][..], &[0x80], &[0xc0], &[0x09, 0x09]] {
                    assert_eq!(
                        decode(more_fields, after),
                        Err(RLPDecodeError::MalformedData),
                        "eth/{eth_version}: {after:02x?} after the list"
                    );
                }
            }
        }
    }

    /// Advertising 0 unconditionally tells peers we hold history from genesis. That
    /// is already false on a snap-synced node, and peers use the advertised range to
    /// decide what to ask us for.
    #[tokio::test]
    async fn status_advertises_the_real_earliest_block() {
        let store = store_with_range(3, 5).await;
        let latest_hash = store
            .get_block_header(5)
            .expect("read header")
            .expect("header")
            .hash();
        for range in announced_ranges(&store).await {
            assert_eq!(range, (3, 5, latest_hash));
        }
    }

    /// Peers disconnect when the earliest block is after the latest, so a store whose earliest
    /// block is ahead of its head announces the head alone, in a status and in a block range
    /// update.
    #[tokio::test]
    async fn status_never_advertises_an_earliest_block_after_the_latest() {
        for latest in [0, 5] {
            let store = store_with_range(12_345, latest).await;
            let ranges = announced_ranges(&store).await;
            assert_eq!(ranges.len(), 5);
            for (earliest_block, latest_block, latest_block_hash) in ranges {
                assert_eq!((earliest_block, latest_block), (latest, latest));
                let results = decode_range(earliest_block, latest_block, latest_block_hash);
                assert!(results.iter().all(Result::is_ok), "latest {latest}");
                let update = BlockRangeUpdate {
                    earliest_block,
                    latest_block,
                    latest_block_hash,
                };
                assert!(update.validate().is_ok(), "latest {latest}");
            }
        }
    }

    /// The ongoing half of the same advertisement: the handshake value goes stale as
    /// the barrier moves, so BlockRangeUpdate has to track it too. Only genesis is
    /// stored here, so the only earliest consistent with `validate`'s
    /// `earliest <= latest` invariant is 0 — this pins that the field is read from
    /// the store rather than hardcoded, without manufacturing an impossible range.
    #[tokio::test]
    async fn block_range_update_reads_earliest_from_the_store() {
        let store = store_with_range(0, 0).await;
        let update = BlockRangeUpdate::new(&store).await.expect("build update");
        assert_eq!(update.earliest_block, 0);
        update.validate().expect("a consistent range must validate");
    }

    /// Genesis-synced nodes must keep advertising 0, so the change is a no-op for them.
    #[tokio::test]
    async fn a_full_history_node_still_advertises_zero() {
        let store = store_with_range(0, 0).await;
        let status = StatusDataPost68::new(69, &store).await.expect("status");
        assert_eq!(status.earliest_block, 0);
    }
}
