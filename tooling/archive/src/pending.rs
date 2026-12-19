//! A deep reorg staged by `on_before_commit` and applied once the main database commits it.
//!
//! Encoded as `t (8) || d (8) || varint(layer count)`, then per layer
//! `block_number (8) || varint(len) || journal entry`, where the journal entry is the
//! main store's own reverse-diff codec ([`JournalEntry`]).

use ethrex_common::types::BlockNumber;
use ethrex_storage::{archive::ArchiveCommitLayer, error::StoreError, journal::JournalEntry};

use crate::keys::{decode_varint, encode_varint};

/// A deep reorg that replaces the archived blocks `t..=d` with `layers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReorg {
    pub t: BlockNumber,
    pub d: BlockNumber,
    pub layers: Vec<ArchiveCommitLayer>,
}

impl PendingReorg {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.t.to_be_bytes());
        out.extend_from_slice(&self.d.to_be_bytes());
        encode_varint(&mut out, self.layers.len() as u64);
        for layer in &self.layers {
            let entry = JournalEntry {
                block_hash: layer.block_hash,
                parent_state_root: layer.parent_state_root,
                account_trie_diff: layer.account_trie_diff.clone(),
                storage_trie_diff: layer.storage_trie_diff.clone(),
                account_flat_diff: layer.account_flat_diff.clone(),
                storage_flat_diff: layer.storage_flat_diff.clone(),
            }
            .encode();
            out.extend_from_slice(&layer.block_number.to_be_bytes());
            encode_varint(&mut out, entry.len() as u64);
            out.extend_from_slice(&entry);
        }
        out
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, StoreError> {
        let malformed = || StoreError::Custom("staged archive reorg is malformed".to_string());
        let take_u64 = |bytes: &mut &[u8]| -> Result<u64, StoreError> {
            let (head, rest) = bytes.split_first_chunk::<8>().ok_or_else(malformed)?;
            *bytes = rest;
            Ok(u64::from_be_bytes(*head))
        };
        let t = take_u64(&mut bytes)?;
        let d = take_u64(&mut bytes)?;
        let count = decode_varint(&mut bytes)?;
        let mut layers = Vec::new();
        for _ in 0..count {
            let block_number = take_u64(&mut bytes)?;
            let len = usize::try_from(decode_varint(&mut bytes)?).map_err(|_| malformed())?;
            if len > bytes.len() {
                return Err(malformed());
            }
            let (entry, rest) = bytes.split_at(len);
            bytes = rest;
            let entry = JournalEntry::decode(entry)
                .map_err(|error| StoreError::Custom(format!("staged archive reorg: {error}")))?;
            layers.push(ArchiveCommitLayer {
                block_number,
                block_hash: entry.block_hash,
                parent_state_root: entry.parent_state_root,
                account_trie_diff: entry.account_trie_diff,
                storage_trie_diff: entry.storage_trie_diff,
                account_flat_diff: entry.account_flat_diff,
                storage_flat_diff: entry.storage_flat_diff,
            });
        }
        if !bytes.is_empty() {
            return Err(malformed());
        }
        Ok(Self { t, d, layers })
    }

    /// The last block the reorg commits: the disk edge once the main database has it.
    pub fn top(&self) -> Option<&ArchiveCommitLayer> {
        self.layers.last()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::H256;

    #[test]
    fn pending_reorg_round_trips() {
        let pending = PendingReorg {
            t: 3,
            d: 9,
            layers: vec![ArchiveCommitLayer {
                block_number: 4,
                block_hash: H256::repeat_byte(4),
                parent_state_root: H256::repeat_byte(3),
                account_trie_diff: vec![(vec![1, 2], Some(vec![3]))],
                storage_trie_diff: vec![],
                account_flat_diff: vec![(vec![5; 65], None)],
                storage_flat_diff: vec![(vec![6; 131], Some(vec![7, 8]))],
            }],
        };
        assert_eq!(
            PendingReorg::decode(&pending.encode()).ok(),
            Some(pending.clone())
        );
        let mut truncated = pending.encode();
        truncated.pop();
        assert!(PendingReorg::decode(&truncated).is_err());
    }
}
