#![forbid(unsafe_code)]

//! Exact Rust mirror, exhaustive BFS state-space verifier, and trace validator for
//! `soundness/tla/EngineApiAndReorgCoherence.tla`.
//!
//! Covers all 30 TLA+ actions across:
//! - Engine API `newPayload` (`VALID` / `INVALID` / `ACCEPTED` / `SYNCING`) with
//!   `activeSubmitted` submission provenance preserved across early buffer flushes,
//!   distinct materialized-existing fast path vs. evicted-canonical live re-execution
//!   (`payload.rs:2516-2592`), parent validation + pending-root checks (`ParentExecutable`),
//!   and separate live (`liveStashed`) vs. durable (`stashedMarkers`) ACCEPTED stash markers
//!   suppressing renewed markers on already-validated/canonical-mapped blocks,
//! - Phased single-threaded `PersistWorker` (`PersistInstallLayer` -> `PersistFlushHeaders` /
//!   `PersistFlushFail`) populating `validatedLive` and clearing `liveStashed` in phase 1,
//!   clearing durable `stashedMarkers` post-flush, snapshotting all unflushed buffer entries
//!   (incl. `stagingInFlight`), tracking deferred `flushErrPending`, and tracking separate
//!   durable `flushed_upto` vs. in-memory `buf_flushed_upto` watermarks,
//! - Single-disk-root `TrieLayerCache` ancestry (`LayerBase` / `Materialized` /
//!   `PendingOrMaterialized` / `AnchoredToBase`), exact link-block shallow FCU enforcing BOTH
//!   `Materialized(link)` AND `link \notin pendingTrie` (`wait_for_pending_trie_root`),
//!   exact `CANONICAL_BLOCK_HASHES` deletion range `(Height[b]+1)..=headHeight`
//!   (`store.rs:5087-5106`), and incremental direct stashed-branch replay (`StashReplayStart`),
//! - Step-by-step deep reorg with exact pivot tracking (`reorgPivot`), fresh empty-cache
//!   replacement (`layerOrder = <<>>`, `validatedLive = {}`), async replay persistence
//!   (`DeepReorgStep`), pending-layer completion (`DeepReorgComplete`), rendezvous-gated
//!   `DeepReorgAbort` & `DeepReorgAbortOnFlushError`, durable `DeepReorgMarker`, strictly
//!   mutually exclusive layer-backed `ReconcileReorgMarker`, and `RegenerateCanonicalLayer`,
//! - Pinned-view `FlatStateCache` with independent `flat_cache_slot_val`, non-redundant
//!   `pending_fill_epoch` check, and saturation-only `pending_fill_valid` ABA guard,
//! - `SIGKILL` crash snapshotting `expected_recovery_head` independently at crash time
//!   and `Recover` seeding `buf_flushed_upto`, pruning stale `canonical` entries above
//!   `rec_head` (the safe P0.C7 contract) before hydrating `live_stashed` from
//!   `stashed_markers`, resetting `validated_live = {}`, and rewriting durable `flushed_upto`.

use std::collections::{HashSet, VecDeque};

/// Matches `CONSTANT MAX_EPOCH = 1` in `EngineApiAndReorgCoherence.cfg`.
pub const TLA_CFG_MAX_EPOCH: u8 = 1;

/// Exact distinct reachable state count verified by real TLC on
/// `EngineApiAndReorgCoherence.tla` (`MAX_EPOCH = 1`).
pub const EXPECTED_TLC_DISTINCT_STATES: usize = 52_214_775;

/// Exact TLC-generated state count (counting overlapping disjunctions + Init).
pub const EXPECTED_TLC_GENERATED_STATES: usize = 356_156_654;

/// Exact Rust short-circuited BFS transition count (including Init).
pub const EXPECTED_RUST_TRANSITIONS: usize = 312_996_243;

/// Exact deterministic shortest-path BFS diameter (Init = depth 1) verified by Rust BFS;
/// multi-worker TLC search depth is always `>= EXPECTED_BFS_DIAMETER`.
pub const EXPECTED_BFS_DIAMETER: usize = 103;

/// All 30 action names matching `EngineApiAndReorgCoherence.tla` `Next`.
pub const TLA_ACTION_NAMES: [&str; 30] = [
    "NewPayloadArrive",
    "StashUnvalidatedHeader",
    "ExecuteAndVerify",
    "RejectInvalidPayload",
    "ReturnAcceptedOrSyncing",
    "StageBegin",
    "StageCommitQueue",
    "StageRollback",
    "ReturnValid",
    "ConsumeDeferredFlushError",
    "PersistInstallLayer",
    "PersistFlushHeaders",
    "PersistFlushFail",
    "CommitTrieToDisk",
    "EvictLayerCache",
    "ForkchoiceUpdate",
    "StashReplayStart",
    "DeepReorgStart",
    "DeepReorgStep",
    "DeepReorgComplete",
    "DeepReorgAbort",
    "DeepReorgAbortOnFlushError",
    "ReconcileReorgMarker",
    "RegenerateCanonicalLayer",
    "FlatStateCacheAttach",
    "StartCacheFill",
    "FinishCacheFill",
    "ReadFlatState",
    "SigkillCrash",
    "Recover",
];

/// Alias used by `soundness/drift_guard` bidirectional registry lock.
pub const TLA_NEXT_ACTION_REGISTRY: &[&str] = &TLA_ACTION_NAMES;

/// Temporal liveness properties verified by TLC in `EngineApiAndReorgCoherence.cfg`.
pub const TLA_PROPERTY_REGISTRY: &[&str] =
    &["ReorgAlwaysCompletesOrRecovers", "CrashAlwaysRecovers"];

/// Executable invariant predicate type used by `drift_guard` registry checks.
pub type InvariantPredicate = fn(&EngineApiState, u8) -> bool;

/// Independent executable safety invariant predicates matching `EngineApiAndReorgCoherence.cfg` 1-to-1.
/// Each predicate evaluates ONLY its own safety property (never masked by another failing invariant!).
pub const TLA_INVARIANT_CHECKS: &[(&str, InvariantPredicate)] = &[
    ("TypeOK", EngineApiState::check_type_ok),
    (
        "NeverValidBeforeVerifiedRoot",
        EngineApiState::check_never_valid_before_verified_root,
    ),
    (
        "HeadNeverAdvancesPastUnverifiedBlock",
        EngineApiState::check_head_never_advances_past_unverified_block,
    ),
    (
        "HeadAlwaysReadable",
        EngineApiState::check_head_always_readable,
    ),
    (
        "ReorgNeverLeaksStaleState",
        EngineApiState::check_reorg_never_leaks_stale_state,
    ),
    (
        "CrashRecoversExactLastDurableHead",
        EngineApiState::check_crash_recovers_exact_last_durable_head,
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineApiAction {
    NewPayloadArrive(u8),
    StashUnvalidatedHeader(u8),
    ExecuteAndVerify(u8),
    RejectInvalidPayload(u8),
    ReturnAcceptedOrSyncing,
    StageBegin(u8),
    StageCommitQueue(u8),
    StageRollback(u8),
    ReturnValid(u8),
    ConsumeDeferredFlushError,
    PersistInstallLayer,
    PersistFlushHeaders,
    PersistFlushFail,
    CommitTrieToDisk(u8),
    EvictLayerCache(u8),
    ForkchoiceUpdate(u8),
    StashReplayStart(u8),
    DeepReorgStart(u8),
    DeepReorgStep,
    DeepReorgComplete,
    DeepReorgAbort,
    DeepReorgAbortOnFlushError,
    ReconcileReorgMarker,
    RegenerateCanonicalLayer(u8),
    FlatStateCacheAttach,
    StartCacheFill,
    FinishCacheFill,
    ReadFlatState,
    SigkillCrash,
    Recover,
}

impl EngineApiAction {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::NewPayloadArrive(_) => "NewPayloadArrive",
            Self::StashUnvalidatedHeader(_) => "StashUnvalidatedHeader",
            Self::ExecuteAndVerify(_) => "ExecuteAndVerify",
            Self::RejectInvalidPayload(_) => "RejectInvalidPayload",
            Self::ReturnAcceptedOrSyncing => "ReturnAcceptedOrSyncing",
            Self::StageBegin(_) => "StageBegin",
            Self::StageCommitQueue(_) => "StageCommitQueue",
            Self::StageRollback(_) => "StageRollback",
            Self::ReturnValid(_) => "ReturnValid",
            Self::ConsumeDeferredFlushError => "ConsumeDeferredFlushError",
            Self::PersistInstallLayer => "PersistInstallLayer",
            Self::PersistFlushHeaders => "PersistFlushHeaders",
            Self::PersistFlushFail => "PersistFlushFail",
            Self::CommitTrieToDisk(_) => "CommitTrieToDisk",
            Self::EvictLayerCache(_) => "EvictLayerCache",
            Self::ForkchoiceUpdate(_) => "ForkchoiceUpdate",
            Self::StashReplayStart(_) => "StashReplayStart",
            Self::DeepReorgStart(_) => "DeepReorgStart",
            Self::DeepReorgStep => "DeepReorgStep",
            Self::DeepReorgComplete => "DeepReorgComplete",
            Self::DeepReorgAbort => "DeepReorgAbort",
            Self::DeepReorgAbortOnFlushError => "DeepReorgAbortOnFlushError",
            Self::ReconcileReorgMarker => "ReconcileReorgMarker",
            Self::RegenerateCanonicalLayer(_) => "RegenerateCanonicalLayer",
            Self::FlatStateCacheAttach => "FlatStateCacheAttach",
            Self::StartCacheFill => "StartCacheFill",
            Self::FinishCacheFill => "FinishCacheFill",
            Self::ReadFlatState => "ReadFlatState",
            Self::SigkillCrash => "SigkillCrash",
            Self::Recover => "Recover",
        }
    }

    pub const fn arg(&self) -> Option<u8> {
        match *self {
            Self::NewPayloadArrive(b)
            | Self::StashUnvalidatedHeader(b)
            | Self::ExecuteAndVerify(b)
            | Self::RejectInvalidPayload(b)
            | Self::StageBegin(b)
            | Self::StageCommitQueue(b)
            | Self::StageRollback(b)
            | Self::ReturnValid(b)
            | Self::CommitTrieToDisk(b)
            | Self::EvictLayerCache(b)
            | Self::ForkchoiceUpdate(b)
            | Self::StashReplayStart(b)
            | Self::DeepReorgStart(b)
            | Self::RegenerateCanonicalLayer(b) => Some(b),
            Self::ReturnAcceptedOrSyncing
            | Self::ConsumeDeferredFlushError
            | Self::PersistInstallLayer
            | Self::PersistFlushHeaders
            | Self::PersistFlushFail
            | Self::DeepReorgStep
            | Self::DeepReorgComplete
            | Self::DeepReorgAbort
            | Self::DeepReorgAbortOnFlushError
            | Self::ReconcileReorgMarker
            | Self::FlatStateCacheAttach
            | Self::StartCacheFill
            | Self::FinishCacheFill
            | Self::ReadFlatState
            | Self::SigkillCrash
            | Self::Recover => None,
        }
    }

    pub const fn family_index(&self) -> usize {
        match self {
            Self::NewPayloadArrive(_) => 0,
            Self::StashUnvalidatedHeader(_) => 1,
            Self::ExecuteAndVerify(_) => 2,
            Self::RejectInvalidPayload(_) => 3,
            Self::ReturnAcceptedOrSyncing => 4,
            Self::StageBegin(_) => 5,
            Self::StageCommitQueue(_) => 6,
            Self::StageRollback(_) => 7,
            Self::ReturnValid(_) => 8,
            Self::ConsumeDeferredFlushError => 9,
            Self::PersistInstallLayer => 10,
            Self::PersistFlushHeaders => 11,
            Self::PersistFlushFail => 12,
            Self::CommitTrieToDisk(_) => 13,
            Self::EvictLayerCache(_) => 14,
            Self::ForkchoiceUpdate(_) => 15,
            Self::StashReplayStart(_) => 16,
            Self::DeepReorgStart(_) => 17,
            Self::DeepReorgStep => 18,
            Self::DeepReorgComplete => 19,
            Self::DeepReorgAbort => 20,
            Self::DeepReorgAbortOnFlushError => 21,
            Self::ReconcileReorgMarker => 22,
            Self::RegenerateCanonicalLayer(_) => 23,
            Self::FlatStateCacheAttach => 24,
            Self::StartCacheFill => 25,
            Self::FinishCacheFill => 26,
            Self::ReadFlatState => 27,
            Self::SigkillCrash => 28,
            Self::Recover => 29,
        }
    }
}

pub const INVALID_BLK: u8 = 4;

#[inline]
const fn bit(b: u8) -> u8 {
    1u8 << b
}

#[inline]
const fn parent_of(b: u8) -> u8 {
    match b {
        0 => 0,
        1 => 0,
        2 => 0,
        3 => 2,
        4 => 0,
        _ => 0,
    }
}

#[inline]
const fn height_of(b: u8) -> u8 {
    match b {
        0 => 0,
        1 => 1,
        2 => 1,
        3 => 2,
        4 => 1,
        _ => 0,
    }
}

#[inline]
const fn ancestors_mask(b: u8) -> u8 {
    match b {
        0 => bit(0),
        1 => bit(0) | bit(1),
        2 => bit(0) | bit(2),
        3 => bit(0) | bit(2) | bit(3),
        4 => bit(0) | bit(4),
        _ => bit(0),
    }
}

#[inline]
const fn is_ancestor(a: u8, b: u8) -> bool {
    (ancestors_mask(b) & bit(a)) != 0
}

#[inline]
const fn is_canonical_in(canon: [u8; 3], b: u8) -> bool {
    if b < 1 || b > 3 {
        return false;
    }
    let h = height_of(b);
    canon[(h - 1) as usize] == b
}

#[inline]
const fn fcu_branch_mask_for(canon: [u8; 3], b: u8) -> u8 {
    if b == 3 && !is_canonical_in(canon, 3) && !is_canonical_in(canon, 2) {
        bit(2) | bit(3)
    } else {
        bit(b)
    }
}

#[inline]
const fn update_canonical(old_canon: [u8; 3], old_head_h: u8, new_head: u8) -> [u8; 3] {
    let nh = height_of(new_head);
    let branch = fcu_branch_mask_for(old_canon, new_head);
    let h1 = if (branch & bit(1)) != 0 {
        1
    } else if (branch & bit(2)) != 0 {
        2
    } else if nh < 1 && 1 <= old_head_h {
        0
    } else {
        old_canon[0]
    };
    let h2 = if (branch & bit(3)) != 0 {
        3
    } else if nh < 2 && 2 <= old_head_h {
        0
    } else {
        old_canon[1]
    };
    let h3 = if nh < 3 && 3 <= old_head_h {
        0
    } else {
        old_canon[2]
    };
    [h1, h2, h3]
}

#[inline]
const fn deep_reorg_pivot(canon: [u8; 3], target: u8) -> u8 {
    if is_canonical_in(canon, target) {
        target
    } else if target == 3 && is_canonical_in(canon, 2) {
        2
    } else {
        0
    }
}

#[inline]
const fn reorg_len(pivot: u8, target: u8) -> u8 {
    height_of(target) - height_of(pivot)
}

#[inline]
const fn next_reorg_block(pivot: u8, target: u8, step: u8) -> u8 {
    match (pivot, target, step) {
        (0, 1, 0) => 1,
        (0, 2, 0) => 2,
        (0, 3, 0) => 2,
        (0, 3, 1) => 3,
        (2, 3, 0) => 3,
        _ => 0,
    }
}

#[inline]
const fn max_flush_watermark(base: u8, blks: u8) -> u8 {
    if (blks & bit(3)) != 0 {
        2
    } else if base < 1 && (blks & (bit(1) | bit(2))) != 0 {
        1
    } else {
        base
    }
}

