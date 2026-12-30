//! Crash points in the storage write path, for crash-recovery tests.
//!
//! Compiled only for tests and with the `testing` feature; production builds have no
//! hook. Each [`CrashPoint`] sits right before or right after one atomic write to the
//! backend. A test process arms one point with [`arm`], and when the write path reaches
//! it the process aborts on the spot: no destructor runs, nothing is flushed, the persist
//! worker and every buffer die with it. What is on disk is what the process left in the
//! operating system when it died. Process death leaves the page cache intact.
//! The separate history-power-loss suite tests lost WAL writes.
//!
//! Before aborting, the hook writes what the write being crashed around was doing (its
//! block number and the values it writes) to the file named by
//! [`REPORT_ENV`], so the test can check that exactly that write is, or is not, on disk.
//!
//! A test can also stall one point: the thread that reaches it blocks forever. That
//! lets another write overtake it, which is how the forkchoice update can become
//! durable before the persist worker flushes the block data it points at.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Environment variable naming the file the crash report is written to.
pub const REPORT_ENV: &str = "ETHREX_FAILPOINT_REPORT";

/// A position in the storage write path, next to one atomic backend write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CrashPoint {
    CheckpointBeforeWrite,
    CheckpointAfterWrite,
    /// `flush_block_data`: block headers, bodies, receipts, transaction locations, codes
    /// and the `flushed_upto` marker are staged but not written.
    BlockDataBeforeWrite,
    /// `flush_block_data`: that batch is written.
    BlockDataAfterWrite,
    /// `commit_to_disk`: the trie nodes, flat key-value entries and journal entries of
    /// the committed layers are staged but not written.
    TrieBeforeWrite,
    /// `commit_to_disk`: that batch is written; the committed layers are still in the
    /// in-memory cache.
    TrieAfterWrite,
    /// `forkchoice_update`: canonical hashes, head, safe and finalized numbers and the
    /// journal pruning are staged but not written.
    ForkchoiceBeforeWrite,
    /// `forkchoice_update`: that batch is written.
    ForkchoiceAfterWrite,
    /// The flat key-value generator: a chunk of flat entries and its frontier are staged
    /// but not written.
    FlatKeyValueBeforeWrite,
    /// The flat key-value generator: that chunk is written.
    FlatKeyValueAfterWrite,
    /// The flat key-value generator, on a first generation: the flat account table is
    /// cleared, the flat storage table not yet.
    FlatKeyValueAccountsCleared,
    /// The flat key-value generator: both flat tables are cleared, nothing generated.
    FlatKeyValueStorageCleared,
    /// Startup's `anchor_to_durable_head`: the re-anchored head and `flushed_upto`
    /// marker are staged but not written.
    AnchorBeforeWrite,
    /// Startup's `anchor_to_durable_head`: that batch is written.
    AnchorAfterWrite,
    /// `advance_flushed_upto`, the marker write that ends an interrupted-batch
    /// adoption at startup: staged but not written.
    FlushedUptoBeforeWrite,
    /// `advance_flushed_upto`: written.
    FlushedUptoAfterWrite,
    /// `canonical_staging::stage`: a batch of canonical rows above the head is staged but not
    /// written.
    CanonicalStageBeforeWrite,
    /// `canonical_staging::stage`: that batch is written, the head has not moved.
    CanonicalStageAfterWrite,
    /// `canonical_staging::discard`: the deletion of a batch of rows above the head is staged but
    /// not written.
    CanonicalDiscardBeforeWrite,
    /// `canonical_staging::discard`: that batch is written, the marker is still there.
    CanonicalDiscardAfterWrite,
    /// `archive_headers`: the new files of headers are written and synced, no manifest names them.
    HeaderArchiveBeforePublish,
    /// `archive_headers`: the manifest names them, the files that they replace are still there.
    HeaderArchiveAfterPublish,
}

impl CrashPoint {
    /// Every point, in write-path order.
    pub const ALL: [CrashPoint; 22] = [
        CrashPoint::CheckpointBeforeWrite,
        CrashPoint::CheckpointAfterWrite,
        CrashPoint::BlockDataBeforeWrite,
        CrashPoint::BlockDataAfterWrite,
        CrashPoint::TrieBeforeWrite,
        CrashPoint::TrieAfterWrite,
        CrashPoint::ForkchoiceBeforeWrite,
        CrashPoint::ForkchoiceAfterWrite,
        CrashPoint::FlatKeyValueBeforeWrite,
        CrashPoint::FlatKeyValueAfterWrite,
        CrashPoint::FlatKeyValueAccountsCleared,
        CrashPoint::FlatKeyValueStorageCleared,
        CrashPoint::AnchorBeforeWrite,
        CrashPoint::AnchorAfterWrite,
        CrashPoint::FlushedUptoBeforeWrite,
        CrashPoint::FlushedUptoAfterWrite,
        CrashPoint::CanonicalStageBeforeWrite,
        CrashPoint::CanonicalStageAfterWrite,
        CrashPoint::CanonicalDiscardBeforeWrite,
        CrashPoint::CanonicalDiscardAfterWrite,
        CrashPoint::HeaderArchiveBeforePublish,
        CrashPoint::HeaderArchiveAfterPublish,
    ];

