//! # Canonical publications larger than one write batch
//!
//! Snap sync ends by making its whole chain canonical, one row per block since genesis. A chain
//! history write batch has a size limit, and a batch of that many rows takes gigabytes of memory
//! to build, so the rows go in bounded batches and only the last, small one moves the head.
//!
//! - Rows above the head are written first ([`stage`]). Nothing may take one for canonical:
//!   forkchoice updates exclude other canonical reads in this process, and startup, read-only
//!   mounts and reads of single rows are bounded by the head pointer. Rows at or below the head
//!   change what the chain is, so they stay in the final batch.
//! - Every such batch also writes a marker naming the heights staged so far. The final batch
//!   deletes it together with moving the head, so the marker exists exactly while rows above the
//!   head may be there without being canonical.
//! - Startup finds the marker after a crash and deletes those rows ([`discard`]) before anything
//!   else reads the chain, and so does a publication that fails while the process goes on. The
//!   rows go first and the marker last, so a crash on the way starts over.
//!
//! Batches reach the disk in order: a crash keeps a prefix of them, never a later one alone.
//!
//! A head that moves down by more rows than a batch holds uses the same marker the other way
//! around: the small batch moves the head and writes the marker, and the rows go afterwards.

use ethrex_common::types::{BlockHash, BlockNumber};
use ethrex_rlp::encode::RLPEncode;

use crate::{
    api::{
        StorageBackend, StorageReadView, StorageWriteBatch,
        tables::{CANONICAL_BLOCK_HASHES, CHAIN_DATA, MISC_VALUES},
    },
    error::StoreError,
    store::chain_data_key,
    utils::ChainDataIndex,
};

/// Rows one batch of a large write holds.
const BATCH_ROWS: usize = 100_000;
/// Bytes of keys and values after which a batch of a large write ends.
pub(crate) const BATCH_BYTES: usize = 64 * 1024 * 1024;

/// [`BATCH_ROWS`]. Tests use fewer unless `ETHREX_TEST_BATCH_ROWS` says how many.
pub(crate) fn batch_rows() -> usize {
    #[cfg(test)]
    {
        static ROWS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *ROWS.get_or_init(|| {
            std::env::var("ETHREX_TEST_BATCH_ROWS")
                .ok()
                .and_then(|rows| rows.parse().ok())
                .unwrap_or(5_000)
                .clamp(1, BATCH_ROWS)
        })
    }
    #[cfg(not(test))]
    BATCH_ROWS
}

/// Key of the marker in `MISC_VALUES`.
pub const CANONICAL_STAGING_KEY: &[u8] = b"canonical_staging_v1";

/// Heights that may hold rows which are not canonical, where they are above the head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StagingMarker {
    pub(crate) first: BlockNumber,
    pub(crate) last: BlockNumber,
}

impl StagingMarker {
    fn encode(self) -> [u8; 16] {
        let mut out = [0; 16];
        out[..8].copy_from_slice(&self.first.to_be_bytes());
        out[8..].copy_from_slice(&self.last.to_be_bytes());
        out
    }

    pub(crate) fn read(view: &dyn StorageReadView) -> Result<Option<Self>, StoreError> {
        let Some(bytes) = view.get(MISC_VALUES, CANONICAL_STAGING_KEY)? else {
            return Ok(None);
        };
        let bytes: [u8; 16] = bytes.as_slice().try_into().map_err(|_| {
            StoreError::Custom(format!(
                "canonical staging marker has {} bytes, expected 16",
                bytes.len()
            ))
        })?;
        let number = |half: &[u8]| {
            let mut buf = [0; 8];
            buf.copy_from_slice(half);
            BlockNumber::from_be_bytes(buf)
        };
        let marker = Self {
            first: number(&bytes[..8]),
            last: number(&bytes[8..]),
        };
        if marker.first > marker.last {
            return Err(StoreError::Custom(format!(
                "corrupt canonical staging marker: blocks {} to {}",
                marker.first, marker.last
            )));
        }
        Ok(Some(marker))
    }

    pub(crate) fn write(self, tx: &mut dyn StorageWriteBatch) -> Result<(), StoreError> {
        tx.put(MISC_VALUES, CANONICAL_STAGING_KEY, &self.encode())
    }
}

/// Blocks whose row makes [`stage`] fail.
#[cfg(test)]
pub(crate) static FAIL_AT: std::sync::Mutex<Vec<BlockHash>> = std::sync::Mutex::new(Vec::new());

/// Last heights of markers whose rows [`discard`] fails to delete.
#[cfg(test)]
pub(crate) static FAIL_DISCARD_TO: std::sync::Mutex<Vec<BlockNumber>> =
    std::sync::Mutex::new(Vec::new());