/// Complete state of `EngineApiAndReorgCoherence.tla` (46 TLA+ variables / 48 Rust fields,
/// packed losslessly in 114 bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EngineApiState {
    pub active_payload: u8,
    pub active_submitted: bool,
    pub persisted_headers: u8,
    pub stashed_markers: u8,
    pub live_stashed: u8,
    pub verified_history: u8,
    pub validated_live: u8,
    pub exec_ready: u8,
    pub response_provenance_valid: bool,

    pub staging_in_flight: u8,
    pub staging_added_buf: bool,
    pub buffered: u8,
    pub pending_trie: u8,
    pub persist_queue: [u8; 2],
    pub persist_len: u8,
    pub worker_flush_pending: u8,
    pub flush_err_pending: bool,
    pub layer_order: [u8; 3],
    pub layer_len: u8,
    pub disk_trie_root: u8,
    pub valid_was_staged: u8,

    pub canonical: [u8; 3],
    pub head_height: u8,
    pub flushed_upto: u8,
    pub buf_flushed_upto: u8,

    pub reorg_in_progress: bool,
    pub reorg_is_overlay: bool,
    pub reorg_target: u8,
    pub reorg_pivot: u8,
    pub marker_pivot: u8,
    pub marker_old_tip: u8,
    pub stash_pivot: u8,
    pub reorg_step: u8,
    pub reorg_overlay_active: bool,
    pub reorg_marker_active: bool,

    pub cache_epoch: u8,
    pub flat_cache_valid: bool,
    pub flat_cache_tip: u8,
    pub flat_cache_slot_val: u8,
    pub flat_cache_epoch: u8,
    pub pending_fill_active: bool,
    pub pending_fill_val: u8,
    pub pending_fill_epoch: u8,
    pub pending_fill_valid: bool,
    pub stale_read_observed: bool,

    pub crashed: bool,
    pub just_recovered: bool,
    pub expected_recovery_head: u8,
}

impl EngineApiState {
    pub const fn init() -> Self {
        Self {
            active_payload: 0,
            active_submitted: false,
            persisted_headers: bit(0),
            stashed_markers: 0,
            live_stashed: 0,
            verified_history: 0,
            validated_live: 0,
            exec_ready: 0,
            response_provenance_valid: true,

            staging_in_flight: 0,
            staging_added_buf: false,
            buffered: 0,
            pending_trie: 0,
            persist_queue: [0, 0],
            persist_len: 0,
            worker_flush_pending: 0,
            flush_err_pending: false,
            layer_order: [0, 0, 0],
            layer_len: 0,
            disk_trie_root: 0,
            valid_was_staged: 0,

            canonical: [0, 0, 0],
            head_height: 0,
            flushed_upto: 0,
            buf_flushed_upto: 0,

            reorg_in_progress: false,
            reorg_is_overlay: false,
            reorg_target: 0,
            reorg_pivot: 0,
            marker_pivot: 0,
            marker_old_tip: 0,
            stash_pivot: 0,
            reorg_step: 0,
            reorg_overlay_active: false,
            reorg_marker_active: false,

            cache_epoch: 0,
            flat_cache_valid: false,
            flat_cache_tip: 0,
            flat_cache_slot_val: 0,
            flat_cache_epoch: 0,
            pending_fill_active: false,
            pending_fill_val: 0,
            pending_fill_epoch: 0,
            pending_fill_valid: false,
            stale_read_observed: false,

            crashed: false,
            just_recovered: false,
            expected_recovery_head: 0,
        }
    }

    /// Pack the full 48-field state losslessly into a `u128` key for fast BFS (114 bits).
    /// Requires `max_epoch <= 15` (4 bits per epoch field, enforced by `run_exhaustive_bfs`).
    #[inline]
    pub const fn pack_u128(&self) -> u128 {
        let mut k: u128 = 0;
        k |= (self.active_payload as u128) & 0x7; // 0..3
        k |= (self.active_submitted as u128) << 3; // 3
        k |= ((self.persisted_headers as u128) & 0xF) << 4; // 4..8
        k |= ((self.stashed_markers as u128) & 0xF) << 8; // 8..12
        k |= (((self.live_stashed >> 2) as u128) & 0x3) << 12; // 12..14
        k |= ((self.verified_history as u128) & 0xF) << 14; // 14..18
        k |= ((self.validated_live as u128) & 0xF) << 18; // 18..22
        k |= ((self.exec_ready as u128) & 0x3) << 22; // 22..24
        k |= (self.response_provenance_valid as u128) << 24; // 24
        k |= ((self.staging_in_flight as u128) & 0x3) << 25; // 25..27
        k |= ((self.buffered as u128) & 0xF) << 27; // 27..31
        k |= ((self.pending_trie as u128) & 0xF) << 31; // 31..35
        k |= ((self.persist_queue[0] as u128) & 0x3) << 35; // 35..37
        k |= ((self.persist_queue[1] as u128) & 0x3) << 37; // 37..39
        k |= ((self.persist_len as u128) & 0x3) << 39; // 39..41
        k |= ((self.worker_flush_pending as u128) & 0x3) << 41; // 41..43
        k |= (self.flush_err_pending as u128) << 43; // 43
        k |= ((self.layer_order[0] as u128) & 0x3) << 44; // 44..46
        k |= ((self.layer_order[1] as u128) & 0x3) << 46; // 46..48
        k |= ((self.disk_trie_root as u128) & 0x3) << 48; // 48..50
        k |= ((self.valid_was_staged as u128) & 0x1F) << 50; // 50..55
        k |= ((self.canonical[0] as u128) & 0x3) << 55; // 55..57
        k |= ((self.canonical[1] as u128) & 0x3) << 57; // 57..59
        k |= ((self.canonical[2] as u128) & 0x3) << 59; // 59..61
        k |= ((self.head_height as u128) & 0x3) << 61; // 61..63
        k |= ((self.flushed_upto as u128) & 0x3) << 63; // 63..65
        k |= ((self.buf_flushed_upto as u128) & 0x3) << 65; // 65..67
        k |= (self.reorg_in_progress as u128) << 67; // 67
        k |= ((self.reorg_target as u128) & 0x3) << 68; // 68..70
        k |= ((self.reorg_pivot as u128) & 0x3) << 70; // 70..72
        k |= ((self.reorg_step as u128) & 0x3) << 72; // 72..74
        k |= (self.reorg_overlay_active as u128) << 74; // 74
        k |= (self.reorg_marker_active as u128) << 75; // 75
        k |= ((self.cache_epoch as u128) & 0xF) << 76; // 76..80
        k |= (self.flat_cache_valid as u128) << 80; // 80
        k |= ((self.flat_cache_tip as u128) & 0x3) << 81; // 81..83
        k |= ((self.flat_cache_slot_val as u128) & 0x3) << 83; // 83..85
        k |= ((self.flat_cache_epoch as u128) & 0xF) << 85; // 85..89
        k |= (self.pending_fill_active as u128) << 89; // 89
        k |= ((self.pending_fill_val as u128) & 0x3) << 90; // 90..92
        k |= ((self.pending_fill_epoch as u128) & 0xF) << 92; // 92..96
        k |= (self.pending_fill_valid as u128) << 96; // 96
        k |= (self.stale_read_observed as u128) << 97; // 97
        k |= (self.crashed as u128) << 98; // 98
        k |= (self.just_recovered as u128) << 99; // 99
        k |= ((self.expected_recovery_head as u128) & 0x3) << 100; // 100..102
        k |= (self.staging_added_buf as u128) << 102; // 102
        k |= ((self.layer_order[2] as u128) & 0x3) << 103; // 103..105
        k |= ((self.layer_len as u128) & 0x3) << 105; // 105..107
        k |= (self.reorg_is_overlay as u128) << 107; // 107
        k |= ((self.stash_pivot as u128) & 0x3) << 108; // 108..110
        k |= ((self.marker_pivot as u128) & 0x3) << 110; // 110..112
        k |= ((self.marker_old_tip as u128) & 0x3) << 112; // 112..114
        k
    }

    #[inline]
    pub const fn canon_head(&self) -> u8 {
        if self.head_height == 0 {
            0
        } else {
            self.canonical[(self.head_height - 1) as usize]
        }
    }

    #[inline]
    pub const fn in_canonical_map(&self, b: u8) -> bool {
        self.canonical[0] == b || self.canonical[1] == b || self.canonical[2] == b
    }

    #[inline]
    pub const fn canonical_map_mask(canon: [u8; 3]) -> u8 {
        let mut mask = 0u8;
        if canon[0] != 0 {
            mask |= bit(canon[0]);
        }
        if canon[1] != 0 {
            mask |= bit(canon[1]);
        }
        if canon[2] != 0 {
            mask |= bit(canon[2]);
        }
        mask
    }

    #[inline]
    pub const fn block_validated(&self, b: u8) -> bool {
        b == 0 || self.in_canonical_map(b) || (self.validated_live & bit(b)) != 0
    }

    #[inline]
    pub const fn in_queue(&self, b: u8) -> bool {
        (self.persist_len >= 1 && self.persist_queue[0] == b)
            || (self.persist_len >= 2 && self.persist_queue[1] == b)
    }

    /// Independent relational crash-time durable head oracle (highest `h <= min(head_height, flushed_upto)`
    /// whose canonical block has a persisted header on disk).
    #[inline]
    pub const fn crash_time_durable_head_oracle(&self) -> u8 {
        let mut best_h = 0u8;
        let mut h = 1u8;
        while h <= self.head_height {
            if h <= self.flushed_upto
                && (self.persisted_headers & bit(self.canonical[(h - 1) as usize])) != 0
            {
                best_h = h;
            }
            h += 1;
        }
        if best_h == 0 {
            0
        } else {
            self.canonical[(best_h - 1) as usize]
        }
    }

    /// Imperative startup durable head walk matching `store.rs:12301-12316`: starts at
    /// `min(flushed_upto, head_height)` and decrements until `load_block_header(head)` hits.
    #[inline]
    pub const fn walk_durable_head(&self) -> u8 {
        let start = if self.flushed_upto < self.head_height {
            self.flushed_upto
        } else {
            self.head_height
        };
        if start >= 2 && (self.persisted_headers & bit(self.canonical[1])) != 0 {
            self.canonical[1]
        } else if start >= 1 && (self.persisted_headers & bit(self.canonical[0])) != 0 {
            self.canonical[0]
        } else {
            0
        }
    }

    #[inline]
    pub const fn has_layer(&self, b: u8) -> bool {
        let mut i = 0usize;
        while i < self.layer_len as usize {
            if self.layer_order[i] == b {
                return true;
            }
            i += 1;
        }
        false
    }

    #[inline]
    pub const fn layer_mask(&self) -> u8 {
        let mut mask = 0u8;
        let mut i = 0usize;
        while i < self.layer_len as usize {
            mask |= bit(self.layer_order[i]);
            i += 1;
        }
        mask
    }

    #[inline]
    pub const fn layer_slice(&self) -> &[u8] {
        // Safe constant-bound slice via split_at
        self.layer_order.split_at(self.layer_len as usize).0
    }

    #[inline]
    pub const fn layer_base(&self, b: u8) -> bool {
        b == self.disk_trie_root || (self.reorg_overlay_active && b == self.reorg_pivot)
    }

    #[inline]
    pub const fn materialized(&self, b: u8) -> bool {
        match b {
            0 => self.layer_base(0),
            1 => self.layer_base(1) || (self.has_layer(1) && self.layer_base(0)),
            2 => self.layer_base(2) || (self.has_layer(2) && self.layer_base(0)),
            3 => {
                self.layer_base(3)
                    || (self.has_layer(3)
                        && (self.layer_base(2) || (self.has_layer(2) && self.layer_base(0))))
            }
            _ => false,
        }
    }

    #[inline]
    pub const fn journal_matches_canonical(&self, pivot: u8, disk: u8) -> bool {
        let range = ancestors_mask(disk) & !ancestors_mask(pivot);
        let mut k = 1u8;
        while k <= 3 {
            if (range & bit(k)) != 0 {
                let c = self.canonical[(height_of(k) - 1) as usize];
                if c != 0 && c != k {
                    return false;
                }
            }
            k += 1;
        }
        true
    }

    #[inline]
    pub const fn pending_or_materialized(&self, b: u8) -> bool {
        self.materialized(b)
            || ((b >= 1 && b <= 3)
                && (self.pending_trie & bit(b)) != 0
                && self.in_queue(b)
                && self.materialized(parent_of(b)))
    }

    #[inline]
    pub const fn has_block_data(&self, b: u8) -> bool {
        ((self.persisted_headers | self.buffered) & bit(b)) != 0
    }

    #[inline]
    pub const fn anchored_to_base(&self, b: u8) -> bool {
        match b {
            0 => self.layer_base(0),
            1 => self.pending_or_materialized(1) || (self.has_block_data(1) && self.layer_base(0)),
            2 => self.pending_or_materialized(2) || (self.has_block_data(2) && self.layer_base(0)),
            3 => {
                self.pending_or_materialized(3)
                    || (self.has_block_data(3)
                        && (self.pending_or_materialized(2)
                            || (self.has_block_data(2) && self.layer_base(0))))
            }
            _ => false,
        }
    }

    #[inline]
    pub const fn fcu_link_block(&self, b: u8) -> u8 {
        if b == 3 && !is_canonical_in(self.canonical, 3) && !is_canonical_in(self.canonical, 2) {
            2
        } else {
            b
        }
    }

    #[inline]
    pub const fn fcu_branch_mask(&self, b: u8) -> u8 {
        fcu_branch_mask_for(self.canonical, b)
    }

    #[inline]
    pub const fn shallow_fcu_ready(&self, b: u8) -> bool {
        let link = self.fcu_link_block(b);
        if !self.materialized(link) || (self.pending_trie & bit(link)) != 0 {
            return false;
        }
        let branch = self.fcu_branch_mask(b);
        (branch & (self.persisted_headers | self.buffered)) == branch
            && (branch & self.live_stashed) == 0
    }

    #[inline]
    pub const fn parent_executable(&self, p: u8) -> bool {
        self.materialized(p) && (self.pending_trie & bit(p)) == 0 && self.block_validated(p)
    }

    #[inline]
    pub const fn parent_unavailable(&self, p: u8) -> bool {
        (self.pending_trie & bit(p)) == 0 && !(self.materialized(p) && self.block_validated(p))
    }

    #[inline]
    pub const fn can_return_valid(&self, b: u8) -> bool {
        if b < 1 || b > 3 || self.staging_in_flight == b {
            return false;
        }
        let materialized_validated = self.has_block_data(b)
            && self.materialized(b)
            && (self.pending_trie & bit(b)) == 0
            && self.block_validated(b);
        let canonical_fallback = self.has_block_data(b)
            && is_canonical_in(self.canonical, b)
            && (self.pending_trie & bit(b)) == 0
            && self.parent_unavailable(parent_of(b));
        self.active_submitted || materialized_validated || canonical_fallback
    }

    #[inline]
    pub const fn can_execute(&self, b: u8) -> bool {
        if b < 1 || b > 3 || self.active_submitted {
            return false;
        }
        let bm = bit(b);
        self.exec_ready == 0
            && self.staging_in_flight == 0
            && (self.pending_trie & bm) == 0
            && !(self.has_block_data(b) && self.materialized(b) && self.block_validated(b))
            && self.parent_executable(parent_of(b))
    }

    #[inline]
    pub const fn reconcile_layer_ready(&self) -> bool {
        if !self.reorg_overlay_active {
            return false;
        }
        let pivot_h = height_of(self.reorg_pivot);
        if self.head_height <= pivot_h {
            return false;
        }
        let b = self.canonical[pivot_h as usize];
        let bm = bit(b);
        self.has_layer(b)
            && parent_of(b) == self.reorg_pivot
            && (self.persisted_headers & bm) != 0
            && (self.live_stashed & bm) == 0
            && (self.stashed_markers & bm) == 0
            && height_of(b) <= self.flushed_upto
    }

    #[inline]
    const fn next_epoch(&self, max_epoch: u8) -> u8 {
        if self.cache_epoch < max_epoch {
            self.cache_epoch + 1
        } else {
            self.cache_epoch
        }
    }

    #[inline]
    const fn next_pending_fill_valid(&self, max_epoch: u8) -> bool {
        if self.cache_epoch < max_epoch {
            self.pending_fill_valid
        } else {
            false
        }
    }