    /// The point's name, as used in reports and row names.
    pub fn name(self) -> &'static str {
        match self {
            CrashPoint::CheckpointBeforeWrite => "checkpoint-before-write",
            CrashPoint::CheckpointAfterWrite => "checkpoint-after-write",
            CrashPoint::BlockDataBeforeWrite => "block-data-before-write",
            CrashPoint::BlockDataAfterWrite => "block-data-after-write",
            CrashPoint::TrieBeforeWrite => "trie-before-write",
            CrashPoint::TrieAfterWrite => "trie-after-write",
            CrashPoint::ForkchoiceBeforeWrite => "forkchoice-before-write",
            CrashPoint::ForkchoiceAfterWrite => "forkchoice-after-write",
            CrashPoint::FlatKeyValueBeforeWrite => "flat-key-value-before-write",
            CrashPoint::FlatKeyValueAfterWrite => "flat-key-value-after-write",
            CrashPoint::FlatKeyValueAccountsCleared => "flat-key-value-accounts-cleared",
            CrashPoint::FlatKeyValueStorageCleared => "flat-key-value-storage-cleared",
            CrashPoint::AnchorBeforeWrite => "anchor-before-write",
            CrashPoint::AnchorAfterWrite => "anchor-after-write",
            CrashPoint::FlushedUptoBeforeWrite => "flushed-upto-before-write",
            CrashPoint::FlushedUptoAfterWrite => "flushed-upto-after-write",
            CrashPoint::CanonicalStageBeforeWrite => "canonical-stage-before-write",
            CrashPoint::CanonicalStageAfterWrite => "canonical-stage-after-write",
            CrashPoint::CanonicalDiscardBeforeWrite => "canonical-discard-before-write",
            CrashPoint::CanonicalDiscardAfterWrite => "canonical-discard-after-write",
            CrashPoint::HeaderArchiveBeforePublish => "header-archive-before-publish",
            CrashPoint::HeaderArchiveAfterPublish => "header-archive-after-publish",
        }
    }

    /// The point named `name`.
    pub fn from_name(name: &str) -> Option<CrashPoint> {
        CrashPoint::ALL
            .into_iter()
            .find(|point| point.name() == name)
    }
}

/// When an armed point crashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// The `n`th time the point is reached (counting from 1, from arming on).
    Nth(u32),
    /// The first time the point is reached by a write for block `n` or above. Writes
    /// with no block number never match. Unlike [`Trigger::Nth`] this does not depend
    /// on how the persist worker happened to group blocks into writes.
    AtBlock(u64),
}

struct Armed {
    crash: Option<(CrashPoint, Trigger)>,
    stall: Option<CrashPoint>,
    hits: u32,
}

static ANY_ARMED: AtomicBool = AtomicBool::new(false);
static ARMED: Mutex<Armed> = Mutex::new(Armed {
    crash: None,
    stall: None,
    hits: 0,
});

/// Abort the process when `trigger` fires at `point`, and stall every thread that
/// reaches `stall` until then. Arm it only in a process that is meant to die: there is
/// no way back from the abort.
pub fn arm(point: CrashPoint, trigger: Trigger, stall: Option<CrashPoint>) {
    let mut armed = ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    armed.crash = Some((point, trigger));
    armed.stall = stall;
    armed.hits = 0;
    ANY_ARMED.store(true, Ordering::Release);
}

/// Called by the write path when it reaches `point`, for a write about `block` (if it
/// is about one). `detail` lists what the write stages, as space-separated
/// `key=value` pairs; it is only evaluated when the point crashes.
pub(crate) fn hit(point: CrashPoint, block: Option<u64>, detail: impl FnOnce() -> String) {
    if !ANY_ARMED.load(Ordering::Acquire) {
        return;
    }
    let stall = {
        let mut armed = ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((crash_at, trigger)) = armed.crash
            && crash_at == point
        {
            armed.hits += 1;
            let fires = match trigger {
                Trigger::Nth(nth) => armed.hits >= nth.max(1),
                Trigger::AtBlock(at) => block.is_some_and(|block| block >= at),
            };
            if fires {
                let block = block.map_or_else(|| "-".to_string(), |b| b.to_string());
                let report = format!("point={} block={block} {}\n", point.name(), detail());
                if let Some(path) = std::env::var_os(REPORT_ENV) {
                    let _ = std::fs::write(path, &report);
                }
                // Abort, not exit: no destructor or exit handler may write anything.
                eprintln!("failpoint: crashing at {report}");
                std::process::abort();
            }
        }
        armed.stall == Some(point)
    };
    if stall {
        loop {
            std::thread::park();
        }
    }
}
