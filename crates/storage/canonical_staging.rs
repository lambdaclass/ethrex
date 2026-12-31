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
//!   rows go first and the marker last, so a crash on the way starts over. Rows of a chain that is
//!   still being downloaded are the exception, see below.
//!
//! A chain that is still being downloaded can be staged as it arrives ([`EarlyRows`]), so that its
//! publication only has to add the rows that are missing. Such rows are there for a long time, and
//! canonical reads go on meanwhile, so the store hides everything above the head from them.
//!
//! These rows also say which headers a restarted download has already checked: every batch is
//! written after its headers, and only once they are known to be linked. So a second record next to
//! the marker ([`EARLY_ROWS_KEY`]) describes them, and startup keeps and hides rows that it covers
//! completely ([`EarlyRows::restore`]). Whatever moves the head, publishes or deletes rows also
//! deletes the record, and then startup deletes the rows as it does those of a publication.
//!
//! Batches reach the disk in order: a crash keeps a prefix of them, never a later one alone.
//!
//! A head that moves down by more rows than a batch holds uses the same marker the other way
//! around: the small batch moves the head and writes the marker, and the rows go afterwards.

use std::sync::{
    Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU64, Ordering},
};

use ethrex_common::types::{BlockHash, BlockNumber};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

use rayon::prelude::*;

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

/// Key in `MISC_VALUES` of the record of the rows staged during a download.
pub const EARLY_ROWS_KEY: &[u8] = b"canonical_early_rows_v2";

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
    extend(backend, None, None, rows)
}

/// Like [`stage`], but keeps the rows that `staged` names, which the marker in the database must
/// name as well. Writes `early`, the record of all early rows once these are there, with them. Then
/// `rows` must fit in one batch.
pub(crate) fn extend(
    backend: &dyn StorageBackend,
    mut staged: Option<StagingMarker>,
    early: Option<&EarlyRun>,
    rows: impl Iterator<Item = (BlockNumber, BlockHash)>,
) -> Result<(), StoreError> {
    let mut rows = rows.peekable();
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
        if let Some(early) = early {
            tx.put(MISC_VALUES, EARLY_ROWS_KEY, &early.encode())?;
        }
        crash_point!(CanonicalStageBeforeWrite);
        tx.commit()?;
        crash_point!(CanonicalStageAfterWrite);
    }
    Ok(())
}

/// The height above which [`EarlyRows`] hides rows from canonical reads, if it does not.
pub(crate) const NO_CEILING: BlockNumber = BlockNumber::MAX;

/// Rows staged while the chain they belong to is still being downloaded.
///
/// The lock is held while one batch of them is written, and by whatever moves the head, so that no
/// batch can overwrite a row that has become canonical.
#[derive(Debug, Default)]
pub(crate) struct EarlyRows(Mutex<Option<EarlyRun>>);

/// Consecutive rows, from one above the head.
#[derive(Clone, Debug)]
pub(crate) struct EarlyRun {
    rows: StagingMarker,
    /// Of all hashes, in order. The last one commits to the others already, as every block names
    /// its parent, so this only has to notice mistakes.
    digest: u64,
    tip: BlockHash,
    /// Whether the rows on disk are known to be these. A run restored at startup is only the
    /// record of them.
    checked: bool,
}

/// Canonical rows read at once when a download resumes.
const READ_ROWS: usize = 16_384;

fn read_row(
    view: &dyn StorageReadView,
    number: BlockNumber,
) -> Result<Option<BlockHash>, StoreError> {
    view.get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
        .map(|bytes| BlockHash::decode(&bytes).map_err(StoreError::from))
        .transpose()
}

/// The rows of `first..=last`, or `None` if one is missing.
fn read_rows(
    view: &dyn StorageReadView,
    first: BlockNumber,
    last: BlockNumber,
) -> Result<Option<Vec<BlockHash>>, StoreError> {
    let count = usize::try_from(last.saturating_sub(first).saturating_add(1))
        .map_err(|_| StoreError::Custom("too many canonical rows".to_string()))?;
    (0..count)
        .into_par_iter()
        .with_min_len(READ_ROWS)
        .map(|offset| read_row(view, first + offset as u64))
        .collect()
}