    #[inline]
    fn clear_recovery_snapshot(&mut self) {
        self.just_recovered = false;
        self.expected_recovery_head = 0;
    }

    #[inline]
    const fn remove_layer(order: [u8; 3], len: u8, target: u8) -> ([u8; 3], u8) {
        let mut out = [0u8; 3];
        let mut out_len = 0usize;
        let mut i = 0usize;
        while i < len as usize {
            let v = order[i];
            if v != target {
                out[out_len] = v;
                out_len += 1;
            }
            i += 1;
        }
        (out, out_len as u8)
    }

    #[inline]
    const fn insert_layer(&self, b: u8) -> ([u8; 3], u8) {
        if self.has_layer(b) {
            (self.layer_order, self.layer_len)
        } else {
            let mut out = self.layer_order;
            let len = self.layer_len;
            out[len as usize] = b;
            (out, len + 1)
        }
    }

    #[inline]
    const fn commit_prune_layers(order: [u8; 3], len: u8, committed: u8) -> ([u8; 3], u8) {
        let anc = ancestors_mask(committed);
        let mut out = [0u8; 3];
        let mut out_len = 0usize;
        let mut seen = false;
        let mut i = 0usize;
        while i < len as usize {
            let v = order[i];
            if seen {
                if (anc & bit(v)) == 0 {
                    out[out_len] = v;
                    out_len += 1;
                }
            } else if v == committed {
                seen = true;
            }
            i += 1;
        }
        (out, out_len as u8)
    }