/// New heads whose update reports an error although its batch was written.
#[cfg(test)]
pub(crate) static FAIL_AFTER_COMMIT: std::sync::Mutex<Vec<BlockHash>> =
    std::sync::Mutex::new(Vec::new());

/// Writes the canonical rows in `rows`, all of them above the head, in batches that each may
/// become durable alone.
///
/// The caller must then either commit [`publish`] with the new head, or call [`discard`].
pub(crate) fn stage(
    backend: &dyn StorageBackend,
    rows: impl Iterator<Item = (BlockNumber, BlockHash)>,
) -> Result<(), StoreError> {
    // Startup and failed publications leave no marker. If one is there all the same, the rows it
    // names must not be forgotten when it is replaced.
    discard(backend)?;
    let mut rows = rows.peekable();
    let mut staged: Option<StagingMarker> = None;
    while rows.peek().is_some() {
        let mut tx = backend.begin_write()?;
        for (number, hash) in rows.by_ref().take(batch_rows()) {
            #[cfg(test)]
            if FAIL_AT.lock().is_ok_and(|blocks| blocks.contains(&hash)) {
                return Err(StoreError::Custom("injected staging failure".to_string()));
            }
            tx.put(
                CANONICAL_BLOCK_HASHES,
                &number.to_le_bytes(),
                &hash.encode_to_vec(),
            )?;
            staged = Some(StagingMarker {
                first: staged.map_or(number, |s| s.first.min(number)),
                last: staged.map_or(number, |s| s.last.max(number)),
            });
        }
        if let Some(staged) = staged {
            staged.write(tx.as_mut())?;
        }
        crash_point!(CanonicalStageBeforeWrite);
        tx.commit()?;
        crash_point!(CanonicalStageAfterWrite);
    }
    Ok(())
}

/// Makes staged rows canonical, in the batch that moves the head over them.
pub(crate) fn publish(tx: &mut dyn StorageWriteBatch) -> Result<(), StoreError> {
    tx.delete(MISC_VALUES, CANONICAL_STAGING_KEY)
}

/// Deletes the rows above the head that the marker, if there is one, covers, and the marker.
/// Returns how many heights that was.
pub(crate) fn discard(backend: &dyn StorageBackend) -> Result<u64, StoreError> {
    let (marker, head) = {
        let view = backend.begin_read()?;
        let Some(marker) = StagingMarker::read(view.as_ref())? else {
            return Ok(0);
        };
        let head = view
            .get(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
            )?
            .map(|bytes| {
                <[u8; 8]>::try_from(bytes.as_slice())
                    .map(BlockNumber::from_le_bytes)
                    .map_err(|_| StoreError::Custom("invalid latest block number".to_string()))
            })
            .transpose()?;
        (marker, head)
    };
    // Without a head no row is canonical.
    let mut discarded = 0u64;
    // Nothing is above the highest height there is.
    let first = head.map_or(Some(marker.first), |head| {
        Some(marker.first.max(head.checked_add(1)?))
    });
    let mut next = first.unwrap_or(BlockNumber::MAX);
    while first.is_some() && next <= marker.last {
        let end = marker
            .last
            .min(next.saturating_add(batch_rows() as u64 - 1));
        let mut tx = backend.begin_write()?;
        #[cfg(test)]
        if FAIL_DISCARD_TO
            .lock()
            .is_ok_and(|last| last.contains(&marker.last))
        {
            return Err(StoreError::Custom("injected discard failure".to_string()));
        }
        for number in next..=end {
            tx.delete(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?;
        }
        crash_point!(CanonicalDiscardBeforeWrite);
        tx.commit()?;
        crash_point!(CanonicalDiscardAfterWrite);
        discarded = discarded.saturating_add(end - next + 1);
        let Some(after) = end.checked_add(1) else {
            break;
        };
        next = after;
    }
    let mut tx = backend.begin_write()?;
    tx.delete(MISC_VALUES, CANONICAL_STAGING_KEY)?;
    tx.commit()?;
    Ok(discarded)
}

/// Whether the rows of a head moving from `latest` down to `head` go in batches of their own.
pub(crate) fn defers_truncation(head: BlockNumber, latest: BlockNumber) -> bool {
    latest.saturating_sub(head) > batch_rows() as u64
}

/// Deletes the canonical rows above `head` in the batch that moves the head there, or, when
/// [`defers_truncation`] says so, only writes the marker. The caller then runs [`discard`]
/// once the batch is committed.
pub(crate) fn truncate(
    tx: &mut dyn StorageWriteBatch,
    head: BlockNumber,
    latest: BlockNumber,
) -> Result<(), StoreError> {
    if defers_truncation(head, latest) {
        return StagingMarker {
            first: head.saturating_add(1),
            last: latest,
        }
        .write(tx);
    }
    if head < latest {
        for number in head + 1..=latest {
            tx.delete(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?;
        }
    }
    Ok(())
}
