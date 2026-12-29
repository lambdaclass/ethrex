//! Hashes of storage slots that many contracts use, such as those of slots 0, 1 and 2, or of the
//! same holder's balance in many tokens. More than a third of all slots on Mainnet repeat a hash
//! from elsewhere, mostly out of reach of a compression window. A snapshot has one table of the
//! common ones, and pages refer to it.
use super::pages;
use crate::CHUNK;
use anyhow::Result;
use ethrexdb::PAGE_SIZE;
use rayon::prelude::*;
use std::{
    fs::File,
    os::unix::fs::FileExt,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) type SlotHash = [u8; 32];

/// How often a hash has to occur. A lower limit makes objects a little smaller, but the client
/// holds the table in memory: 0.9 GB on Mainnet with 4, and 2.9 GB with 2.
const MIN_USES: usize = 4;
/// The first bits of a hash select a part of [`SlotIndex::hashes`].
const INDEX_BITS: u32 = 16;

fn head(hash: &SlotHash) -> u64 {
    u64::from_be_bytes(*hash.first_chunk().expect("8 of 32 bytes"))
}

/// The table while it is being made. Only the first eight bytes of each hash are known until a page
/// with the hash is packed.
pub(crate) struct SlotIndex {
    /// Sorted, with the place in the table.
    heads: Vec<(u64, u32)>,
    parts: Vec<usize>,
    table: Vec<OnceLock<SlotHash>>,
}

impl SlotIndex {
    pub(crate) fn empty() -> Self {
        Self::from_heads(Vec::new())
    }

    /// Read all pages of a state file and find the common hashes. Needs 8 bytes of memory per slot.
    pub(crate) fn build(state: &File) -> Result<Self> {
        let bytes = state.metadata()?.len();
        let count = AtomicU64::new(0);
        let parts = (0..bytes.div_ceil(CHUNK as u64))
            .into_par_iter()
            .map(|index| {
                let offset = index * CHUNK as u64;
                let mut chunk = vec![0; (bytes - offset).min(CHUNK as u64) as usize];
                state.read_exact_at(&mut chunk, offset)?;
                let mut heads = Vec::new();
                for page in chunk.as_chunks::<PAGE_SIZE>().0 {
                    pages::for_each_slot(page, |hash| heads.push(head(hash)));
                }
                count.fetch_add(heads.len() as u64, Ordering::Relaxed);
                Ok(heads)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut heads = Vec::with_capacity(count.load(Ordering::Relaxed) as usize);
        for part in parts {
            heads.extend(part);
        }
        Ok(Self::from_heads(heads))
    }

    fn from_heads(mut heads: Vec<u64>) -> Self {
        heads.par_sort_unstable();
        let mut common: Vec<(u64, usize)> = heads
            .par_chunk_by(|a, b| a == b)
            .filter(|run| run.len() >= MIN_USES && run.len() <= u32::MAX as usize)
            .map(|run| (run[0], run.len()))
            .collect();
        drop(heads);
        // Common hashes first, which makes the references compress better. The order depends on
        // nothing but the state, so that packing it again gives the same objects. The exception are
        // two hashes that start with the same eight bytes, where the first one packed gets the
        // place. In a state like Mainnet's that is not to be expected even once.
        common.par_sort_unstable_by_key(|(head, uses)| (std::cmp::Reverse(uses.ilog2()), *head));
        common.truncate(u32::MAX as usize);
        let table = common.iter().map(|_| OnceLock::new()).collect();
        let mut heads: Vec<_> = common
            .into_iter()
            .enumerate()
            .map(|(place, (head, _))| (head, place as u32))
            .collect();
        heads.par_sort_unstable();
        let parts = (0..=1u64 << INDEX_BITS)
            .map(|part| heads.partition_point(|(head, _)| head >> (64 - INDEX_BITS) < part))
            .collect();
        Self {
            heads,
            parts,
            table,
        }
    }

    /// The place of a hash in the table.
    pub(super) fn find(&self, hash: &SlotHash) -> Option<u32> {
        let head = head(hash);
        let part = (head >> (64 - INDEX_BITS)) as usize;
        let heads = &self.heads[self.parts[part]..self.parts[part + 1]];
        let found = heads.binary_search_by_key(&head, |(head, _)| *head).ok()?;
        let place = heads[found].1;
        // Another hash can start with the same eight bytes.
        (self.table[place as usize].get_or_init(|| *hash) == hash).then_some(place)
    }

    /// An entry that a packed page refers to.
    pub(super) fn get(&self, place: usize) -> Option<SlotHash> {
        self.table.get(place)?.get().copied()
    }

    /// The table, once every page is packed. Entries that no page needed are zero.
    pub(crate) fn into_table(self) -> Vec<u8> {
        self.table
            .into_iter()
            .flat_map(|hash| hash.into_inner().unwrap_or_default())
            .collect()
    }
}