    /// Apply a single action if enabled, returning `Some(next_state)` or `None` if disabled.
    pub fn step(&self, action: EngineApiAction, max_epoch: u8) -> Option<Self> {
        let mut next = *self;
        match action {
            EngineApiAction::NewPayloadArrive(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || !(1..=4).contains(&b)
                    || self.active_payload != 0
                    || self.exec_ready != 0
                    || self.staging_in_flight != 0
                {
                    return None;
                }
                next.active_payload = b;
                next.active_submitted = false;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::StashUnvalidatedHeader(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || !self.materialized(self.canon_head())
                    || self.active_payload != 0
                    || self.exec_ready != 0
                    || self.staging_in_flight != 0
                    || b != 2
                {
                    return None;
                }
                let bm = bit(b);
                if (self.persisted_headers & bm) != 0
                    || (self.buffered & bm) != 0
                    || self.has_layer(b)
                    || self.block_validated(b)
                {
                    return None;
                }
                next.persisted_headers |= bm;
                next.stashed_markers |= bm;
                next.live_stashed |= bm;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ExecuteAndVerify(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || !(1..=3).contains(&b)
                    || self.active_payload != b
                    || !self.can_execute(b)
                {
                    return None;
                }
                let bm = bit(b);
                next.verified_history |= bm;
                next.exec_ready = b;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::RejectInvalidPayload(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || b != INVALID_BLK
                    || self.active_payload != b
                {
                    return None;
                }
                next.active_payload = 0;
                next.active_submitted = false;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ReturnAcceptedOrSyncing => {
                let b = self.active_payload;
                if self.crashed
                    || self.reorg_in_progress
                    || !(1..=3).contains(&b)
                    || self.active_submitted
                    || self.exec_ready != 0
                    || self.staging_in_flight != 0
                    || (self.pending_trie & bit(parent_of(b))) != 0
                    || (self.has_block_data(b) && (self.pending_trie & bit(b)) != 0)
                    || self.can_execute(b)
                    || self.can_return_valid(b)
                {
                    return None;
                }
                let bm = bit(b);
                if (b == 2 || b == 3)
                    && !is_canonical_in(self.canonical, b)
                    && self.has_block_data(parent_of(b))
                    && self.parent_unavailable(parent_of(b))
                {
                    next.persisted_headers |= bm;
                    if !self.block_validated(b) {
                        next.stashed_markers |= bm;
                        next.live_stashed |= bm;
                    }
                }
                next.active_payload = 0;
                next.active_submitted = false;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::StageBegin(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || self.flush_err_pending
                    || !(1..=3).contains(&b)
                    || self.exec_ready != b
                    || self.staging_in_flight != 0
                {
                    return None;
                }
                let bm = bit(b);
                if (self.pending_trie & bm) != 0 {
                    return None;
                }
                next.staging_in_flight = b;
                next.staging_added_buf = (self.buffered & bm) == 0;
                next.pending_trie |= bm;
                next.buffered |= bm;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::StageCommitQueue(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || !(1..=3).contains(&b)
                    || self.staging_in_flight != b
                    || self.persist_len >= 2
                    || self.in_queue(b)
                {
                    return None;
                }
                let bm = bit(b);
                next.staging_in_flight = 0;
                next.staging_added_buf = false;
                next.exec_ready = 0;
                next.active_submitted = true;
                next.persist_queue[self.persist_len as usize] = b;
                next.persist_len += 1;
                next.valid_was_staged |= bm;
                if self.flat_cache_valid
                    && self.flat_cache_tip == parent_of(b)
                    && self.flat_cache_epoch == self.cache_epoch
                {
                    let ne = self.next_epoch(max_epoch);
                    next.cache_epoch = ne;
                    next.flat_cache_tip = b;
                    next.flat_cache_slot_val = b;
                    next.flat_cache_epoch = ne;
                    next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                }
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::StageRollback(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || !(1..=3).contains(&b)
                    || self.staging_in_flight != b
                {
                    return None;
                }
                let bm = bit(b);
                next.staging_in_flight = 0;
                next.staging_added_buf = false;
                next.exec_ready = 0;
                next.active_payload = 0;
                next.active_submitted = false;
                if self.staging_added_buf {
                    next.buffered &= !bm;
                }
                next.pending_trie &= !bm;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ReturnValid(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || !(1..=3).contains(&b)
                    || self.active_payload != b
                    || self.staging_in_flight == b
                {
                    return None;
                }
                let bm = bit(b);
                let materialized_validated = self.has_block_data(b)
                    && self.materialized(b)
                    && (self.pending_trie & bm) == 0
                    && self.block_validated(b);
                let canonical_fallback = self.has_block_data(b)
                    && is_canonical_in(self.canonical, b)
                    && (self.pending_trie & bm) == 0
                    && self.parent_unavailable(parent_of(b));
                if !self.active_submitted && !materialized_validated && !canonical_fallback {
                    return None;
                }
                next.response_provenance_valid = self.response_provenance_valid
                    && self.can_return_valid(b)
                    && (self.verified_history & bm) != 0
                    && (self.valid_was_staged & bm) != 0
                    && b != INVALID_BLK;
                next.active_payload = 0;
                next.active_submitted = false;
                next.exec_ready = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ConsumeDeferredFlushError => {
                if self.crashed
                    || self.reorg_in_progress
                    || !self.flush_err_pending
                    || self.staging_in_flight != 0
                {
                    return None;
                }
                next.flush_err_pending = false;
                if self.exec_ready != 0 {
                    next.exec_ready = 0;
                    next.active_payload = 0;
                    next.active_submitted = false;
                }
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::PersistInstallLayer => {
                if self.crashed || self.worker_flush_pending != 0 || self.persist_len == 0 {
                    return None;
                }
                let b = self.persist_queue[0];
                let bm = bit(b);
                let (new_order, new_len) = self.insert_layer(b);
                next.layer_order = new_order;
                next.layer_len = new_len;
                next.validated_live |= bm;
                next.live_stashed &= !bm;
                next.pending_trie &= !bm;
                next.persist_queue[0] = if self.persist_len == 2 {
                    self.persist_queue[1]
                } else {
                    0
                };
                next.persist_queue[1] = 0;
                next.persist_len -= 1;
                next.worker_flush_pending =
                    if ((self.live_stashed | self.stashed_markers) & bm) != 0 {
                        b
                    } else {
                        1
                    };
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::PersistFlushHeaders => {
                if self.crashed || self.worker_flush_pending == 0 {
                    return None;
                }
                let extra_clear =
                    if self.worker_flush_pending == 2 || self.worker_flush_pending == 3 {
                        bit(self.worker_flush_pending)
                    } else {
                        0
                    };
                if self.buffered != 0 {
                    let new_flushed = max_flush_watermark(self.buf_flushed_upto, self.buffered);
                    next.persisted_headers |= self.buffered;
                    next.stashed_markers &= !(self.buffered | extra_clear);
                    next.valid_was_staged |= self.buffered;
                    next.buffered = 0;
                    next.staging_added_buf = false;
                    next.flushed_upto = new_flushed;
                    next.buf_flushed_upto = new_flushed;
                } else {
                    next.stashed_markers &= !extra_clear;
                }
                next.worker_flush_pending = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::PersistFlushFail => {
                if self.crashed || self.worker_flush_pending == 0 || self.buffered == 0 {
                    return None;
                }
                next.worker_flush_pending = 0;
                next.flush_err_pending = true;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::CommitTrieToDisk(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || self.reorg_marker_active
                    || self.worker_flush_pending != 0
                    || !(1..=3).contains(&b)
                {
                    return None;
                }
                let bm = bit(b);
                if (ancestors_mask(self.canon_head()) & bm) == 0
                    || !self.has_layer(b)
                    || (self.persisted_headers & bm) == 0
                    || (self.live_stashed & bm) != 0
                    || (self.stashed_markers & bm) != 0
                    || height_of(b) > self.flushed_upto
                    || parent_of(b) != self.disk_trie_root
                {
                    return None;
                }
                next.disk_trie_root = b;
                let (new_order, new_len) =
                    Self::commit_prune_layers(self.layer_order, self.layer_len, b);
                next.layer_order = new_order;
                next.layer_len = new_len;
                next.reorg_overlay_active = false;
                next.reorg_pivot = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::EvictLayerCache(b) => {
                if self.crashed || self.reorg_in_progress || !(1..=3).contains(&b) {
                    return None;
                }
                let bm = bit(b);
                if !self.has_layer(b) || (ancestors_mask(self.canon_head()) & bm) != 0 {
                    return None;
                }
                let has_child_in_cache = (1u8..=3).any(|c| self.has_layer(c) && parent_of(c) == b);
                if has_child_in_cache {
                    return None;
                }
                let (new_order, new_len) = Self::remove_layer(self.layer_order, self.layer_len, b);
                next.layer_order = new_order;
                next.layer_len = new_len;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ForkchoiceUpdate(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || self.active_payload != 0
                    || !(1..=3).contains(&b)
                    || b == self.canon_head()
                    || self.staging_in_flight == b
                {
                    return None;
                }
                if !self.shallow_fcu_ready(b) {
                    return None;
                }
                next.canonical = update_canonical(self.canonical, self.head_height, b);
                next.head_height = height_of(b);
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::StashReplayStart(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || self.active_payload != 0
                    || self.exec_ready != 0
                    || self.staging_in_flight != 0
                    || !(b == 2 || b == 3)
                    || is_canonical_in(self.canonical, b)
                {
                    return None;
                }
                let pivot = deep_reorg_pivot(self.canonical, b);
                let suffix = ancestors_mask(b) & !ancestors_mask(pivot);
                if height_of(self.disk_trie_root) > height_of(pivot)
                    || !self.materialized(pivot)
                    || (self.pending_trie & bit(pivot)) != 0
                    || !self.block_validated(pivot)
                    || (suffix & (self.persisted_headers | self.buffered)) != suffix
                    || (suffix & self.live_stashed) == 0
                {
                    return None;
                }
                next.reorg_in_progress = true;
                next.reorg_is_overlay = false;
                next.reorg_target = b;
                next.stash_pivot = pivot;
                next.reorg_step = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::DeepReorgStart(t) => {
                if self.crashed
                    || self.reorg_in_progress
                    || self.flush_err_pending
                    || self.active_payload != 0
                    || !(1..=3).contains(&t)
                    || self.shallow_fcu_ready(t)
                    || self.persist_len != 0
                    || self.worker_flush_pending != 0
                    || self.staging_in_flight != 0
                    || self.pending_trie != 0
                {
                    return None;
                }
                let pivot = deep_reorg_pivot(self.canonical, t);
                if height_of(self.disk_trie_root) <= height_of(pivot)
                    || !is_ancestor(pivot, self.disk_trie_root)
                    || !self.journal_matches_canonical(pivot, self.disk_trie_root)
                {
                    return None;
                }
                let target_anc = ancestors_mask(t);
                if (target_anc & (self.persisted_headers | self.buffered)) != target_anc {
                    return None;
                }
                let ne = self.next_epoch(max_epoch);
                next.reorg_in_progress = true;
                next.reorg_is_overlay = true;
                next.reorg_target = t;
                next.reorg_pivot = pivot;
                next.stash_pivot = 0;
                next.reorg_step = 0;
                next.reorg_overlay_active = true;
                next.layer_order = [0, 0, 0];
                next.layer_len = 0;
                next.validated_live = 0;
                next.active_payload = 0;
                next.active_submitted = false;
                next.exec_ready = 0;
                next.cache_epoch = ne;
                next.flat_cache_valid = false;
                next.flat_cache_tip = 0;
                next.flat_cache_slot_val = 0;
                next.flat_cache_epoch = ne;
                next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::DeepReorgStep => {
                let cur_pivot = if self.reorg_is_overlay {
                    self.reorg_pivot
                } else {
                    self.stash_pivot
                };
                if self.crashed
                    || !self.reorg_in_progress
                    || self.flush_err_pending
                    || self.reorg_step >= reorg_len(cur_pivot, self.reorg_target)
                {
                    return None;
                }
                let nb = next_reorg_block(cur_pivot, self.reorg_target, self.reorg_step);
                let nbm = bit(nb);
                let p = parent_of(nb);
                if !self.materialized(p)
                    || (self.pending_trie & bit(p)) != 0
                    || self.persist_len >= 2
                    || (self.pending_trie & nbm) != 0
                    || self.in_queue(nb)
                {
                    return None;
                }
                next.verified_history |= nbm;
                next.valid_was_staged |= nbm;
                next.buffered |= nbm;
                next.pending_trie |= nbm;
                next.persist_queue[self.persist_len as usize] = nb;
                next.persist_len += 1;
                next.reorg_step += 1;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::DeepReorgComplete => {
                let cur_pivot = if self.reorg_is_overlay {
                    self.reorg_pivot
                } else {
                    self.stash_pivot
                };
                if self.crashed
                    || !self.reorg_in_progress
                    || self.reorg_step != reorg_len(cur_pivot, self.reorg_target)
                    || !self.pending_or_materialized(self.reorg_target)
                {
                    return None;
                }
                let target = self.reorg_target;
                next.canonical = update_canonical(self.canonical, self.head_height, target);
                next.head_height = height_of(target);
                next.reorg_in_progress = false;
                next.reorg_is_overlay = false;
                next.reorg_target = 0;
                next.stash_pivot = 0;
                next.reorg_step = 0;
                if self.reorg_is_overlay {
                    next.reorg_overlay_active = true;
                    next.reorg_marker_active = true;
                    next.marker_pivot = self.reorg_pivot;
                    next.marker_old_tip = self.disk_trie_root;
                    let pivot_h = height_of(self.reorg_pivot);
                    if next.flushed_upto < pivot_h {
                        next.flushed_upto = pivot_h;
                    }
                    if next.buf_flushed_upto < pivot_h {
                        next.buf_flushed_upto = pivot_h;
                    }
                }
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::DeepReorgAbort => {
                if self.crashed || !self.reorg_in_progress {
                    return None;
                }
                if self.reorg_is_overlay
                    && (self.flush_err_pending
                        || self.persist_len != 0
                        || self.worker_flush_pending != 0
                        || self.pending_trie != 0)
                {
                    return None;
                }
                next.reorg_in_progress = false;
                next.reorg_is_overlay = false;
                next.reorg_target = 0;
                next.stash_pivot = 0;
                next.reorg_step = 0;
                if self.reorg_is_overlay {
                    let ne = self.next_epoch(max_epoch);
                    if self.reorg_marker_active
                        && !is_ancestor(self.disk_trie_root, self.canon_head())
                    {
                        next.reorg_overlay_active = true;
                        next.reorg_pivot = self.marker_pivot;
                    } else {
                        next.reorg_overlay_active = false;
                        next.reorg_pivot = 0;
                    }
                    next.layer_order = [0, 0, 0];
                    next.layer_len = 0;
                    next.validated_live = 0;
                    next.cache_epoch = ne;
                    next.flat_cache_valid = false;
                    next.flat_cache_tip = 0;
                    next.flat_cache_slot_val = 0;
                    next.flat_cache_epoch = ne;
                    next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                }
                next.active_payload = 0;
                next.active_submitted = false;
                next.exec_ready = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::DeepReorgAbortOnFlushError => {
                if self.crashed || !self.reorg_in_progress || !self.flush_err_pending {
                    return None;
                }
                if self.reorg_is_overlay {
                    if self.persist_len != 0
                        || self.worker_flush_pending != 0
                        || self.pending_trie != 0
                    {
                        return None;
                    }
                } else if self.reorg_step >= reorg_len(self.stash_pivot, self.reorg_target) {
                    return None;
                }
                next.flush_err_pending = false;
                next.reorg_in_progress = false;
                next.reorg_is_overlay = false;
                next.reorg_target = 0;
                next.stash_pivot = 0;
                next.reorg_step = 0;
                if self.reorg_is_overlay {
                    let ne = self.next_epoch(max_epoch);
                    if self.reorg_marker_active
                        && !is_ancestor(self.disk_trie_root, self.canon_head())
                    {
                        next.reorg_overlay_active = true;
                        next.reorg_pivot = self.marker_pivot;
                    } else {
                        next.reorg_overlay_active = false;
                        next.reorg_pivot = 0;
                    }
                    next.layer_order = [0, 0, 0];
                    next.layer_len = 0;
                    next.validated_live = 0;
                    next.cache_epoch = ne;
                    next.flat_cache_valid = false;
                    next.flat_cache_tip = 0;
                    next.flat_cache_slot_val = 0;
                    next.flat_cache_epoch = ne;
                    next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                }
                next.active_payload = 0;
                next.active_submitted = false;
                next.exec_ready = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ReconcileReorgMarker => {
                if self.crashed
                    || self.reorg_in_progress
                    || !self.reorg_marker_active
                    || self.worker_flush_pending != 0
                {
                    return None;
                }
                let commit_blk = if self.reconcile_layer_ready() {
                    self.canonical[height_of(self.reorg_pivot) as usize]
                } else {
                    let head = self.canon_head();
                    let disk_h = height_of(self.disk_trie_root);
                    if !is_ancestor(self.disk_trie_root, head) || self.head_height <= disk_h {
                        return None;
                    }
                    let b = self.canonical[disk_h as usize];
                    let bm = bit(b);
                    if !self.has_layer(b)
                        || parent_of(b) != self.disk_trie_root
                        || (self.reorg_overlay_active && parent_of(b) == self.reorg_pivot)
                        || (self.persisted_headers & bm) == 0
                        || (self.live_stashed & bm) != 0
                        || (self.stashed_markers & bm) != 0
                        || height_of(b) > self.flushed_upto
                    {
                        return None;
                    }
                    b
                };
                next.disk_trie_root = commit_blk;
                let (new_order, new_len) =
                    Self::commit_prune_layers(self.layer_order, self.layer_len, commit_blk);
                next.layer_order = new_order;
                next.layer_len = new_len;
                next.reorg_marker_active = false;
                next.marker_pivot = 0;
                next.marker_old_tip = 0;
                next.reorg_overlay_active = false;
                next.reorg_pivot = 0;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::RegenerateCanonicalLayer(b) => {
                if self.crashed
                    || self.reorg_in_progress
                    || self.active_payload != 0
                    || !(1..=3).contains(&b)
                {
                    return None;
                }
                let bm = bit(b);
                if (ancestors_mask(self.canon_head()) & bm) == 0
                    || (self.pending_trie & bm) != 0
                    || self.in_queue(b)
                    || (self.live_stashed & bm) != 0
                    || self.materialized(b)
                    || !self.materialized(parent_of(b))
                {
                    return None;
                }
                let (new_order, new_len) = self.insert_layer(b);
                next.layer_order = new_order;
                next.layer_len = new_len;
                next.validated_live |= bm;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::FlatStateCacheAttach => {
                let head = self.canon_head();
                if self.crashed
                    || self.reorg_in_progress
                    || self.active_payload != 0
                    || !self.materialized(head)
                    || (self.flat_cache_valid && self.flat_cache_tip == head)
                {
                    return None;
                }
                if self.flat_cache_valid {
                    let ne = self.next_epoch(max_epoch);
                    next.cache_epoch = ne;
                    next.flat_cache_valid = true;
                    next.flat_cache_tip = head;
                    next.flat_cache_slot_val = head;
                    next.flat_cache_epoch = ne;
                    next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                } else {
                    next.flat_cache_valid = true;
                    next.flat_cache_tip = head;
                    next.flat_cache_slot_val = head;
                    next.flat_cache_epoch = self.cache_epoch;
                }
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::StartCacheFill => {
                let head = self.canon_head();
                if self.crashed
                    || self.reorg_in_progress
                    || self.active_payload != 0
                    || !self.flat_cache_valid
                    || self.flat_cache_tip != head
                    || self.flat_cache_epoch != self.cache_epoch
                    || self.pending_fill_active
                {
                    return None;
                }
                next.pending_fill_active = true;
                next.pending_fill_val = self.flat_cache_slot_val;
                next.pending_fill_epoch = self.cache_epoch;
                next.pending_fill_valid = true;
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::FinishCacheFill => {
                if self.crashed || !self.pending_fill_active {
                    return None;
                }
                next.pending_fill_active = false;
                next.pending_fill_val = 0;
                next.pending_fill_epoch = 0;
                next.pending_fill_valid = false;
                if self.flat_cache_valid
                    && self.pending_fill_epoch == self.cache_epoch
                    && self.pending_fill_valid
                {
                    next.flat_cache_slot_val = self.pending_fill_val;
                }
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::ReadFlatState => {
                let head = self.canon_head();
                if self.crashed
                    || self.reorg_in_progress
                    || !self.flat_cache_valid
                    || self.flat_cache_tip != head
                {
                    return None;
                }
                if self.flat_cache_slot_val != head || self.flat_cache_epoch != self.cache_epoch {
                    next.stale_read_observed = true;
                }
                next.clear_recovery_snapshot();
                Some(next)
            }
            EngineApiAction::SigkillCrash => {
                if self.crashed {
                    return None;
                }
                next.crashed = true;
                next.expected_recovery_head = self.crash_time_durable_head_oracle();
                next.just_recovered = false;
                next.active_payload = 0;
                next.active_submitted = false;
                next.live_stashed = 0;
                next.exec_ready = 0;
                next.staging_in_flight = 0;
                next.staging_added_buf = false;
                next.validated_live = 0;
                next.buffered = 0;
                next.pending_trie = 0;
                next.persist_queue = [0, 0];
                next.persist_len = 0;
                next.worker_flush_pending = 0;
                next.flush_err_pending = false;
                next.layer_order = [0, 0, 0];
                next.layer_len = 0;
                next.buf_flushed_upto = 0;
                next.reorg_in_progress = false;
                next.reorg_is_overlay = false;
                next.reorg_target = 0;
                next.stash_pivot = 0;
                next.reorg_step = 0;
                next.reorg_overlay_active = false;
                next.reorg_pivot = 0;
                next.flat_cache_valid = false;
                next.flat_cache_tip = 0;
                next.flat_cache_slot_val = 0;
                next.pending_fill_active = false;
                next.pending_fill_val = 0;
                next.pending_fill_epoch = 0;
                next.pending_fill_valid = false;
                Some(next)
            }
            EngineApiAction::Recover => {
                if !self.crashed {
                    return None;
                }
                let rec_head = self.walk_durable_head();
                let rec_h = height_of(rec_head);
                let new_canon = [
                    if rec_h >= 1 { self.canonical[0] } else { 0 },
                    if rec_h >= 2 { self.canonical[1] } else { 0 },
                    0,
                ];
                let ne = self.next_epoch(max_epoch);
                next.canonical = new_canon;
                next.head_height = rec_h;
                next.flushed_upto = rec_h;
                next.buf_flushed_upto = self.flushed_upto;
                next.live_stashed = self.stashed_markers & !Self::canonical_map_mask(new_canon);
                next.crashed = false;
                next.just_recovered = true;
                let marker_valid = self.reorg_marker_active
                    && self.marker_old_tip == self.disk_trie_root
                    && (self.marker_pivot == 0 || is_canonical_in(new_canon, self.marker_pivot));
                next.reorg_overlay_active = marker_valid;
                next.reorg_pivot = if marker_valid { self.marker_pivot } else { 0 };
                next.layer_order = [0, 0, 0];
                next.layer_len = 0;
                next.validated_live = 0;
                next.cache_epoch = ne;
                next.flat_cache_valid = false;
                next.flat_cache_tip = 0;
                next.flat_cache_slot_val = 0;
                next.flat_cache_epoch = ne;
                // NOTE: `expected_recovery_head` is preserved for independent verification!
                Some(next)
            }
        }
    }

    pub fn check_type_ok(&self, max_epoch: u8) -> bool {
        let valid_blks_mask = bit(1) | bit(2) | bit(3);
        let non_gen_mask = bit(1) | bit(2) | bit(3) | bit(4);
        let valid_or_gen_mask = bit(0) | valid_blks_mask;
        let stashable_mask = bit(2) | bit(3);
        let canon_ok = matches!(
            self.canonical,
            [0, 0, 0] | [1, 0, 0] | [2, 0, 0] | [2, 3, 0] | [1, 3, 0]
        );
        let queue_ok = self.persist_len <= 2
            && (if self.persist_len >= 1 {
                (1..=3).contains(&self.persist_queue[0])
            } else {
                self.persist_queue[0] == 0
            })
            && (if self.persist_len >= 2 {
                (1..=3).contains(&self.persist_queue[1])
            } else {
                self.persist_queue[1] == 0
            });
        let layer_ok = self.layer_len <= 3 && {
            let mut seen = 0u8;
            let mut ok = true;
            let mut i = 0usize;
            while i < 3 {
                let v = self.layer_order[i];
                if i < self.layer_len as usize {
                    if !(1..=3).contains(&v) || (seen & bit(v)) != 0 {
                        ok = false;
                    } else {
                        seen |= bit(v);
                    }
                } else if v != 0 {
                    ok = false;
                }
                i += 1;
            }
            ok
        };
        let pivot_ok = (self.reorg_pivot == 0 || self.reorg_pivot == 2)
            && (self.reorg_overlay_active || self.reorg_pivot == 0);
        let marker_pivot_ok = (self.marker_pivot == 0 || self.marker_pivot == 2)
            && self.marker_old_tip <= 3
            && if self.reorg_marker_active {
                (1..=3).contains(&self.marker_old_tip)
                    && is_ancestor(self.marker_pivot, self.marker_old_tip)
                    && self.marker_pivot != self.marker_old_tip
            } else {
                self.marker_pivot == 0 && self.marker_old_tip == 0
            };
        let stash_pivot_ok = (self.stash_pivot == 0 || self.stash_pivot == 2)
            && ((self.reorg_in_progress && !self.reorg_is_overlay) || self.stash_pivot == 0);
        let reorg_mode_ok = (!self.reorg_is_overlay || self.reorg_in_progress)
            && (!self.reorg_is_overlay || self.reorg_overlay_active);
        !(self.active_payload > 4
            || (self.persisted_headers & !valid_or_gen_mask) != 0
            || (self.persisted_headers & bit(0)) == 0
            || (self.stashed_markers & !stashable_mask) != 0
            || (self.stashed_markers & !self.persisted_headers) != 0
            || (self.live_stashed & !stashable_mask) != 0
            || (self.live_stashed & !self.persisted_headers) != 0
            || (self.verified_history & !valid_blks_mask) != 0
            || (self.validated_live & !valid_blks_mask) != 0
            || self.exec_ready > 3
            || self.staging_in_flight > 3
            || (self.staging_in_flight == 0 && self.staging_added_buf)
            || (self.buffered & !valid_blks_mask) != 0
            || (self.pending_trie & !valid_blks_mask) != 0
            || !queue_ok
            || self.worker_flush_pending > 3
            || !layer_ok
            || self.disk_trie_root > 3
            || (self.valid_was_staged & !non_gen_mask) != 0
            || !canon_ok
            || self.head_height > 2
            || self.flushed_upto > 2
            || self.buf_flushed_upto > 2
            || !reorg_mode_ok
            || self.reorg_target > 3
            || !pivot_ok
            || !marker_pivot_ok
            || !stash_pivot_ok
            || self.reorg_step > 2
            || self.cache_epoch > max_epoch
            || self.flat_cache_tip > 3
            || self.flat_cache_slot_val > 3
            || self.flat_cache_epoch > max_epoch
            || self.pending_fill_val > 3
            || self.pending_fill_epoch > max_epoch
            || self.expected_recovery_head > 3)
    }

    pub fn check_never_valid_before_verified_root(&self, _max_epoch: u8) -> bool {
        self.response_provenance_valid
            && (self.verified_history & bit(INVALID_BLK)) == 0
            && (self.valid_was_staged & bit(INVALID_BLK)) == 0
    }

    pub fn check_head_never_advances_past_unverified_block(&self, _max_epoch: u8) -> bool {
        let head = self.canon_head();
        let head_ok = head == 0
            || ((self.verified_history & bit(head)) != 0
                && (self.valid_was_staged & bit(head)) != 0);
        let invalid_in_canon = self.canonical.contains(&INVALID_BLK);
        let mut chain_contiguous = true;
        let mut stashed_not_pending = false;
        let mut h = 1u8;
        while h <= self.head_height {
            let b = self.canonical[(h - 1) as usize];
            if !(1..=3).contains(&b) {
                chain_contiguous = false;
            } else {
                let expected_parent = if h == 1 {
                    0
                } else {
                    self.canonical[(h - 2) as usize]
                };
                if parent_of(b) != expected_parent {
                    chain_contiguous = false;
                }
                if !self.crashed
                    && (self.live_stashed & bit(b)) != 0
                    && (self.pending_trie & bit(b)) == 0
                {
                    stashed_not_pending = true;
                }
            }
            h += 1;
        }
        head_ok && !invalid_in_canon && chain_contiguous && !stashed_not_pending
    }

    pub fn check_head_always_readable(&self, _max_epoch: u8) -> bool {
        if self.crashed || self.reorg_in_progress {
            true
        } else {
            self.anchored_to_base(self.canon_head())
        }
    }

    pub fn check_reorg_never_leaks_stale_state(&self, _max_epoch: u8) -> bool {
        !self.stale_read_observed
            && (self.crashed
                || !self.flat_cache_valid
                || (self.flat_cache_slot_val == self.flat_cache_tip
                    && self.flat_cache_epoch == self.cache_epoch))
    }

    pub fn check_crash_recovers_exact_last_durable_head(&self, _max_epoch: u8) -> bool {
        if !self.just_recovered {
            true
        } else {
            let head = self.canon_head();
            head == self.expected_recovery_head
                && (head == 0 || (self.persisted_headers & bit(head)) != 0)
                && self.flushed_upto == height_of(head)
                && (!self.reorg_marker_active || self.marker_old_tip == self.disk_trie_root)
                && self.reorg_overlay_active == self.reorg_marker_active
                && self.reorg_pivot == self.marker_pivot
        }
    }

    /// Check all 6 independent safety invariants in canonical order.
    pub fn check_invariants(&self, max_epoch: u8) -> Result<(), &'static str> {
        for &(name, pred) in TLA_INVARIANT_CHECKS {
            if !pred(self, max_epoch) {
                return Err(name);
            }
        }
        Ok(())
    }
}

/// All 54 grounded action instances matching `EngineApiAndReorgCoherence.tla` `Next`.
pub const ALL_GROUNDED_ACTIONS: [EngineApiAction; 54] = [
    EngineApiAction::NewPayloadArrive(1),
    EngineApiAction::NewPayloadArrive(2),
    EngineApiAction::NewPayloadArrive(3),
    EngineApiAction::NewPayloadArrive(4),
    EngineApiAction::StashUnvalidatedHeader(2),
    EngineApiAction::ExecuteAndVerify(1),
    EngineApiAction::ExecuteAndVerify(2),
    EngineApiAction::ExecuteAndVerify(3),
    EngineApiAction::RejectInvalidPayload(4),
    EngineApiAction::ReturnAcceptedOrSyncing,
    EngineApiAction::StageBegin(1),
    EngineApiAction::StageBegin(2),
    EngineApiAction::StageBegin(3),
    EngineApiAction::StageCommitQueue(1),
    EngineApiAction::StageCommitQueue(2),
    EngineApiAction::StageCommitQueue(3),
    EngineApiAction::StageRollback(1),
    EngineApiAction::StageRollback(2),
    EngineApiAction::StageRollback(3),
    EngineApiAction::ReturnValid(1),
    EngineApiAction::ReturnValid(2),
    EngineApiAction::ReturnValid(3),
    EngineApiAction::ConsumeDeferredFlushError,
    EngineApiAction::PersistInstallLayer,
    EngineApiAction::PersistFlushHeaders,
    EngineApiAction::PersistFlushFail,
    EngineApiAction::CommitTrieToDisk(1),
    EngineApiAction::CommitTrieToDisk(2),
    EngineApiAction::CommitTrieToDisk(3),
    EngineApiAction::EvictLayerCache(1),
    EngineApiAction::EvictLayerCache(2),
    EngineApiAction::EvictLayerCache(3),
    EngineApiAction::ForkchoiceUpdate(1),
    EngineApiAction::ForkchoiceUpdate(2),
    EngineApiAction::ForkchoiceUpdate(3),
    EngineApiAction::StashReplayStart(2),
    EngineApiAction::StashReplayStart(3),
    EngineApiAction::DeepReorgStart(1),
    EngineApiAction::DeepReorgStart(2),
    EngineApiAction::DeepReorgStart(3),
    EngineApiAction::DeepReorgStep,
    EngineApiAction::DeepReorgComplete,
    EngineApiAction::DeepReorgAbort,
    EngineApiAction::DeepReorgAbortOnFlushError,
    EngineApiAction::ReconcileReorgMarker,
    EngineApiAction::RegenerateCanonicalLayer(1),
    EngineApiAction::RegenerateCanonicalLayer(2),
    EngineApiAction::RegenerateCanonicalLayer(3),
    EngineApiAction::FlatStateCacheAttach,
    EngineApiAction::StartCacheFill,
    EngineApiAction::FinishCacheFill,
    EngineApiAction::ReadFlatState,
    EngineApiAction::SigkillCrash,
    EngineApiAction::Recover,
];

/// Validate a concrete trace of `EngineApiAction`s against the TLA+ state machine
/// and all 6 safety invariants at every step.
pub fn validate_trace(trace: &[EngineApiAction], max_epoch: u8) -> Result<EngineApiState, String> {
    if max_epoch > 15 {
        return Err(format!(
            "max_epoch ({max_epoch}) exceeds 4-bit pack_u128 capacity (<= 15)"
        ));
    }
    let mut state = EngineApiState::init();
    state
        .check_invariants(max_epoch)
        .map_err(|inv| format!("initial state violated invariant {inv}"))?;
    for (idx, &action) in trace.iter().enumerate() {
        let next = state
            .step(action, max_epoch)
            .ok_or_else(|| format!("step {idx}: action {action:?} disabled in state {state:?}"))?;
        next.check_invariants(max_epoch).map_err(|inv| {
            format!("step {idx}: action {action:?} violated invariant {inv} in state {next:?}")
        })?;
        state = next;
    }
    Ok(state)
}

/// Summary metrics produced by `run_exhaustive_bfs`.
#[derive(Debug, Clone)]
pub struct BfsReport {
    pub distinct_states: usize,
    pub total_transitions: usize,
    pub max_depth: usize,
    pub action_hits: [usize; 30],
    pub changing_action_hits: [usize; 30],
    pub states_with_overlapping_queue: usize,
    pub states_with_early_flush: usize,
    pub states_with_active_reorg_marker: usize,
    pub states_with_nonzero_pivot: usize,
    pub states_with_epoch_only_fill_mismatch: usize,
    pub states_with_saturation_only_fill_invalid: usize,
    pub states_with_watermark_divergence: usize,
    pub states_with_live_durable_stash_divergence: usize,
    pub states_with_detached_layer: usize,
    pub states_with_layer3_before_2: usize,
    pub states_with_sibling_retained_after_commit: usize,
    pub states_with_in_flight_stash_replay: usize,
    pub states_with_stash_replay_under_marker: usize,
    pub states_with_deep_reorg_under_marker: usize,
    pub states_with_distinct_volatile_durable_pivots: usize,
    pub states_with_post_abort_marker_without_overlay: usize,
    pub states_with_post_crash_recovery: usize,
}

/// Exhaustively explore the entire reachable state graph via BFS.
pub fn run_exhaustive_bfs(max_epoch: u8) -> BfsReport {
    assert!(
        max_epoch <= 15,
        "pack_u128 allocates 4 bits per epoch field (max_epoch <= 15, got {max_epoch})"
    );
    let init = EngineApiState::init();
    if let Err(inv) = init.check_invariants(max_epoch) {
        panic!("INVARIANT VIOLATION ({inv}) in initial state {init:?}");
    }

    let mut visited: HashSet<u128> = HashSet::with_capacity(EXPECTED_TLC_DISTINCT_STATES + 1024);
    let mut queue: VecDeque<(EngineApiState, usize)> = VecDeque::with_capacity(512_000);
    visited.insert(init.pack_u128());
    queue.push_back((init, 1));

    let mut total_transitions = 1usize; // include Init
    let mut max_depth = 1usize;
    let mut action_hits = [0usize; 30];
    let mut changing_action_hits = [0usize; 30];
    let mut states_with_overlapping_queue = 0usize;
    let mut states_with_early_flush = 0usize;
    let mut states_with_active_reorg_marker = 0usize;
    let mut states_with_nonzero_pivot = 0usize;
    let mut states_with_epoch_only_fill_mismatch = 0usize;
    let mut states_with_saturation_only_fill_invalid = 0usize;
    let mut states_with_watermark_divergence = 0usize;
    let mut states_with_live_durable_stash_divergence = 0usize;
    let mut states_with_detached_layer = 0usize;
    let mut states_with_layer3_before_2 = 0usize;
    let mut states_with_sibling_retained_after_commit = 0usize;
    let mut states_with_in_flight_stash_replay = 0usize;
    let mut states_with_stash_replay_under_marker = 0usize;
    let mut states_with_deep_reorg_under_marker = 0usize;
    let mut states_with_distinct_volatile_durable_pivots = 0usize;
    let mut states_with_post_abort_marker_without_overlay = 0usize;
    let mut states_with_post_crash_recovery = 0usize;

    while let Some((state, depth)) = queue.pop_front() {
        if depth > max_depth {
            max_depth = depth;
        }
        assert!(
            state.exec_ready == 0 || state.active_payload == state.exec_ready,
            "exec_ready ({}) orphaned without matching active_payload ({}) in {state:?}",
            state.exec_ready,
            state.active_payload
        );
        if state.persist_len == 2 {
            states_with_overlapping_queue += 1;
        }
        if state.persist_len >= 1
            && (state.persisted_headers & bit(state.persist_queue[0])) != 0
            && (state.buffered & bit(state.persist_queue[0])) == 0
        {
            states_with_early_flush += 1;
        }
        if state.reorg_marker_active {
            states_with_active_reorg_marker += 1;
        }
        if state.reorg_pivot == 2 {
            states_with_nonzero_pivot += 1;
        }
        if state.pending_fill_active
            && state.pending_fill_valid
            && state.pending_fill_epoch != state.cache_epoch
        {
            states_with_epoch_only_fill_mismatch += 1;
        }
        if state.pending_fill_active
            && !state.pending_fill_valid
            && state.pending_fill_epoch == state.cache_epoch
        {
            states_with_saturation_only_fill_invalid += 1;
        }
        if !state.crashed && state.buf_flushed_upto != state.flushed_upto {
            states_with_watermark_divergence += 1;
        }
        if !state.crashed && state.live_stashed != state.stashed_markers {
            states_with_live_durable_stash_divergence += 1;
        }
        if !state.crashed && state.has_layer(3) && !state.materialized(3) {
            states_with_detached_layer += 1;
        }
        if !state.crashed {
            let ls = state.layer_slice();
            if let (Some(p3), Some(p2)) = (
                ls.iter().position(|&x| x == 3),
                ls.iter().position(|&x| x == 2),
            ) && p3 < p2
            {
                states_with_layer3_before_2 += 1;
                if state.disk_trie_root == 1 && !state.reorg_overlay_active {
                    states_with_sibling_retained_after_commit += 1;
                }
            }
        }
        if state.reorg_in_progress && !state.reorg_is_overlay && state.persist_len > 0 {
            states_with_in_flight_stash_replay += 1;
        }
        if state.reorg_in_progress && !state.reorg_is_overlay && state.reorg_marker_active {
            states_with_stash_replay_under_marker += 1;
        }
        if state.reorg_in_progress && state.reorg_is_overlay && state.reorg_marker_active {
            states_with_deep_reorg_under_marker += 1;
            if state.reorg_pivot != state.marker_pivot {
                states_with_distinct_volatile_durable_pivots += 1;
            }
        }
        if !state.crashed && state.reorg_marker_active && !state.reorg_overlay_active {
            states_with_post_abort_marker_without_overlay += 1;
        }
        if state.just_recovered {
            states_with_post_crash_recovery += 1;
        }

        let mut outgoing = 0usize;
        let mut non_crash_changing = 0usize;

        for &action in &ALL_GROUNDED_ACTIONS {
            if let Some(next) = state.step(action, max_epoch) {
                outgoing += 1;
                total_transitions += 1;
                let fam = action.family_index();
                action_hits[fam] += 1;
                if next != state {
                    changing_action_hits[fam] += 1;
                    if !matches!(action, EngineApiAction::SigkillCrash) {
                        non_crash_changing += 1;
                    }
                }
                if let Err(inv) = next.check_invariants(max_epoch) {
                    panic!(
                        "INVARIANT VIOLATION ({inv}) after {action:?} from {state:?} -> {next:?}"
                    );
                }
                let key = next.pack_u128();
                if visited.insert(key) {
                    queue.push_back((next, depth + 1));
                }
            }
        }

        assert!(
            outgoing > 0,
            "DEADLOCK detected in reachable state {state:?}"
        );
        if !state.crashed {
            assert!(
                non_crash_changing > 0,
                "FAULT-FREE LIVENESS STALL: live state has no state-changing non-crash successor: {state:?}"
            );
        }
    }

    BfsReport {
        distinct_states: visited.len(),
        total_transitions,
        max_depth,
        action_hits,
        changing_action_hits,
        states_with_overlapping_queue,
        states_with_early_flush,
        states_with_active_reorg_marker,
        states_with_nonzero_pivot,
        states_with_epoch_only_fill_mismatch,
        states_with_saturation_only_fill_invalid,
        states_with_watermark_divergence,
        states_with_live_durable_stash_divergence,
        states_with_detached_layer,
        states_with_layer3_before_2,
        states_with_sibling_retained_after_commit,
        states_with_in_flight_stash_replay,
        states_with_stash_replay_under_marker,
        states_with_deep_reorg_under_marker,
        states_with_distinct_volatile_durable_pivots,
        states_with_post_abort_marker_without_overlay,
        states_with_post_crash_recovery,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tla_exhaustive_bfs_engine_api_and_reorg_coherence() {
        let report = run_exhaustive_bfs(TLA_CFG_MAX_EPOCH);
        assert_eq!(
            report.distinct_states,
            EXPECTED_TLC_DISTINCT_STATES,
            "Rust BFS distinct state count ({}) diverged from real TLC ({})! (transitions={}, max_depth={})",
            report.distinct_states,
            EXPECTED_TLC_DISTINCT_STATES,
            report.total_transitions,
            report.max_depth
        );
        assert_eq!(
            report.total_transitions, EXPECTED_RUST_TRANSITIONS,
            "Rust BFS transition count ({}) diverged from pinned EXPECTED_RUST_TRANSITIONS ({})! (max_depth={})",
            report.total_transitions, EXPECTED_RUST_TRANSITIONS, report.max_depth
        );
        assert_eq!(
            report.max_depth, EXPECTED_BFS_DIAMETER,
            "Rust BFS shortest-path diameter ({}) diverged from EXPECTED_BFS_DIAMETER ({})!",
            report.max_depth, EXPECTED_BFS_DIAMETER
        );
        for (idx, &name) in TLA_ACTION_NAMES.iter().enumerate() {
            assert!(
                report.action_hits[idx] > 0,
                "TLA+ action `{name}` was unreachable (hits=0)"
            );
            if name == "ReadFlatState" {
                assert_eq!(
                    report.changing_action_hits[idx], 0,
                    "pure observer `ReadFlatState` unexpectedly mutated state in sound model"
                );
            } else {
                assert!(
                    report.changing_action_hits[idx] > 0,
                    "TLA+ mutating action `{name}` never changed state (hits={}, changing=0)",
                    report.action_hits[idx]
                );
            }
        }
        assert!(report.states_with_overlapping_queue > 0);
        assert!(report.states_with_early_flush > 0);
        assert!(report.states_with_active_reorg_marker > 0);
        assert!(report.states_with_nonzero_pivot > 0);
        assert!(report.states_with_epoch_only_fill_mismatch > 0);
        assert!(report.states_with_saturation_only_fill_invalid > 0);
        assert!(report.states_with_watermark_divergence > 0);
        assert!(report.states_with_live_durable_stash_divergence > 0);
        assert!(report.states_with_detached_layer > 0);
        assert!(report.states_with_layer3_before_2 > 0);
        assert!(report.states_with_sibling_retained_after_commit > 0);
        assert!(report.states_with_in_flight_stash_replay > 0);
        assert!(report.states_with_stash_replay_under_marker > 0);
        assert!(report.states_with_deep_reorg_under_marker > 0);
        assert!(report.states_with_distinct_volatile_durable_pivots > 0);
        assert!(report.states_with_post_abort_marker_without_overlay > 0);
        assert!(report.states_with_post_crash_recovery > 0);
    }

    #[test]
    fn trace_validation_engine_api_and_reorg_coherence_exercises_all_actions() {
        let mut hit = [false; 30];
        let mut run_and_record = |trace: &[EngineApiAction]| -> EngineApiState {
            for a in trace {
                hit[a.family_index()] = true;
            }
            validate_trace(trace, TLA_CFG_MAX_EPOCH)
                .unwrap_or_else(|e| panic!("trace failed validation: {e}"))
        };

        // Trace 1: Full lifecycle — invalid payload, stashed header + ACCEPTED stashing of 3,
        //          StageRollback, overlapping 2-block queue + phased worker (early flush of 2
        //          preserving activeSubmitted), FCU(1), EvictLayerCache(2), CommitTrieToDisk(1),
        //          async DeepReorgStart(3) -> DeepReorgStep(2) -> install/flush -> DeepReorgStep(3)
        //          -> DeepReorgComplete (with block 3 still pending!) -> SigkillCrash -> Recover:
        //          - Under the safe P0.C7 Recover contract, `canonical` is atomically pruned to
        //            `[2, 0, 0]` (`head_height = 1`, `flushed_upto = 1`) BEFORE hydrating
        //            `live_stashed`, so unflushed block 3's durable stash marker hydrates cleanly!
        //          - A subsequent FCU(1) leaves `canonical = [1, 0, 0]` with zero stale height-2 entry!
        let trace_deep_and_crash = [
            EngineApiAction::NewPayloadArrive(4),
            EngineApiAction::RejectInvalidPayload(4),
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageRollback(1),
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::EvictLayerCache(2),
            EngineApiAction::CommitTrieToDisk(1),
            EngineApiAction::DeepReorgStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgStep,
            EngineApiAction::DeepReorgComplete,
        ];
        let s_completed = run_and_record(&trace_deep_and_crash);
        assert_eq!(s_completed.canon_head(), 3);
        assert_eq!(s_completed.disk_trie_root, 1);
        assert!(s_completed.persist_len == 1 && s_completed.persist_queue[0] == 3);
        assert!(s_completed.reorg_marker_active && s_completed.reorg_overlay_active);

        let mut full_after_crash = trace_deep_and_crash.to_vec();
        full_after_crash.extend([EngineApiAction::SigkillCrash, EngineApiAction::Recover]);
        let s_recovered = run_and_record(&full_after_crash);
        assert_eq!(s_recovered.canon_head(), 2);
        assert_eq!(s_recovered.head_height, 1);
        assert_eq!(
            s_recovered.canonical,
            [2, 0, 0],
            "Safe P0.C7 Recover contract atomically prunes stale canonical entries above recHead!"
        );
        assert_eq!(
            s_recovered.stashed_markers,
            bit(3),
            "durable stash marker for unflushed block 3 remains on disk"
        );
        assert_eq!(
            s_recovered.live_stashed,
            bit(3),
            "after pruning stale canonical[2]=3, block 3's durable stash marker hydrates cleanly into live_stashed!"
        );
        assert_eq!(s_recovered.validated_live, 0);
        assert_eq!(s_recovered.flushed_upto, 1);
        assert!(s_recovered.reorg_marker_active && s_recovered.reorg_overlay_active);
        assert_eq!(s_recovered.layer_mask(), 0);

        // Verify FCU(1) on recovered state cleanly replaces canonical -> [1, 0, 0] with zero stale height-2 entry!
        let mut after_crash_fcu1 = full_after_crash.clone();
        after_crash_fcu1.push(EngineApiAction::ForkchoiceUpdate(1));
        let s_fcu1_clean = run_and_record(&after_crash_fcu1);
        assert_eq!(s_fcu1_clean.canon_head(), 1);
        assert_eq!(s_fcu1_clean.head_height, 1);
        assert_eq!(s_fcu1_clean.canonical, [1, 0, 0]);

        full_after_crash.extend([
            EngineApiAction::RegenerateCanonicalLayer(2),
            EngineApiAction::ReconcileReorgMarker,
            EngineApiAction::FlatStateCacheAttach,
            EngineApiAction::StartCacheFill,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
            EngineApiAction::FinishCacheFill,
            EngineApiAction::ReadFlatState,
        ]);
        let s_reconciled = run_and_record(&full_after_crash);
        assert_eq!(s_reconciled.canon_head(), 3);
        assert_eq!(s_reconciled.disk_trie_root, 2);
        assert!(!s_reconciled.reorg_marker_active && !s_reconciled.reorg_overlay_active);
        assert_eq!(s_reconciled.flat_cache_tip, 3);
        assert_eq!(s_reconciled.flat_cache_slot_val, 3);
        assert!(!s_reconciled.stale_read_observed);

        // Trace 2: Zero-step rewind from disk_trie_root=3 to block 2 (pivot=2) keeps marker &
        //          overlay active (NO layerless commit!) until real reconciliation layer 3 commits!
        let trace_rewind = [
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(2),
            EngineApiAction::CommitTrieToDisk(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
            EngineApiAction::CommitTrieToDisk(3),
            EngineApiAction::DeepReorgStart(2),
            EngineApiAction::DeepReorgComplete,
        ];
        let s_rewound = run_and_record(&trace_rewind);
        assert_eq!(s_rewound.canon_head(), 2);
        assert_eq!(s_rewound.disk_trie_root, 3);
        assert_eq!(s_rewound.reorg_pivot, 2);
        assert!(s_rewound.reorg_marker_active && s_rewound.reorg_overlay_active);
        assert!(
            s_rewound
                .step(EngineApiAction::ReconcileReorgMarker, TLA_CFG_MAX_EPOCH)
                .is_none(),
            "ReconcileReorgMarker must NOT manufacture a layerless disk commit at pivot 2!"
        );
        let mut trace_rewind_reconcile = trace_rewind.to_vec();
        trace_rewind_reconcile.extend([
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
            EngineApiAction::ReconcileReorgMarker,
        ]);
        let s_rewound_reconciled = run_and_record(&trace_rewind_reconcile);
        assert_eq!(s_rewound_reconciled.canon_head(), 3);
        assert_eq!(s_rewound_reconciled.disk_trie_root, 3);
        assert!(!s_rewound_reconciled.reorg_marker_active);

        // Trace 3a: Healthy rendezvous DeepReorgAbort preserves durable stash clears & watermark!
        let trace_deep_abort = [
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::CommitTrieToDisk(1),
            EngineApiAction::DeepReorgStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgAbort,
        ];
        let s_aborted = run_and_record(&trace_deep_abort);
        assert_eq!(s_aborted.canon_head(), 1);
        assert_eq!(s_aborted.layer_mask(), 0);
        assert_eq!(s_aborted.validated_live, 0);
        assert!(!s_aborted.reorg_overlay_active);
        assert_eq!(s_aborted.stashed_markers, 0);
        assert_eq!(s_aborted.flushed_upto, 2);

        // Trace 3b: Failed replay flush during deep reorg -> DeepReorgAbortOnFlushError consumes
        //           flushErrPending AND safely clears overlay & replay layers!
        let trace_deep_abort_err = [
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::CommitTrieToDisk(1),
            EngineApiAction::DeepReorgStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::DeepReorgAbortOnFlushError,
        ];
        let s_aborted_err = run_and_record(&trace_deep_abort_err);
        assert_eq!(s_aborted_err.canon_head(), 1);
        assert!(!s_aborted_err.flush_err_pending);
        assert!(!s_aborted_err.reorg_in_progress);
        assert!(!s_aborted_err.reorg_overlay_active);
        assert_eq!(s_aborted_err.layer_mask(), 0);
        assert_eq!(s_aborted_err.validated_live, 0);

        // Trace 4: Non-redundant epoch-only mismatch + PersistFlushFail + ConsumeDeferredFlushError!
        let trace_epoch_and_fail = [
            EngineApiAction::FlatStateCacheAttach,
            EngineApiAction::StartCacheFill,
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::ConsumeDeferredFlushError,
        ];
        let s_epoch = run_and_record(&trace_epoch_and_fail);
        assert_eq!(s_epoch.pending_fill_epoch, 0);
        assert_eq!(s_epoch.cache_epoch, 1);
        assert!(s_epoch.pending_fill_valid);
        assert!(!s_epoch.flush_err_pending);
        assert_eq!(s_epoch.buffered, bit(1));

        // Trace 5: Shallow FCU to branch 2->3 after layer 3 was evicted, followed by LIVE
        //          re-execution of canonical block 3 via NewPayloadArrive(3)!
        //          Immediate ReturnValid(3) MUST be disabled because block 3 is not materialized
        //          and its parent 2 IS executable (payload.rs:2516-2592)!
        let trace_fcu_evicted_arrive = [
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::EvictLayerCache(3),
            EngineApiAction::ForkchoiceUpdate(3),
            EngineApiAction::NewPayloadArrive(3),
        ];
        let s_evicted_arrive = run_and_record(&trace_fcu_evicted_arrive);
        assert!(
            s_evicted_arrive
                .step(EngineApiAction::ReturnValid(3), TLA_CFG_MAX_EPOCH)
                .is_none(),
            "immediate ReturnValid(3) MUST be disabled when canonical block 3 is evicted and parent 2 is executable!"
        );
        let mut trace_fcu_reexec = trace_fcu_evicted_arrive.to_vec();
        trace_fcu_reexec.extend([
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
        ]);
        let s_fcu_reexec = run_and_record(&trace_fcu_reexec);
        assert_eq!(s_fcu_reexec.canon_head(), 3);
        assert!(s_fcu_reexec.has_layer(3));

        // Trace 6: Overlapping reconciliation state (diskTrieRoot=2, reorgPivot=0, CanonHead=3,
        //          pre-reconciliation layerOrder=[1,2,3]):
        //          - Verifies cache replacement cleared `validated_live` for noncanonical block 2
        //            (so block 3 CANNOT execute until block 2 is re-executed & installed!),
        //          - Verifies `ForkchoiceUpdate(2)` is DISABLED while `2 \in pending_trie` even
        //            though `disk_trie_root == 2` is materialized (`wait_for_pending_trie_root`!),
        //          - Verifies `ReconcileReorgMarker` deterministically commits bottom layer 2
        //            (NOT 3!) and retains strict descendant layer 3!
        let trace_overlap_prefix = [
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(2),
            EngineApiAction::CommitTrieToDisk(2),
            EngineApiAction::DeepReorgStart(1),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgComplete,
        ];
        let s_after_reorg1 = run_and_record(&trace_overlap_prefix);
        assert_eq!(s_after_reorg1.disk_trie_root, 2);
        assert_eq!(s_after_reorg1.canon_head(), 1);
        assert!(
            !s_after_reorg1.block_validated(2),
            "cache replacement during deep reorg to 1 must clear validated_live for noncanonical disk block 2!"
        );

        let mut trace_overlap_pending2 = trace_overlap_prefix.to_vec();
        trace_overlap_pending2.extend([
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
        ]);
        let s_pending2 = run_and_record(&trace_overlap_pending2);
        assert!(s_pending2.materialized(2) && (s_pending2.pending_trie & bit(2)) != 0);
        assert!(
            s_pending2
                .step(EngineApiAction::ForkchoiceUpdate(2), TLA_CFG_MAX_EPOCH)
                .is_none(),
            "ForkchoiceUpdate(2) MUST block while 2 is in pending_trie even though disk_trie_root=2 is materialized!"
        );

        let mut trace_overlap_full = trace_overlap_pending2;
        trace_overlap_full.extend([
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
        ]);
        let s_pre_reconcile = run_and_record(&trace_overlap_full);
        assert_eq!(s_pre_reconcile.layer_mask(), bit(1) | bit(2) | bit(3));
        trace_overlap_full.push(EngineApiAction::ReconcileReorgMarker);
        let s_overlap = run_and_record(&trace_overlap_full);
        assert_eq!(s_overlap.disk_trie_root, 2);
        assert_eq!(s_overlap.layer_slice(), &[3]);
        assert!(!s_overlap.reorg_marker_active);

        // Trace 7a: Incremental direct stashed-branch replay (StashReplayStart, fork_choice.rs:693-779)
        //           without journal overlay or DeepReorgMarker!
        let trace_stashed_replay = [
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::StashReplayStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgStep,
            EngineApiAction::DeepReorgComplete,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
        ];
        let s_stashed_replay = run_and_record(&trace_stashed_replay);
        assert_eq!(s_stashed_replay.canon_head(), 3);
        assert_eq!(s_stashed_replay.live_stashed, 0);
        assert_eq!(s_stashed_replay.stashed_markers, 0);
        assert!(!s_stashed_replay.reorg_marker_active);
        assert!(!s_stashed_replay.reorg_overlay_active);

        // Trace 7b: Direct stashed-branch replay interrupted by PersistFlushFail aborts BEFORE
        //           canonical publication, preserving canonical head 0 and installed layer 2!
        let trace_stashed_replay_fail = [
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::StashReplayStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::DeepReorgAbortOnFlushError,
        ];
        let s_stashed_abort = run_and_record(&trace_stashed_replay_fail);
        assert_eq!(s_stashed_abort.canon_head(), 0);
        assert!(!s_stashed_abort.reorg_in_progress);
        assert!(!s_stashed_abort.flush_err_pending);
        assert_eq!(s_stashed_abort.layer_slice(), &[2]);

        // Trace 8a: Detached layer 3 installed BEFORE replacement parent 2 (`layer_order = [3, 2]`)
        //           is pruned on `CommitTrieToDisk(2)` (`layering.rs:1420, 1523-1539`)!
        let trace_detached_prune = [
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            // Evict noncanonical parent 2 while 3 is still queued -> 3 installs as detached orphan!
            EngineApiAction::EvictLayerCache(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            // Re-execute & install replacement parent 2 -> id(3) < id(2)!
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(2),
        ];
        let s_before_prune = run_and_record(&trace_detached_prune);
        assert_eq!(
            s_before_prune.layer_slice(),
            &[3, 2],
            "re-installing parent 2 after detached layer 3 must yield exact insertion order [3, 2]"
        );
        assert!(s_before_prune.materialized(3));
        let mut trace_after_prune = trace_detached_prune.to_vec();
        trace_after_prune.push(EngineApiAction::CommitTrieToDisk(2));
        let s_after_prune = run_and_record(&trace_after_prune);
        assert_eq!(s_after_prune.disk_trie_root, 2);
        assert_eq!(
            s_after_prune.layer_slice(),
            &[] as &[u8],
            "CommitTrieToDisk(2) must prune older detached layer 3 (id(3) < id(2))"
        );
        assert!(!s_after_prune.materialized(3));

        // Trace 8b: Sibling retention on commit (`id(1) < id(3) < id(2)` -> `CommitTrieToDisk(1)`
        //           retains BOTH sibling layers `[3, 2]` with exact insertion order preserved per
        //           `layering.rs:1523-1539`)!
        let trace_sibling_retain = [
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::EvictLayerCache(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
        ];
        let s_before_sib = run_and_record(&trace_sibling_retain);
        assert_eq!(s_before_sib.layer_slice(), &[1, 3, 2]);
        let mut trace_after_sib = trace_sibling_retain.to_vec();
        trace_after_sib.push(EngineApiAction::CommitTrieToDisk(1));
        let s_after_sib = run_and_record(&trace_after_sib);
        assert_eq!(s_after_sib.disk_trie_root, 1);
        assert_eq!(
            s_after_sib.layer_slice(),
            &[3, 2],
            "CommitTrieToDisk(1) must retain newer sibling layers [3, 2] in exact insertion order!"
        );
        assert!(!s_after_sib.materialized(2) && !s_after_sib.materialized(3));

        // Trace 9: Buffered-only parent 2 (evicted from layer cache before flush!) is still known
        //          to `ReturnAcceptedOrSyncing` (`store.rs:3558-3576`), stashing block 3!
        let trace_buffered_parent_stash = [
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::EvictLayerCache(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
        ];
        let s_buf_stash = run_and_record(&trace_buffered_parent_stash);
        assert!(
            (s_buf_stash.buffered & bit(2)) != 0 && (s_buf_stash.persisted_headers & bit(2)) == 0
        );
        assert!((s_buf_stash.persisted_headers & bit(3)) != 0);
        assert!((s_buf_stash.stashed_markers & bit(3)) != 0);
        assert!((s_buf_stash.live_stashed & bit(3)) != 0);

        // Trace 10: Direct stashed-branch replay of child 3 while an older DeepReorgMarker / overlay
        //           at pivot 0 remains active (`fork_choice.rs:693-779`, `store.rs:5245-5262`)!
        //           Verifies BOTH:
        //           (a) completion preserves the older overlay & marker at pivot 0, AND
        //           (b) independent `DeepReorgAbort` after the final step with `flush_err_pending = true`
        //               preserves `flush_err_pending`, overlay, marker, and layers!
        let trace_stash_under_marker_prefix = [
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::CommitTrieToDisk(1),
            EngineApiAction::DeepReorgStart(2),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgComplete,
            // Now disk_trie_root=1, canonical=[2,0,0], reorg_marker_active=true, reorg_overlay_active=true,
            // reorg_pivot=0, 2 \in layer_order, 3 \in live_stashed -> StashReplayStart(3) uses stash_pivot=2!
            EngineApiAction::StashReplayStart(3),
            EngineApiAction::DeepReorgStep,
        ];
        let s_under_marker_step = run_and_record(&trace_stash_under_marker_prefix);
        assert!(s_under_marker_step.reorg_in_progress && !s_under_marker_step.reorg_is_overlay);
        assert_eq!(s_under_marker_step.stash_pivot, 2);
        assert!(
            s_under_marker_step.reorg_marker_active && s_under_marker_step.reorg_overlay_active
        );
        assert_eq!(s_under_marker_step.reorg_pivot, 0);

        let mut trace_under_marker_complete = trace_stash_under_marker_prefix.to_vec();
        trace_under_marker_complete.push(EngineApiAction::DeepReorgComplete);
        let s_under_marker_done = run_and_record(&trace_under_marker_complete);
        assert_eq!(s_under_marker_done.canon_head(), 3);
        assert!(
            s_under_marker_done.reorg_marker_active && s_under_marker_done.reorg_overlay_active,
            "direct stash replay passing None marker must leave existing DeepReorgMarker & overlay untouched"
        );
        assert_eq!(s_under_marker_done.reorg_pivot, 0);
        // Immediately after completion, block 3 is still pending/stashed -> RegenerateCanonicalLayer(3)
        // MUST be disabled so regeneration never bypasses pending persistence!
        assert!(
            s_under_marker_done
                .step(
                    EngineApiAction::RegenerateCanonicalLayer(3),
                    TLA_CFG_MAX_EPOCH
                )
                .is_none(),
            "RegenerateCanonicalLayer(3) must be disabled while block 3 has outstanding pending_trie / live_stashed!"
        );

        // Trace 10b: Journal-backed `DeepReorgStart(3)` IS permitted under an existing durable
        //            `DeepReorgMarker` once `FCU(1)` aligns canonical with disk journal (`fork_choice.rs:809-822`)!
        let mut trace_deep_under_marker = trace_stash_under_marker_prefix[..17].to_vec();
        trace_deep_under_marker.extend([
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::DeepReorgStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgStep,
            EngineApiAction::DeepReorgComplete,
        ]);
        let s_deep_under_marker = run_and_record(&trace_deep_under_marker);
        assert_eq!(s_deep_under_marker.canon_head(), 3);
        assert!(
            s_deep_under_marker.reorg_marker_active && s_deep_under_marker.reorg_overlay_active
        );

        let mut trace_under_marker_abort_err = trace_stash_under_marker_prefix.to_vec();
        trace_under_marker_abort_err.extend([
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::DeepReorgAbort,
        ]);
        let s_under_marker_aborted = run_and_record(&trace_under_marker_abort_err);
        assert!(!s_under_marker_aborted.reorg_in_progress);
        assert!(
            s_under_marker_aborted.flush_err_pending,
            "independent post-replay direct-stash abort must preserve flush_err_pending"
        );
        assert!(
            s_under_marker_aborted.reorg_marker_active
                && s_under_marker_aborted.reorg_overlay_active
                && s_under_marker_aborted.reorg_pivot == 0
        );
        assert!(s_under_marker_aborted.has_layer(2));

        // Trace 10c (P2-2): Discriminating durable vs. volatile pivot recovery —
        //            disk=3 -> DeepReorg(2) writes durable marker (marker_pivot=2, marker_old_tip=3)
        //            -> FCU(3) -> DeepReorgStart(1) installs volatile overlay (reorg_pivot=0 != marker_pivot=2)
        //            -> DeepReorgAbort clears volatile overlay (reorg_overlay_active=false, reorg_pivot=0)
        //            -> SigkillCrash -> Recover MUST restore reorg_pivot == 2 == marker_pivot!
        let trace_distinct_pivots = [
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
            EngineApiAction::CommitTrieToDisk(2),
            EngineApiAction::CommitTrieToDisk(3),
            // Rewind 3 -> 2 writes durable marker { marker_pivot = 2, marker_old_tip = 3 }.
            EngineApiAction::DeepReorgStart(2),
            EngineApiAction::DeepReorgComplete,
            // Return head to disk block 3 (still under durable marker_pivot = 2).
            EngineApiAction::ForkchoiceUpdate(3),
            // Start nested deep reorg to 1 (volatile reorg_pivot = 0 != marker_pivot = 2), then abort.
            EngineApiAction::DeepReorgStart(1),
            EngineApiAction::DeepReorgAbort,
        ];
        let s_before_crash_pivots = run_and_record(&trace_distinct_pivots);
        assert!(s_before_crash_pivots.reorg_marker_active);
        assert_eq!(s_before_crash_pivots.marker_pivot, 2);
        assert_eq!(s_before_crash_pivots.marker_old_tip, 3);
        assert!(!s_before_crash_pivots.reorg_overlay_active);
        assert_eq!(s_before_crash_pivots.reorg_pivot, 0);
        let mut trace_distinct_pivots_recover = trace_distinct_pivots.to_vec();
        trace_distinct_pivots_recover
            .extend([EngineApiAction::SigkillCrash, EngineApiAction::Recover]);
        let s_recovered_pivots = run_and_record(&trace_distinct_pivots_recover);
        assert!(s_recovered_pivots.reorg_overlay_active);
        assert_eq!(s_recovered_pivots.reorg_pivot, 2);
        assert_eq!(s_recovered_pivots.marker_pivot, 2);
        assert_eq!(s_recovered_pivots.marker_old_tip, 3);

        // Trace 10d (P1-3): Exact shallow-FCU vs. deep-reorg dispatch in BOTH directions:
        //            (a) After Trace 6 + FCU(2), reachable unstashed block 1 MUST use shallow FCU,
        //                NOT DeepReorgStart(1)!
        let mut trace_p1_3_reachable = trace_overlap_prefix.to_vec();
        trace_p1_3_reachable.push(EngineApiAction::ForkchoiceUpdate(2));
        let s_p1_3_reachable = run_and_record(&trace_p1_3_reachable);
        assert!(s_p1_3_reachable.shallow_fcu_ready(1));
        assert!(
            s_p1_3_reachable
                .step(EngineApiAction::DeepReorgStart(1), TLA_CFG_MAX_EPOCH)
                .is_none(),
            "DeepReorgStart(1) MUST be disabled when ShallowFcuReady(1) holds!"
        );
        //            (b) When CanonHead=3 is unmaterialized (layer 3 evicted, disk=2) and block 1
        //                is unmaterialized & persisted, DeepReorgStart(1) MUST be enabled even
        //                though !Materialized(CanonHead)!
        let mut trace_p1_3_unmat_head =
            trace_fcu_evicted_arrive[..trace_fcu_evicted_arrive.len() - 1].to_vec();
        trace_p1_3_unmat_head.push(EngineApiAction::CommitTrieToDisk(2));
        let s_p1_3_unmat_head = run_and_record(&trace_p1_3_unmat_head);
        assert_eq!(s_p1_3_unmat_head.canon_head(), 3);
        assert!(!s_p1_3_unmat_head.materialized(3));
        assert!(
            s_p1_3_unmat_head
                .step(EngineApiAction::DeepReorgStart(1), TLA_CFG_MAX_EPOCH)
                .is_some(),
            "DeepReorgStart(1) MUST be enabled on StateNotReachable even when CanonHead=3 is unmaterialized!"
        );

        for (idx, name) in TLA_ACTION_NAMES.iter().enumerate() {
            assert!(
                hit[idx],
                "trace validation did not exercise TLA+ action `{name}`"
            );
        }
    }

    #[test]
    fn invariant_checker_kills_planted_safety_violations() {
        // 1. Failing response_provenance_valid OR staging invalid block 4 -> NeverValidBeforeVerifiedRoot
        let mut s1 = EngineApiState::init();
        s1.valid_was_staged |= bit(INVALID_BLK);
        assert!(!s1.check_never_valid_before_verified_root(TLA_CFG_MAX_EPOCH));

        // 2. Simultaneous provenance + stale-read violations BOTH report false independently!
        let mut s_both = EngineApiState::init();
        s_both.response_provenance_valid = false;
        s_both.stale_read_observed = true;
        assert!(!s_both.check_never_valid_before_verified_root(TLA_CFG_MAX_EPOCH));
        assert!(!s_both.check_reorg_never_leaks_stale_state(TLA_CFG_MAX_EPOCH));

        // 3. Advancing head to unverified stashed block 2 OR disjoint canonical chain [1, 3, 0] -> HeadNeverAdvancesPastUnverifiedBlock
        let mut s2 = EngineApiState::init();
        s2.persisted_headers |= bit(2);
        s2.stashed_markers |= bit(2);
        s2.live_stashed |= bit(2);
        s2.canonical = [2, 0, 0];
        s2.head_height = 1;
        assert!(!s2.check_head_never_advances_past_unverified_block(TLA_CFG_MAX_EPOCH));

        let mut s2_disjoint = EngineApiState::init();
        s2_disjoint.persisted_headers |= bit(1) | bit(2) | bit(3);
        s2_disjoint.verified_history |= bit(1) | bit(2) | bit(3);
        s2_disjoint.valid_was_staged |= bit(1) | bit(2) | bit(3);
        s2_disjoint.canonical = [1, 3, 0];
        s2_disjoint.head_height = 2;
        assert!(!s2_disjoint.check_head_never_advances_past_unverified_block(TLA_CFG_MAX_EPOCH));

        // 4. Missing overlay after deep reorg (disk_trie_root=1, canon_head=2, overlay=false) -> HeadAlwaysReadable!
        let mut s3 = EngineApiState::init();
        s3.persisted_headers |= bit(1) | bit(2);
        s3.verified_history |= bit(1) | bit(2);
        s3.validated_live |= bit(2);
        s3.valid_was_staged |= bit(1) | bit(2);
        s3.disk_trie_root = 1;
        s3.canonical = [2, 0, 0];
        s3.head_height = 1;
        s3.reorg_overlay_active = false;
        assert!(!s3.check_head_always_readable(TLA_CFG_MAX_EPOCH));

        // 5. Stale flat cache slot value after tip change -> ReorgNeverLeaksStaleState
        let mut s4 = EngineApiState::init();
        s4.flat_cache_valid = true;
        s4.flat_cache_tip = 2;
        s4.flat_cache_slot_val = 1;
        assert!(!s4.check_reorg_never_leaks_stale_state(TLA_CFG_MAX_EPOCH));

        // 6. Post-crash recovery mismatching expectedRecoveryHead, flushedUpto, OR overlay equality
        let mut s5 = EngineApiState::init();
        s5.just_recovered = true;
        s5.expected_recovery_head = 1;
        s5.canonical = [0, 0, 0];
        s5.head_height = 0;
        assert!(!s5.check_crash_recovers_exact_last_durable_head(TLA_CFG_MAX_EPOCH));

        let mut s6 = EngineApiState::init();
        s6.just_recovered = true;
        s6.expected_recovery_head = 1;
        s6.persisted_headers |= bit(1);
        s6.canonical = [1, 0, 0];
        s6.head_height = 1;
        s6.flushed_upto = 2;
        assert!(!s6.check_crash_recovers_exact_last_durable_head(TLA_CFG_MAX_EPOCH));

        let mut s7 = EngineApiState::init();
        s7.just_recovered = true;
        s7.expected_recovery_head = 1;
        s7.persisted_headers |= bit(1);
        s7.canonical = [1, 0, 0];
        s7.head_height = 1;
        s7.flushed_upto = 1;
        s7.reorg_marker_active = true;
        s7.reorg_overlay_active = false;
        assert!(!s7.check_crash_recovers_exact_last_durable_head(TLA_CFG_MAX_EPOCH));
    }

    /// Dedicated regression trace for upstream bug `P0.C7` (`crates/storage/store.rs:5099-5101,
    /// 12294-12348` + `crates/blockchain/fork_choice.rs:18-24, 171, 286-309, 429-459`):
    /// when `Recover` fails to prune stale `CANONICAL_BLOCK_HASHES[(rec_h+1)..]` entries,
    /// `DeepReorgStart(3)` MUST remain disabled (matching `fork_choice.rs:629-648, 693`), and
    /// once block 3's state becomes extendable again, shallow `ForkchoiceUpdate(3)` publishes
    /// the disjoint canonical chain `[1, 3, 0]` (`Parent[3] = 2 != canonical[1] = 1`), violating
    /// `HeadNeverAdvancesPastUnverifiedBlock`!
    #[test]
    fn regression_p0_c7_unpruned_recovery_fails_via_fcu_3() {
        let prefix = [
            EngineApiAction::StashUnvalidatedHeader(2),
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ReturnAcceptedOrSyncing,
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(1),
            EngineApiAction::CommitTrieToDisk(1),
            EngineApiAction::DeepReorgStart(3),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgStep,
            EngineApiAction::DeepReorgComplete,
            EngineApiAction::SigkillCrash,
        ];
        let crashed_state = validate_trace(&prefix, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|e| panic!("P0.C7 prefix trace failed: {e}"));
        assert_eq!(crashed_state.canonical, [2, 3, 0]);
        assert_eq!(crashed_state.head_height, 2);
        assert_eq!(crashed_state.flushed_upto, 1);

        // Simulate the buggy unpruned `Recover` (exact Mutant 3j / upstream `anchor_to_durable_head`):
        // retains `canonical = [2, 3, 0]` while anchoring `head_height = 1` & hydrating `live_stashed`.
        let mut buggy = crashed_state
            .step(EngineApiAction::Recover, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| panic!("Recover must be enabled after SigkillCrash"));
        buggy.canonical = crashed_state.canonical;
        buggy.live_stashed =
            crashed_state.stashed_markers & !EngineApiState::canonical_map_mask(buggy.canonical);
        assert_eq!(buggy.canonical, [2, 3, 0]);
        assert_eq!(buggy.head_height, 1);
        assert_eq!(buggy.live_stashed, 0);

        // Height-1 switch to block 1 deletes only `(1+1)..=1` (empty!) -> `[1, 3, 0]`, `head_height = 1`!
        let s_fcu1 = buggy
            .step(EngineApiAction::ForkchoiceUpdate(1), TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| panic!("ForkchoiceUpdate(1) must succeed on recovered state"));
        assert_eq!(s_fcu1.canonical, [1, 3, 0]);
        assert_eq!(s_fcu1.head_height, 1);
        assert!(
            s_fcu1.check_invariants(TLA_CFG_MAX_EPOCH).is_ok(),
            "at head_height = 1, stale canonical[2]=3 is dormant above head"
        );

        // Verify `DeepReorgStart(2)` IS enabled on `s_fcu1` (proving `reorg_marker_active` does NOT
        // mask the pivot eligibility check!), while `DeepReorgStart(3)` IS disabled STRICTLY by
        // `deep_reorg_pivot([1, 3, 0], 3) == 3` -> `edge (1) < to_block (3)` (`fork_choice.rs:629-648, 693`)!
        assert!(
            s_fcu1
                .step(EngineApiAction::DeepReorgStart(2), TLA_CFG_MAX_EPOCH)
                .is_some(),
            "DeepReorgStart(2) must be enabled on s_fcu1 so the DeepReorgStart(3) pivot check is unmasked!"
        );
        assert!(
            s_fcu1
                .step(EngineApiAction::DeepReorgStart(3), TLA_CFG_MAX_EPOCH)
                .is_none(),
            "DeepReorgStart(3) must NOT fire when canonical already contains 3!"
        );

        // Make block 3's state extendable again via overlay at pivot 0 (execute & install 2, then 3).
        let mut s = s_fcu1;
        for action in [
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
        ] {
            s = s
                .step(action, TLA_CFG_MAX_EPOCH)
                .unwrap_or_else(|| panic!("P0.C7 extend step {action:?} disabled in {s:?}"));
        }
        assert!(s.materialized(3));
        assert_eq!(s.canonical, [1, 3, 0]);

        // Shallow `ForkchoiceUpdate(3)` now sees `is_canonical(2, 3) == true` (branch = {3}, link = 3),
        // publishes `head_height = 2` with DISJOINT canonical chain `[1, 3, 0]`, and violates
        // `HeadNeverAdvancesPastUnverifiedBlock`!
        let s_disjoint = s
            .step(EngineApiAction::ForkchoiceUpdate(3), TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| {
                panic!("ForkchoiceUpdate(3) must be enabled once block 3 is materialized")
            });
        assert_eq!(s_disjoint.canonical, [1, 3, 0]);
        assert_eq!(s_disjoint.head_height, 2);
        assert_eq!(
            s_disjoint.check_invariants(TLA_CFG_MAX_EPOCH),
            Err("HeadNeverAdvancesPastUnverifiedBlock"),
            "disjoint canonical chain [1, 3, 0] must be killed by HeadNeverAdvancesPastUnverifiedBlock!"
        );
    }

    /// Dedicated regression test for upstream bug `P0.C8` (`crates/storage/layering.rs:2244-2258`,
    /// `crates/blockchain/fork_choice.rs:809-822`, `crates/storage/store.rs:11644-11661`):
    /// rewinding `disk=3 -> head=2` deletes `CANONICAL_BLOCK_HASHES[2]`, so a subsequent
    /// `DeepReorgStart(1)` passes `Overlay::from_journal` (`expected_hash(2) == None`) and installs
    /// a new overlay at pivot 0. On `DeepReorgAbort`:
    /// - Under the SAFE P0.C8 contract, `abort_reorg` restores the durable marker's overlay
    ///   (`reorg_overlay_active=true, reorg_pivot=2`), preserving `HeadAlwaysReadable`.
    /// - Under upstream `store.rs:11644-11661` (unconditionally clearing `overlay = None`),
    ///   `CanonHead=2` loses its base on `disk=3` and immediately violates `HeadAlwaysReadable`!
    #[test]
    fn regression_p0_c8_nested_overlay_abort_preserves_head_readability() {
        let trace = [
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
            EngineApiAction::CommitTrieToDisk(2),
            EngineApiAction::CommitTrieToDisk(3),
            EngineApiAction::DeepReorgStart(2),
            EngineApiAction::DeepReorgComplete,
            // Now disk_trie_root=3, canonical=[2,0,0] (height 2 absent!), marker_pivot=2.
            // DeepReorgStart(1) passes JournalMatchesCanonical (canonical[2]==0 skips hash check).
            EngineApiAction::DeepReorgStart(1),
        ];
        let s_nested = validate_trace(&trace, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|e| panic!("P0.C8 nested deep reorg trace failed: {e}"));
        assert!(s_nested.reorg_in_progress && s_nested.reorg_is_overlay);
        assert_eq!(s_nested.reorg_pivot, 0);
        assert_eq!(s_nested.marker_pivot, 2);
        assert_eq!(s_nested.canon_head(), 2);

        let s_safe_abort = s_nested
            .step(EngineApiAction::DeepReorgAbort, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| panic!("DeepReorgAbort must be enabled"));
        assert!(s_safe_abort.reorg_overlay_active);
        assert_eq!(s_safe_abort.reorg_pivot, 2);
        assert!(s_safe_abort.check_invariants(TLA_CFG_MAX_EPOCH).is_ok());

        // Simulate upstream `store.rs:11644-11661` unconditionally wiping overlay to None:
        let mut s_buggy_abort = s_safe_abort;
        s_buggy_abort.reorg_overlay_active = false;
        s_buggy_abort.reorg_pivot = 0;
        assert_eq!(
            s_buggy_abort.check_invariants(TLA_CFG_MAX_EPOCH),
            Err("HeadAlwaysReadable"),
            "upstream P0.C8 abort wiping prior overlay must fail HeadAlwaysReadable!"
        );
    }

    /// Dedicated regression test for upstream bug `P0.C9` (`crates/storage/store.rs:15771-15777,
    /// 15934-15935, 16444-16450` + `crates/storage/reorg_marker.rs:144-150`):
    /// in this bounded 4-block model, `EvictLayerCache(1)` models making an alternative target
    /// unmaterialized (in production, an unmaterialized third branch or detached-layer eviction
    /// triggers the same nested deep-reorg abort without requiring synthetic leaf eviction). After
    /// `disk=2 -> DeepReorg(1) -> FCU(2) -> EvictLayer(1) -> DeepReorgStart(1) -> Abort`,
    /// `reorg_overlay_active=false` while durable `DEEP_REORG_MARKER_KEY` (`marker_old_tip=2`)
    /// remains on disk. When block 3 subsequently commits on disk (`disk: 2 -> 3`):
    /// - Under the SAFE P0.C9 contract, `ReconcileReorgMarker` deletes the obsolete marker, so
    ///   `SigkillCrash -> Recover` succeeds cleanly.
    /// - Under upstream `store.rs:15776,15934,16444` (retaining `DEEP_REORG_MARKER_KEY` because
    ///   `trie.overlay().is_none()`), `Recover` sees `marker_old_tip(2) != disk_trie_root(3)`,
    ///   refuses to rebuild the stale overlay (`reorg_overlay_active == false`), and fails
    ///   `CrashRecoversExactLastDurableHead`!
    #[test]
    fn regression_p0_c9_post_abort_commit_clears_stale_marker() {
        let trace = [
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(2),
            EngineApiAction::CommitTrieToDisk(2),
            EngineApiAction::DeepReorgStart(1),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::DeepReorgComplete,
            EngineApiAction::ForkchoiceUpdate(2),
            EngineApiAction::EvictLayerCache(1),
            EngineApiAction::DeepReorgStart(1),
            EngineApiAction::DeepReorgAbort,
            // Now reorg_overlay_active=false, reorg_marker_active=true (marker_old_tip=2), disk=2.
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
        ];
        let s_ready = validate_trace(&trace, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|e| panic!("P0.C9 prefix trace failed: {e}"));
        assert!(s_ready.reorg_marker_active && !s_ready.reorg_overlay_active);
        assert_eq!(s_ready.marker_old_tip, 2);
        assert_eq!(s_ready.disk_trie_root, 2);

        let s_safe_commit = s_ready
            .step(EngineApiAction::ReconcileReorgMarker, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| panic!("ReconcileReorgMarker must commit block 3"));
        assert_eq!(s_safe_commit.disk_trie_root, 3);
        assert!(!s_safe_commit.reorg_marker_active);
        assert_eq!(s_safe_commit.marker_old_tip, 0);
        let s_safe_rec = s_safe_commit
            .step(EngineApiAction::SigkillCrash, TLA_CFG_MAX_EPOCH)
            .and_then(|s| s.step(EngineApiAction::Recover, TLA_CFG_MAX_EPOCH))
            .unwrap_or_else(|| panic!("safe crash+recover must succeed"));
        assert!(s_safe_rec.check_invariants(TLA_CFG_MAX_EPOCH).is_ok());

        // Simulate upstream `store.rs:15776,15934,16444` failing to delete DEEP_REORG_MARKER_KEY
        // on disk-rooted commit when `trie.overlay().is_none()`:
        let mut s_buggy_commit = s_safe_commit;
        s_buggy_commit.reorg_marker_active = true;
        s_buggy_commit.marker_pivot = 0;
        s_buggy_commit.marker_old_tip = 2;
        let s_buggy_rec = s_buggy_commit
            .step(EngineApiAction::SigkillCrash, TLA_CFG_MAX_EPOCH)
            .and_then(|s| s.step(EngineApiAction::Recover, TLA_CFG_MAX_EPOCH))
            .unwrap_or_else(|| panic!("buggy crash+recover step must run"));
        assert!(
            !s_buggy_rec.reorg_overlay_active && s_buggy_rec.reorg_pivot == 0,
            "Recover must reject the stale marker (old_tip=2 != disk=3) and NOT rebuild the stale overlay!"
        );
        assert!(s_buggy_rec.reorg_marker_active && s_buggy_rec.marker_old_tip == 2);
        assert_eq!(
            s_buggy_rec.check_invariants(TLA_CFG_MAX_EPOCH),
            Err("CrashRecoversExactLastDurableHead"),
            "upstream P0.C9 stale marker (old_tip=2 != disk=3) must fail CrashRecoversExactLastDurableHead!"
        );
    }

    /// Dedicated regression test for upstream bug `P0.C10` (`crates/storage/store.rs:5250-5261,
    /// 12337` + `crates/blockchain/fork_choice.rs:610-612, 974-980`):
    /// when a buffered-only block (`1 \in buffered`, `1 \notin persisted_headers` after a flush
    /// failure + deferred-error consumption) triggers `DeepReorgStart(1) -> DeepReorgComplete`
    /// and crashes before flush, `anchor_to_durable_head` (`store.rs:12337`) lowers durable
    /// `flushed_upto` to `0`. After recovery (`disk=3, persisted={0,2,3}, flushed_upto=0`),
    /// switching back to `3` and rewinding `3 -> 2` writes `DEEP_REORG_MARKER_KEY { pivot = 2,
    /// old_tip = 3 }`:
    /// - Under the SAFE P0.C10 contract, `DeepReorgComplete` atomically raises `flushed_upto`
    ///   to `>= Height[reorg_pivot]` (`1`), so a subsequent crash recovers at `CanonHead = 2`
    ///   (`LayerBase(2)` readable via overlay).
    /// - Under upstream `store.rs:5250-5261` (leaving `flushed_upto = 0 < Height[marker_pivot]`),
    ///   a subsequent crash clamps `rec_head = 0` strictly below `reorg_pivot = 2` on `disk = 3`,
    ///   stranding `CanonHead = 0` and violating `HeadAlwaysReadable`!
    #[test]
    fn regression_p0_c10_deep_reorg_marker_pins_flushed_upto_floor() {
        let trace = [
            // Commit 0 -> 2 -> 3 to disk (disk_trie_root = 3, persisted_headers = {0,2,3}, flushed_upto = 2).
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::NewPayloadArrive(3),
            EngineApiAction::ExecuteAndVerify(3),
            EngineApiAction::StageBegin(3),
            EngineApiAction::StageCommitQueue(3),
            EngineApiAction::ReturnValid(3),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushHeaders,
            EngineApiAction::ForkchoiceUpdate(3),
            // Execute & stage block 1 while disk_trie_root = 0 (genesis 0 materialized), then fail
            // flush so block 1 stays buffered-only (not persisted on disk!).
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::ConsumeDeferredFlushError,
            EngineApiAction::CommitTrieToDisk(2),
            EngineApiAction::CommitTrieToDisk(3),
            // Deep-reorg to buffered-only block 1, then crash before block 1 flushes to disk!
            EngineApiAction::DeepReorgStart(1),
            EngineApiAction::DeepReorgStep,
            EngineApiAction::DeepReorgComplete,
            EngineApiAction::SigkillCrash,
            EngineApiAction::Recover,
            // Recovery anchored head = 0 and lowered durable flushed_upto = 0!
            // Re-materialize layer 2 on the restored pivot=0 overlay (failing flush so flushed_upto stays 0),
            // then switch FCU back to disk block 3 and rewind 3 -> 2 (pivot = 2).
            EngineApiAction::NewPayloadArrive(2),
            EngineApiAction::ExecuteAndVerify(2),
            EngineApiAction::StageBegin(2),
            EngineApiAction::StageCommitQueue(2),
            EngineApiAction::ReturnValid(2),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::ConsumeDeferredFlushError,
            EngineApiAction::ForkchoiceUpdate(3),
            // Stage buffered-only block 1 on the active pivot=0 overlay, then abort a nested
            // DeepReorgStart(1) while CanonHead=3=disk_trie_root so layer 2 and overlay 0 clear
            // (flushed_upto remains 0!). Now block 2 is unmaterialized -> DeepReorgStart(2) fires!
            EngineApiAction::NewPayloadArrive(1),
            EngineApiAction::ExecuteAndVerify(1),
            EngineApiAction::StageBegin(1),
            EngineApiAction::StageCommitQueue(1),
            EngineApiAction::ReturnValid(1),
            EngineApiAction::PersistInstallLayer,
            EngineApiAction::PersistFlushFail,
            EngineApiAction::ConsumeDeferredFlushError,
            EngineApiAction::EvictLayerCache(1),
            EngineApiAction::DeepReorgStart(1),
            EngineApiAction::DeepReorgAbort,
            EngineApiAction::DeepReorgStart(2),
        ];
        let s_before_complete = validate_trace(&trace, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|e| panic!("P0.C10 prefix trace failed: {e}"));
        assert_eq!(s_before_complete.flushed_upto, 0);
        assert_eq!(s_before_complete.disk_trie_root, 3);
        assert_eq!(s_before_complete.reorg_pivot, 2);

        // Safe P0.C10 contract: DeepReorgComplete raises BOTH durable `flushed_upto` AND in-memory
        // `buf_flushed_upto` to `>= Height[reorg_pivot]` (height 1 for block ID 2). Also verify
        // the buffered watermark floor independently when `buf_flushed_upto` starts at 0!
        let mut s_zero_buf = s_before_complete;
        s_zero_buf.buf_flushed_upto = 0;
        let s_safe_zero_buf = s_zero_buf
            .step(EngineApiAction::DeepReorgComplete, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| panic!("DeepReorgComplete must raise buf_flushed_upto from 0"));
        assert_eq!(s_safe_zero_buf.flushed_upto, 1);
        assert_eq!(s_safe_zero_buf.buf_flushed_upto, 1);

        let s_safe = s_before_complete
            .step(EngineApiAction::DeepReorgComplete, TLA_CFG_MAX_EPOCH)
            .unwrap_or_else(|| panic!("DeepReorgComplete must be enabled"));
        assert_eq!(s_safe.flushed_upto, 1);
        let s_safe_rec = s_safe
            .step(EngineApiAction::SigkillCrash, TLA_CFG_MAX_EPOCH)
            .and_then(|s| s.step(EngineApiAction::Recover, TLA_CFG_MAX_EPOCH))
            .unwrap_or_else(|| panic!("safe crash+recover must succeed"));
        assert_eq!(s_safe_rec.canon_head(), 2);
        assert!(s_safe_rec.check_invariants(TLA_CFG_MAX_EPOCH).is_ok());

        // Simulate upstream `store.rs:5250-5261` leaving flushed_upto = 0 when writing marker at
        // block 2 (height 1) — verify failure under BOTH recovery regimes:
        let mut s_buggy = s_safe;
        s_buggy.flushed_upto = 0;
        // (a) Post-P0.C7 pruned recovery (`canonical` pruned to `[0, 0, 0]`): `reorg_marker::verify`
        //     rejects the marker because pivot block 2 is no longer canonical (`reorg_marker.rs:174`),
        //     failing BOTH `CrashRecoversExactLastDurableHead` AND `HeadAlwaysReadable`!
        let s_buggy_pruned_rec = s_buggy
            .step(EngineApiAction::SigkillCrash, TLA_CFG_MAX_EPOCH)
            .and_then(|s| s.step(EngineApiAction::Recover, TLA_CFG_MAX_EPOCH))
            .unwrap_or_else(|| panic!("buggy pruned crash+recover must step"));
        assert_eq!(s_buggy_pruned_rec.canon_head(), 0);
        assert!(!s_buggy_pruned_rec.reorg_overlay_active && s_buggy_pruned_rec.reorg_pivot == 0);
        assert!(
            !s_buggy_pruned_rec.check_crash_recovers_exact_last_durable_head(TLA_CFG_MAX_EPOCH)
        );
        assert!(!s_buggy_pruned_rec.check_head_always_readable(TLA_CFG_MAX_EPOCH));

        // (b) Unpruned upstream `origin/main` recovery (before P0.C7 is fixed): `canonical` retains
        //     `[2, 0, 0]` so `reorg_marker::verify` ACCEPTS pivot block 2 (`reorg_overlay_active=true,
        //     reorg_pivot=2`) while `head_height=0` (`CanonHead=0`), stranding `CanonHead=0` below
        //     `reorg_pivot=2` on `disk=3` (`HeadAlwaysReadable` violated)!
        let mut s_buggy_unpruned_rec = s_buggy_pruned_rec;
        s_buggy_unpruned_rec.canonical = [2, 0, 0];
        s_buggy_unpruned_rec.reorg_overlay_active = true;
        s_buggy_unpruned_rec.reorg_pivot = 2;
        assert_eq!(s_buggy_unpruned_rec.canon_head(), 0);
        assert_eq!(
            s_buggy_unpruned_rec.check_invariants(TLA_CFG_MAX_EPOCH),
            Err("HeadAlwaysReadable"),
            "unpruned upstream P0.C10 recovery must strand CanonHead=0 below reorg_pivot=2!"
        );
    }
}
