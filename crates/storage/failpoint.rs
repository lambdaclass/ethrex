//! Crash points in the storage write path, for crash-recovery tests.
//!
//! Compiled only for tests and with the `testing` feature; production builds have no
//! hook. Each [`CrashPoint`] sits right before or right after one atomic write to the
//! backend. A test process arms one point with [`arm`], and when the write path reaches
//! it for the `nth` time the process aborts on the spot: no destructor runs, nothing is
//! flushed, the persist worker and every buffer die with it. What is on disk is exactly
//! what a `SIGKILL` at that instruction would leave, with the RocksDB WAL and fsync
//! settings the node uses in production.
//!
//! A test can also stall one point: the thread that reaches it blocks forever. That
//! lets another write overtake it, which is how the forkchoice update can become
//! durable before the persist worker flushes the block data it points at.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// A position in the storage write path, next to one atomic backend write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CrashPoint {
    /// `flush_block_data`: block headers, bodies, receipts, codes and the
    /// `flushed_upto` marker are staged but not written.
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
}

impl CrashPoint {
    /// Every point, in write-path order.
    pub const ALL: [CrashPoint; 7] = [
        CrashPoint::BlockDataBeforeWrite,
        CrashPoint::BlockDataAfterWrite,
        CrashPoint::TrieBeforeWrite,
        CrashPoint::TrieAfterWrite,
        CrashPoint::ForkchoiceBeforeWrite,
        CrashPoint::ForkchoiceAfterWrite,
        CrashPoint::FlatKeyValueBeforeWrite,
    ];

    /// The point's name, as used on a command line.
    pub fn name(self) -> &'static str {
        match self {
            CrashPoint::BlockDataBeforeWrite => "block-data-before-write",
            CrashPoint::BlockDataAfterWrite => "block-data-after-write",
            CrashPoint::TrieBeforeWrite => "trie-before-write",
            CrashPoint::TrieAfterWrite => "trie-after-write",
            CrashPoint::ForkchoiceBeforeWrite => "forkchoice-before-write",
            CrashPoint::ForkchoiceAfterWrite => "forkchoice-after-write",
            CrashPoint::FlatKeyValueBeforeWrite => "flat-key-value-before-write",
        }
    }

    /// The point named `name`.
    pub fn from_name(name: &str) -> Option<CrashPoint> {
        CrashPoint::ALL
            .into_iter()
            .find(|point| point.name() == name)
    }
}

struct Armed {
    crash: Option<(CrashPoint, u32)>,
    stall: Option<CrashPoint>,
    hits: u32,
}

static ANY_ARMED: AtomicBool = AtomicBool::new(false);
static ARMED: Mutex<Armed> = Mutex::new(Armed {
    crash: None,
    stall: None,
    hits: 0,
});

/// Abort the process the `nth` time (counting from 1, from this call on) the write path
/// reaches `point`, and stall every thread that reaches `stall` until then. Arm it only in
/// a process that is meant to die: there is no way back from the abort.
pub fn arm(point: CrashPoint, nth: u32, stall: Option<CrashPoint>) {
    let mut armed = ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    armed.crash = Some((point, nth.max(1)));
    armed.stall = stall;
    armed.hits = 0;
    ANY_ARMED.store(true, Ordering::Release);
}

/// Called by the write path when it reaches `point`.
pub(crate) fn hit(point: CrashPoint) {
    if !ANY_ARMED.load(Ordering::Acquire) {
        return;
    }
    let stall = {
        let mut armed = ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((crash_at, nth)) = armed.crash
            && crash_at == point
        {
            armed.hits += 1;
            if armed.hits >= nth {
                // Abort, not exit: no destructor or exit handler may write anything.
                eprintln!("failpoint: crashing at {} (hit {nth})", point.name());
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