fn add_to_digest(digest: u64, hash: &BlockHash) -> u64 {
    let (words, _) = hash.as_bytes().as_chunks::<8>();
    words.iter().fold(digest, |digest, word| {
        let word = u64::from_le_bytes(*word);
        (digest.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95)
    })
}

impl EarlyRun {
    fn encode(&self) -> [u8; 56] {
        let mut out = [0; 56];
        out[..16].copy_from_slice(&self.rows.encode());
        out[16..24].copy_from_slice(&self.digest.to_be_bytes());
        out[24..].copy_from_slice(self.tip.as_bytes());
        out
    }

    /// The record, unless there is none or it is not one of this version.
    fn read(view: &dyn StorageReadView) -> Result<Option<Self>, StoreError> {
        let Some(bytes) = view.get(MISC_VALUES, EARLY_ROWS_KEY)? else {
            return Ok(None);
        };
        let Ok(bytes) = <[u8; 56]>::try_from(bytes.as_slice()) else {
            return Ok(None);
        };
        let number = |at: usize| {
            let mut buf = [0; 8];
            buf.copy_from_slice(&bytes[at..at + 8]);
            u64::from_be_bytes(buf)
        };
        Ok(Some(Self {
            rows: StagingMarker {
                first: number(0),
                last: number(8),
            },
            digest: number(16),
            tip: BlockHash::from_slice(&bytes[24..]),
            checked: false,
        }))
    }

    /// Whether `chain`, by ascending height, has exactly these rows from the first one on.
    fn is_part_of(&self, chain: impl Iterator<Item = (BlockNumber, BlockHash)>) -> bool {
        let mut digest = 0;
        let chain = chain.skip_while(|(number, _)| *number < self.rows.first);
        for (expected, (number, hash)) in (self.rows.first..).zip(chain) {
            if number != expected {
                return false;
            }
            digest = add_to_digest(digest, &hash);
            if number == self.rows.last {
                return digest == self.digest && hash == self.tip;
            }
        }
        false
    }
}

impl EarlyRows {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Option<EarlyRun>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// At startup: the rows that an interrupted download left, if the record covers all rows above
    /// the head that the marker names. They must be hidden from then on. Otherwise deletes the
    /// latter. Returns the rows, the head, and how many heights were deleted.
    pub(crate) fn restore(
        backend: &dyn StorageBackend,
    ) -> Result<(Self, Option<BlockNumber>, u64), StoreError> {
        let (run, head) = {
            let view = backend.begin_read()?;
            let head = read_head(view.as_ref())?;
            let marker = StagingMarker::read(view.as_ref())?;
            let run = EarlyRun::read(view.as_ref())?.filter(|run| {
                Some(run.rows) == marker
                    && head.and_then(|head| head.checked_add(1)) == Some(run.rows.first)
            });
            (run, head)
        };
        if run.is_none() {
            return Ok((Self::default(), None, discard(backend)?));
        }
        Ok((Self(Mutex::new(run)), head, 0))
    }

    /// The staged rows from one above the head up to block `number`, by ascending height, if the
    /// row of that block is `hash`. The headers of these blocks are stored and linked, from the
    /// child of the canonical head on.
    pub(crate) fn up_to(
        &self,
        backend: &dyn StorageBackend,
        number: BlockNumber,
        hash: BlockHash,
    ) -> Result<Option<(BlockNumber, Vec<BlockHash>)>, StoreError> {
        let mut guard = self.lock();
        let Some(run) = guard.as_mut() else {
            return Ok(None);
        };
        let rows = run.rows;
        if number < rows.first || number > rows.last {
            return Ok(None);
        }
        let view = backend.begin_read()?;
        let head = read_head(view.as_ref())?;
        if head.and_then(|head| head.checked_add(1)) != Some(rows.first)
            || read_row(view.as_ref(), number)? != Some(hash)
        {
            return Ok(None);
        }
        let last = if run.checked { number } else { rows.last };
        // Minutes for the whole chain.
        tracing::info!(
            blocks = last.saturating_sub(rows.first).saturating_add(1),
            "Reading the header chain that was checked while it was downloaded"
        );
        let hashes = read_rows(view.as_ref(), rows.first, last)?;
        if !run.checked {
            run.checked = hashes
                .as_ref()
                .is_some_and(|hashes| run.is_part_of((rows.first..).zip(hashes.iter().copied())));
            if !run.checked {
                // The marker stays, so the publication replaces them.
                *guard = None;
                return Ok(None);
            }
        }
        Ok(hashes.map(|mut hashes| {
            let blocks = usize::try_from(number - rows.first).unwrap_or(usize::MAX);
            hashes.truncate(blocks.saturating_add(1));
            (rows.first, hashes)
        }))
    }

