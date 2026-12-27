//! Headers of recent heights kept in memory, so the reads a forkchoice update makes of its
//! safe, finalized and commit-threshold blocks, and the RPC's reads of recent blocks, find
//! them without reading the database.
//!
//! What a hash's header is never changes: a reorg changes which hash is canonical at a
//! height, not the header stored under a hash, so a kept header is never stale. Only
//! headers the database holds are kept, put here once the write that stores them commits
//! or once read from the database. The one path that deletes a header, removing a block,
//! forgets it here.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};

use ethrex_common::types::{BlockHash, BlockHeader, BlockNumber};

/// Heights whose headers are kept: a height's header sits in slot `number` modulo this,
/// so the last this many heights stay until a header of a newer height, or of a sibling at
/// the same height, takes their slot.
pub(crate) const RECENT_HEADER_SLOTS: usize = 1024;

/// Slots of the table that finds a hash's height. More slots than kept heights, so two
/// kept hashes rarely share one.
const HEIGHT_HINT_SLOTS: usize = 4 * RECENT_HEADER_SLOTS;

/// A height slot holding no height.
const NO_HEIGHT: BlockNumber = BlockNumber::MAX;

/// See the module docs.
#[derive(Debug)]
pub(crate) struct RecentHeaders {
    /// The header kept for a height, in slot `number % RECENT_HEADER_SLOTS`.
    headers: Box<[RwLock<Option<Arc<BlockHeader>>>]>,
    /// The height last kept for a hash, in a slot chosen by the hash's low bytes, so a
    /// lookup by hash alone finds its height's slot. Another hash taking the same slot
    /// only makes the lookup miss.
    heights: Box<[AtomicU64]>,
}

impl Default for RecentHeaders {
    fn default() -> Self {
        Self {
            headers: (0..RECENT_HEADER_SLOTS)
                .map(|_| RwLock::new(None))
                .collect(),
            heights: (0..HEIGHT_HINT_SLOTS)
                .map(|_| AtomicU64::new(NO_HEIGHT))
                .collect(),
        }
    }
}

impl RecentHeaders {
    fn slot(&self, number: BlockNumber) -> &RwLock<Option<Arc<BlockHeader>>> {
        &self.headers[(number % RECENT_HEADER_SLOTS as u64) as usize]
    }

    fn height_hint(&self, hash: &BlockHash) -> &AtomicU64 {
        // Hashes are uniformly distributed, so their low bytes are too.
        &self.heights[(hash.to_low_u64_le() % HEIGHT_HINT_SLOTS as u64) as usize]
    }

    /// The header of `hash` at height `number`, if kept.
    pub(crate) fn get(&self, number: BlockNumber, hash: &BlockHash) -> Option<Arc<BlockHeader>> {
        let slot = self
            .slot(number)
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref()
            .filter(|header| header.number == number && header.hash() == *hash)
            .cloned()
    }

    /// The header of `hash`, if kept and its height still known from the hash.
    pub(crate) fn get_by_hash(&self, hash: &BlockHash) -> Option<Arc<BlockHeader>> {
        match self.height_hint(hash).load(Ordering::Relaxed) {
            NO_HEIGHT => None,
            number => self.get(number, hash),
        }
    }

    /// Keeps `header`, which the database holds, in place of whatever its height's slot
    /// held.
    pub(crate) fn insert(&self, header: Arc<BlockHeader>) {
        let (number, hash) = (header.number, header.hash());
        if number == NO_HEIGHT {
            return;
        }
        *self
            .slot(number)
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(header);
        self.height_hint(&hash).store(number, Ordering::Relaxed);
    }

    /// Forgets the header of `hash` at height `number`, after a write that deletes it.
    pub(crate) fn remove(&self, number: BlockNumber, hash: &BlockHash) {
        let mut slot = self
            .slot(number)
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|header| header.number == number && header.hash() == *hash)
        {
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn header(number: BlockNumber, salt: u8) -> Arc<BlockHeader> {
        Arc::new(BlockHeader {
            number,
            extra_data: Bytes::from(vec![salt]),
            ..Default::default()
        })
    }

    /// A kept header SHALL be found by its height and hash, and by its hash alone, and a
    /// lookup naming another height or hash SHALL miss.
    #[test]
    fn a_kept_header_is_found_by_height_and_hash() {
        let headers = RecentHeaders::default();
        let kept = header(7, 1);
        let hash = kept.hash();
        headers.insert(kept.clone());
        assert_eq!(headers.get(7, &hash), Some(kept.clone()));
        assert_eq!(headers.get_by_hash(&hash), Some(kept));
        assert_eq!(headers.get(8, &hash), None);
        assert_eq!(headers.get(7, &header(7, 2).hash()), None);
        assert_eq!(headers.get_by_hash(&header(7, 2).hash()), None);
    }

    /// The header of a height SHALL stay kept until a header of the same slot replaces
    /// it: the last [`RECENT_HEADER_SLOTS`] heights inserted in order are all found by
    /// height and hash, as a forkchoice update finds the block its commit threshold names.
    #[test]
    fn the_last_heights_inserted_stay_kept() {
        let headers = RecentHeaders::default();
        let inserted: Vec<_> = (0..3 * RECENT_HEADER_SLOTS as u64)
            .map(|number| header(number, 0))
            .collect();
        for kept in &inserted {
            headers.insert(kept.clone());
        }
        let (old, recent) = inserted.split_at(inserted.len() - RECENT_HEADER_SLOTS);
        for kept in recent {
            assert_eq!(headers.get(kept.number, &kept.hash()), Some(kept.clone()));
        }
        for gone in old {
            assert_eq!(headers.get(gone.number, &gone.hash()), None);
            assert_eq!(headers.get_by_hash(&gone.hash()), None);
        }
    }

    /// A sibling SHALL replace the header kept at its height, and removing a header SHALL
    /// forget it only if it is the one kept.
    #[test]
    fn siblings_replace_and_removal_forgets_only_the_named_header() {
        let headers = RecentHeaders::default();
        let (first, sibling) = (header(5, 1), header(5, 2));
        headers.insert(first.clone());
        headers.insert(sibling.clone());
        assert_eq!(headers.get(5, &first.hash()), None);
        assert_eq!(headers.get_by_hash(&sibling.hash()), Some(sibling.clone()));

        headers.remove(5, &first.hash());
        assert_eq!(headers.get(5, &sibling.hash()), Some(sibling.clone()));
        headers.remove(5, &sibling.hash());
        assert_eq!(headers.get(5, &sibling.hash()), None);
        assert_eq!(headers.get_by_hash(&sibling.hash()), None);
    }
}