    /// The highest row.
    pub(crate) fn tip(&self) -> Option<(BlockNumber, BlockHash)> {
        self.lock().as_ref().map(|run| (run.rows.last, run.tip))
    }

    /// Deletes the highest rows, so that the one of block `last` is the highest. `chain` are the hashes of
    /// the blocks from the first row on. Returns `false`, and does nothing, if these are not the rows, or
    /// if there are too many to delete them in one batch.
    pub(crate) fn cut(
        &self,
        backend: &dyn StorageBackend,
        last: BlockNumber,
        chain: &[BlockHash],
    ) -> Result<bool, StoreError> {
        let mut run = self.lock();
        let Some(rows) = run.as_ref().map(|run| run.rows) else {
            return Ok(false);
        };
        let kept = usize::try_from(last.saturating_sub(rows.first).saturating_add(1));
        let Some(chain) = kept.ok().and_then(|kept| chain.get(..kept)) else {
            return Ok(false);
        };
        let Some(&tip) = chain.last() else {
            return Ok(false);
        };
        let view = backend.begin_read()?;
        let head = read_head(view.as_ref())?;
        if !(rows.first..rows.last).contains(&last)
            || rows.last - last > batch_rows() as u64
            || head.and_then(|head| head.checked_add(1)) != Some(rows.first)
            || StagingMarker::read(view.as_ref())? != Some(rows)
            || read_row(view.as_ref(), last)? != Some(tip)
        {
            return Ok(false);
        }
        drop(view);
        let next = EarlyRun {
            rows: StagingMarker {
                first: rows.first,
                last,
            },
            digest: chain.iter().fold(0, add_to_digest),
            tip,
            checked: true,
        };
        // If this fails, it is not known what was written, but the marker says what may be there.
        *run = None;
        let mut tx = backend.begin_write()?;
        for number in last.saturating_add(1)..=rows.last {
            tx.delete(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?;
        }
        next.rows.write(tx.as_mut())?;
        tx.put(MISC_VALUES, EARLY_ROWS_KEY, &next.encode())?;
        tx.commit()?;
        *run = Some(next);
        Ok(true)
    }

    /// Stages the rows of `hashes`, the blocks from `first` on, the first one a child of `parent`.
    /// They must be linked to each other, and their headers stored. They have to follow the head or
    /// rows staged before, some of which they may repeat. Otherwise this returns `false`, and the
    /// publication has to stage them. Sets `ceiling` to the head.
    pub(crate) fn stage(
        &self,
        backend: &dyn StorageBackend,
        ceiling: &AtomicU64,
        first: BlockNumber,
        parent: BlockHash,
        hashes: &[BlockHash],
    ) -> Result<bool, StoreError> {
        let (mut first, mut parent) = (first, parent);
        for mut batch in hashes.chunks(batch_rows()) {
            let mut run = self.lock();
            let view = backend.begin_read()?;
            let marker = StagingMarker::read(view.as_ref())?;
            let Some(head) = read_head(view.as_ref())? else {
                return Ok(false);
            };
            // Rows at or below the head may have been replaced.
            if run.as_ref().is_some_and(|run| run.rows.first <= head) {
                *run = None;
            }
            // Skip what is there already, as after a restart whose checkpoint is behind the rows.
            if let Some(rows) = run.as_ref().map(|run| run.rows)
                && (rows.first..=rows.last).contains(&first)
            {
                let last = first.saturating_add(batch.len() as u64 - 1).min(rows.last);
                let known = read_rows(view.as_ref(), first, last)?;
                if let Some(known) = known.filter(|known| batch.starts_with(known)) {
                    let linked =
                        first == rows.first || read_row(view.as_ref(), first - 1)? == Some(parent);
                    if !linked {
                        return Ok(false);
                    }
                    parent = known.last().copied().unwrap_or(parent);
                    batch = &batch[known.len()..];
                    first = last.saturating_add(1);
                }
            }
            if batch.is_empty() {
                continue;
            }
            let follows =
                |run: &EarlyRun| run.rows.last.checked_add(1) == Some(first) && run.tip == parent;
            let after_head = head.checked_add(1) == Some(first)
                && read_row(view.as_ref(), head)? == Some(parent);
            drop(view);
            if !run.as_ref().is_some_and(follows) && !after_head {
                return Ok(false);
            }
            // If this fails, it is not known what was written, but the marker says what may be.
            let mut next = run.take().filter(follows).unwrap_or(EarlyRun {
                rows: StagingMarker { first, last: first },
                digest: 0,
                tip: parent,
                checked: true,
            });
            let rows = || (first..).zip(batch.iter().copied());
            for (number, hash) in rows() {
                next.rows.last = number;
                next.digest = add_to_digest(next.digest, &hash);
                next.tip = hash;
            }
            ceiling.store(head, Ordering::Release);
            extend(backend, marker, Some(&next), rows())?;
            first = next.rows.last.saturating_add(1);
            parent = next.tip;
            *run = Some(next);
        }
        Ok(true)
    }
}

/// Takes the early rows for the publication of `chain` if they are part of it and there are no
/// others. The chain goes from above `latest` to `head`.
pub(crate) fn take_early(
    backend: &dyn StorageBackend,
    early: &mut Option<EarlyRun>,
    latest: BlockNumber,
    head: BlockNumber,
    chain: impl Iterator<Item = (BlockNumber, BlockHash)>,
) -> Result<Option<StagingMarker>, StoreError> {
    let Some(run) = early.as_ref() else {
        return Ok(None);
    };
    let rows = run.rows;
    // Rows between the head and these would be missing. Those of a run that was not checked may be.
    if !run.checked
        || latest.checked_add(1) != Some(rows.first)
        || rows.last > head
        || StagingMarker::read(backend.begin_read()?.as_ref())? != Some(rows)
        || !run.is_part_of(chain)
    {
        return Ok(None);
    }
    *early = None;
    Ok(Some(rows))
}

/// Makes staged rows canonical, in the batch that moves the head over them.
pub(crate) fn publish(tx: &mut dyn StorageWriteBatch) -> Result<(), StoreError> {
    tx.delete(MISC_VALUES, CANONICAL_STAGING_KEY)?;
    forget_early(tx)
}

/// Deletes the record of early rows, in a batch after which they are no longer all there or no
/// longer follow the head.
pub(crate) fn forget_early(tx: &mut dyn StorageWriteBatch) -> Result<(), StoreError> {
    tx.delete(MISC_VALUES, EARLY_ROWS_KEY)
}

fn read_head(view: &dyn StorageReadView) -> Result<Option<BlockNumber>, StoreError> {
    view.get(
        CHAIN_DATA,
        &chain_data_key(ChainDataIndex::LatestBlockNumber),
    )?
    .map(|bytes| {
        <[u8; 8]>::try_from(bytes.as_slice())
            .map(BlockNumber::from_le_bytes)
            .map_err(|_| StoreError::Custom("invalid latest block number".to_string()))
    })
    .transpose()
}

/// Deletes the rows above the head that the marker, if there is one, covers, and the marker.
/// Returns how many heights that was.
pub(crate) fn discard(backend: &dyn StorageBackend) -> Result<u64, StoreError> {
    let (marker, early, head) = {
        let view = backend.begin_read()?;
        (
            StagingMarker::read(view.as_ref())?,
            view.get(MISC_VALUES, EARLY_ROWS_KEY)?.is_some(),
            read_head(view.as_ref())?,
        )
    };
    // The record goes before the first row does.
    if early {
        let mut tx = backend.begin_write()?;
        forget_early(tx.as_mut())?;
        tx.commit()?;
    }
    let Some(marker) = marker else {
        return Ok(0);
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
    backend: &dyn StorageBackend,
    tx: &mut dyn StorageWriteBatch,
    head: BlockNumber,
    latest: BlockNumber,
) -> Result<(), StoreError> {
    if head < latest {
        forget_early(tx)?;
    }
    if defers_truncation(head, latest) {
        let staged = StagingMarker::read(backend.begin_read()?.as_ref())?;
        return StagingMarker {
            first: head.saturating_add(1),
            last: staged.map_or(latest, |staged| staged.last.max(latest)),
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
