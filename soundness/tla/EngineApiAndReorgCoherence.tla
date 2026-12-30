-------------------- MODULE EngineApiAndReorgCoherence --------------------
(***************************************************************************)
(* Formal TLA+ specification of ethrex's Engine API `newPayload` /         *)
(* `forkchoiceUpdated` pipeline, phased single-threaded `PersistWorker`    *)
(* (`PendingTrieRoots`, `BlockDataBuffer`, atomic `flush_block_data` +     *)
(* deferred flush errors, separate live vs. durable stash markers, durable *)
(* vs. in-memory `flushed_upto` watermarks, `TrieLayerCache`, single-root  *)
(* on-disk trie commit), incremental direct stashed-branch replay,         *)
(* step-by-step deep reorg (exact pivot tracking, async replay persistence,*)
(* rendezvous abort incl. safe error handling, durable `DeepReorgMarker`,  *)
(* mutually exclusive layer-backed reconciliation, canonical layer         *)
(* regeneration), pinned-view `FlatStateCache` epoch + saturation ABA      *)
(* coherence, and `SIGKILL` crash recovery under the safe P0.C6/P0.C7/     *)
(* P0.C8/P0.C9 contracts (`abort_reorg` wipes layers even on Ping flush    *)
(* error and restores an active durable marker overlay when CanonHead      *)
(* depends on it; disk-rooted commits delete any active durable marker     *)
(* even after an overlay abort; `Recover` prunes stale canonical entries   *)
(* above recHead before hydrating live stash markers).                     *)
(*                                                                         *)
(* Topology (4 non-genesis blocks over genesis 0):                         *)
(*   0 -> 1          (Branch A, height 1, valid)                           *)
(*   0 -> 2 -> 3     (Branch B, heights 1..2, valid)                       *)
(*   0 -> 4          (Invalid sibling, height 1, fails state_root check)   *)
(*                                                                         *)
(* Safety invariants verified exhaustively:                                *)
(*   1. TypeOK                                                             *)
(*   2. NeverValidBeforeVerifiedRoot                                       *)
(*   3. HeadNeverAdvancesPastUnverifiedBlock                               *)
(*   4. HeadAlwaysReadable                                                 *)
(*   5. ReorgNeverLeaksStaleState                                          *)
(*   6. CrashRecoversExactLastDurableHead                                  *)
(*                                                                         *)
(* Temporal liveness properties verified by TLC (under Fairness):          *)
(*   1. ReorgAlwaysCompletesOrRecovers                                     *)
(*   2. CrashAlwaysRecovers                                                *)
(*                                                                         *)
(* Note on liveness scope: Fairness enforces weak fairness on              *)
(* `PersistInstallLayer`, `PersistFlushHeaders`, `DeepReorgStep`,          *)
(* `DeepReorgComplete`, `DeepReorgAbortOnFlushError`, and `Recover`,       *)
(* proving that any in-progress deep/stashed replay (healthy or errored)   *)
(* or crash eventually resolves. Live states also admit >= 1 state-        *)
(* changing non-crash successor (checked by Rust BFS).                     *)
(***************************************************************************)

EXTENDS Naturals, Sequences, FiniteSets

CONSTANT MAX_EPOCH

Blocks     == 0..4
NonGenesis == 1..4
ValidBlks  == 1..3
Stashable  == 2..3
InvalidBlk == 4

Parent == [b \in Blocks |->
    CASE b = 0 -> 0
      [] b = 1 -> 0
      [] b = 2 -> 0
      [] b = 3 -> 2
      [] b = 4 -> 0
]

Height == [b \in Blocks |->
    CASE b = 0 -> 0
      [] b = 1 -> 1
      [] b = 2 -> 1
      [] b = 3 -> 2
      [] b = 4 -> 1
]

Ancestors(b) ==
    CASE b = 0 -> {0}
      [] b = 1 -> {0, 1}
      [] b = 2 -> {0, 2}
      [] b = 3 -> {0, 2, 3}
      [] b = 4 -> {0, 4}

IsAncestor(a, b) == a \in Ancestors(b)

IsStrictDescendant(x, anc) == (x # anc) /\ IsAncestor(anc, x)

(* Exact production CANONICAL_BLOCK_HASHES lookup & update                   *)
(* (fork_choice.rs:18-24, 429-459; store.rs:5087-5106):                      *)
(* - `IsCanonical` checks `canonical[Height[b]] = b` directly (NOT headH!).  *)
(* - `FcuBranchSet` is the exact side-chain branch written by `store.rs`     *)
(*   (empty + `{b}` when `b` or `Parent[b]` is already canonical!).          *)
(* - `UpdateCanonical` writes ONLY `FcuBranchSet(newHead)` and deletes ONLY  *)
(*   `(Height[newHead]+1)..oldHeadH`, retaining stale entries above oldHeadH!*)
IsCanonical(canon, b) ==
    b \in ValidBlks /\ canon[Height[b]] = b

FcuBranchSetFor(canon, b) ==
    IF b = 3 /\ ~IsCanonical(canon, 3) /\ ~IsCanonical(canon, 2)
    THEN {2, 3}
    ELSE {b}

UpdateCanonical(oldCanon, oldHeadH, newHead) ==
    LET nh == Height[newHead]
        branch == FcuBranchSetFor(oldCanon, newHead)
    IN << IF 1 \in branch THEN 1
          ELSE IF 2 \in branch THEN 2
          ELSE IF (nh + 1 <= 1 /\ 1 <= oldHeadH) THEN 0
          ELSE oldCanon[1],
          IF 3 \in branch THEN 3
          ELSE IF (nh + 1 <= 2 /\ 2 <= oldHeadH) THEN 0
          ELSE oldCanon[2],
          IF (nh + 1 <= 3 /\ 3 <= oldHeadH) THEN 0
          ELSE oldCanon[3] >>

(* Actual pivot derived strictly from canonical membership (matching       *)
(* `fork_choice.rs:629-648, 678-693`):                                      *)
(* - Case 1 (`IsCanonical(canon, t)`): pivot is `t` itself (empty replay).  *)
(* - Case 2 (`~IsCanonical(canon, t)` & parent canonical): pivot is parent. *)
(* - Case 3 (neither canonical): pivot is genesis 0.                        *)
DeepReorgPivot(canon, t) ==
    IF IsCanonical(canon, t) THEN t
    ELSE IF t = 3 /\ IsCanonical(canon, 2) THEN 2
    ELSE 0

ReorgLen(pivot, target) == Height[target] - Height[pivot]

NextReorgBlock(pivot, target, step) ==
    CASE pivot = 0 /\ target = 1 /\ step = 0 -> 1
      [] pivot = 0 /\ target = 2 /\ step = 0 -> 2
      [] pivot = 0 /\ target = 3 /\ step = 0 -> 2
      [] pivot = 0 /\ target = 3 /\ step = 1 -> 3
      [] pivot = 2 /\ target = 3 /\ step = 0 -> 3
      [] OTHER -> 0

InQueue(b, q) == \E i \in 1..Len(q) : q[i] = b

HasLayer(seq, b) == InQueue(b, seq)

DistinctSeq(seq) ==
    \A i, j \in 1..Len(seq) : i # j => seq[i] # seq[j]

RemoveElem(seq, x) ==
    SelectSeq(seq, LAMBDA y : y # x)

(* Exact insertion-order commit pruning (layering.rs:1523-1539): removes b, *)
(* any ancestor of b, and every layer inserted before b; retains EVERY      *)
(* remaining layer whose insertion id exceeds b's id (including siblings!). *)
CommitPrune(seq, b) ==
    LET pos == CHOOSE i \in 1..Len(seq) : seq[i] = b
        tail == SubSeq(seq, pos + 1, Len(seq))
    IN SelectSeq(tail, LAMBDA y : y \notin Ancestors(b))

VARIABLES
    (* Engine API request & validation provenance *)
    activePayload,          \* 0 = idle, or b \in NonGenesis
    activeSubmitted,        \* BOOLEAN: activePayload passed execute+stage+tx.send (persists across early flush!)
    persistedHeaders,       \* SUBSET {0,1,2,3}: headers+bodies durably on disk (flushed OR stashed)
    stashedMarkers,         \* SUBSET {2,3}: durable ACCEPTED stash markers in MISC_VALUES on disk
    liveStashed,            \* SUBSET {2,3}: in-memory stashed_accepted_blocks (cleared in apply_trie_phase1!)
    verifiedHistory,        \* SUBSET ValidBlks: monotonic historical validate_state_root record
    validatedLive,          \* SUBSET ValidBlks: TrieLayerCache.validated_blocks (reset to {} on cache replacement!)
    execReady,              \* 0 or b \in ValidBlks executed & awaiting StageBegin
    responseProvenanceValid,\* BOOLEAN: FALSE if any ReturnValid ever lacked valid submission/live proof

    (* Staging, phased BlockDataBuffer / PendingTrieRoots / PersistWorker *)
    stagingInFlight,        \* 0 or b \in ValidBlks between StageBegin and StageCommitQueue/StageRollback
    stagingAddedBuf,        \* BOOLEAN: TRUE iff StageBegin inserted a NEW entry into BlockDataBuffer (store.rs:5953)
    buffered,               \* SUBSET ValidBlks: unflushed BlockDataBuffer entries (incl. stagingInFlight!)
    pendingTrie,            \* SUBSET ValidBlks: PendingTrieRoots read gate
    persistQueue,           \* Seq(ValidBlks), Len <= 2: async PersistWorker FIFO
    workerFlushPending,     \* 0 = idle; 1 = flush pending (no extra stash clear); 2/3 = flush pending + post-flush stash clear
    flushErrPending,        \* BOOLEAN: deferred last_flush_error set by PersistFlushFail, consumed by apply_updates/Ping!
    layerOrder,             \* Seq(ValidBlks), Len <= 3, distinct: exact insertion-ordered TrieLayerCache (layering.rs:1420,1533)
    diskTrieRoot,           \* {0, 1, 2, 3}: single committed on-disk trie root
    validWasStaged,         \* SUBSET NonGenesis: blocks that passed staging + enqueue or durable flush

    (* Canonical chain & durable vs. in-memory flush watermarks *)
    canonical,              \* <<h1, h2, h3>> (FCU updates strictly from map per store.rs:5087-5106; Recover prunes > recH safely!)
    headHeight,             \* 0..2
    flushedUpto,            \* 0..2: durable FLUSHED_UPTO_KEY watermark (rewritten by anchor_to_durable_head!)
    bufFlushedUpto,         \* 0..2: in-memory BlockDataBuffer.flushed_upto (seeded BEFORE startup anchor!)

    (* Step-by-step deep reorg & direct stashed-branch replay + durable DeepReorgMarker *)
    reorgInProgress,        \* BOOLEAN: TRUE during either journal-backed deep reorg or direct stashed replay
    reorgIsOverlay,         \* BOOLEAN: TRUE iff current reorgInProgress is a journal-backed overlay deep reorg
    reorgTarget,            \* 0 or t \in ValidBlks
    reorgPivot,             \* {0, 2}: pivot of active volatile overlay (0 when ~reorgOverlayActive)
    markerPivot,            \* {0, 2}: pivot of durable DeepReorgMarker (0 when ~reorgMarkerActive)
    markerOldTip,           \* {0, 1, 2, 3}: old_tip of durable DeepReorgMarker (0 when ~reorgMarkerActive)
    stashPivot,             \* {0, 2}: pivot of in-progress direct stashed-branch replay (0 otherwise)
    reorgStep,              \* 0..2
    reorgOverlayActive,     \* BOOLEAN: volatile pivot unwind overlay active in memory
    reorgMarkerActive,      \* BOOLEAN: durable DeepReorgMarker stored in MISC_VALUES

    (* Pinned-view FlatStateCache tip, independent slot value & epoch-checked view *)
    cacheEpoch,             \* 0..MAX_EPOCH
    flatCacheValid,         \* BOOLEAN: FALSE = empty/None tip, TRUE = attached at flatCacheTip
    flatCacheTip,           \* 0..3
    flatCacheSlotVal,       \* 0..3: independent cached slot value
    flatCacheEpoch,         \* 0..MAX_EPOCH
    pendingFillActive,      \* BOOLEAN: active pinned FlatStateView (reader/filler)
    pendingFillVal,         \* 0..3: slot value captured by pinned view
    pendingFillEpoch,       \* 0..MAX_EPOCH: epoch captured at pinned view creation
    pendingFillValid,       \* BOOLEAN: saturation-only ABA guard (cleared ONLY when cacheEpoch = MAX_EPOCH!)
    staleReadObserved,      \* BOOLEAN

    (* Crash & independent recovery oracle tracking *)
    crashed,                \* BOOLEAN
    justRecovered,          \* BOOLEAN
    expectedRecoveryHead    \* 0..3: snapshotted independently AT CRASH TIME (never by Recover!)

vars == <<
    activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
    liveStashed, verifiedHistory, validatedLive, execReady,
    responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
    pendingTrie, persistQueue, workerFlushPending, flushErrPending,
    layerOrder, diskTrieRoot, validWasStaged, canonical, headHeight,
    flushedUpto, bufFlushedUpto, reorgInProgress, reorgIsOverlay,
    reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
    reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
    flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
    pendingFillVal, pendingFillEpoch, pendingFillValid, staleReadObserved,
    crashed, justRecovered, expectedRecoveryHead
>>

CanonHead == IF headHeight = 0 THEN 0 ELSE canonical[headHeight]

InCanonicalMap(b) == b \in {canonical[1], canonical[2], canonical[3]}

(* Production Store::is_block_validated (store.rs:11381-11405): canonical-map *)
(* membership OR TrieLayerCache.validated_blocks!                             *)
BlockValidated(b) ==
    b = 0 \/ InCanonicalMap(b) \/ b \in validatedLive

(* Single-disk-root + optional deep-reorg pivot overlay base (layering.rs:1450-1539). *)
LayerBase(b) ==
    (b = diskTrieRoot) \/ (reorgOverlayActive /\ b = reorgPivot)

(* Strictly materialized trie readability: NEVER treats pendingTrie or buffered *)
(* as materialized, and NEVER uses genesis 0 once diskTrieRoot # 0 unless       *)
(* reorgOverlayActive /\ reorgPivot = 0!                                        *)
Materialized(b) ==
    CASE b = 0 -> LayerBase(0)
      [] b = 1 -> LayerBase(1) \/ (HasLayer(layerOrder, 1) /\ LayerBase(0))
      [] b = 2 -> LayerBase(2) \/ (HasLayer(layerOrder, 2) /\ LayerBase(0))
      [] b = 3 -> LayerBase(3) \/ (HasLayer(layerOrder, 3) /\ (LayerBase(2) \/ (HasLayer(layerOrder, 2) /\ LayerBase(0))))
      [] OTHER -> FALSE

(* Phase-1 layer insertion (`store.rs:15573-15595`, `layering.rs:1411-1446`) in *)
(* this fixed-parent 4-block DAG: ignores an already-present layer and appends *)
(* a fresh layer ID when absent. Note: in fixed-parent topologies,              *)
(* `HasLayer(b) /\ Materialized(Parent[b])` already implies `Materialized(b)`, *)
(* so detached-orphan re-rooting (`store.rs:15573-15588`, `layering.rs:1095-1115`)*)
(* only arises when a state root arrives under a different parent or after     *)
(* descendant eviction in larger multi-parent graphs (outside this 4-block DAG).*)
InsertLayer(b) ==
    IF HasLayer(layerOrder, b)
    THEN layerOrder
    ELSE Append(layerOrder, b)

(* Exact journal verification predicate for this 4-block DAG (`pivot \in {0,2}`):*)
(* matches `fork_choice.rs:809-822` & `layering.rs:2244-2258` (`expected_hash(n)`*)
(* returns `None` when `canonical[n] = 0`, skipping comparison, and must match   *)
(* `k` when `Some`). Scope note: `IsAncestor(pivot, diskTrieRoot)` holds for all *)
(* valid pivots `{0, 2}` in this 4-block DAG; same-height cross-branch canonical *)
(* rewinds (`pivot = 1, disk = 3`, where `[pivot+1, edge]` unwinds branch 2->3   *)
(* to `state_root(2)` rather than `state_root(1)`) are outside `reorgPivot \in   *)
(* {0, 2}` and documented in `soundness/ROADMAP.md`.                             *)
JournalMatchesCanonical(pivot, disk) ==
    \A k \in Ancestors(disk) \ Ancestors(pivot) :
        canonical[Height[k]] \in {0, k}

(* Gated-snapshot readability: either materialized OR pending installation on a *)
(* materialized parent (models PendingTrieRoots condvar wait in gated_snapshot).*)
PendingOrMaterialized(b) ==
    Materialized(b)
    \/ (b \in ValidBlks /\ b \in pendingTrie /\ InQueue(b, persistQueue) /\ Materialized(Parent[b]))

HasBlockData(b) == b \in persistedHeaders \/ b \in buffered

(* Whether canonical block b is materialized, pending installation on a         *)
(* materialized parent, OR regenerable from persistedHeaders/buffered strictly  *)
(* down to the live disk/overlay LayerBase.                                     *)
AnchoredToBase(b) ==
    CASE b = 0 -> LayerBase(0)
      [] b = 1 -> PendingOrMaterialized(1) \/ (HasBlockData(1) /\ LayerBase(0))
      [] b = 2 -> PendingOrMaterialized(2) \/ (HasBlockData(2) /\ LayerBase(0))
      [] b = 3 -> PendingOrMaterialized(3)
                  \/ (HasBlockData(3) /\ (PendingOrMaterialized(2) \/ (HasBlockData(2) /\ LayerBase(0))))
      [] OTHER -> FALSE

(* Link block & branch set derived strictly from the canonical map              *)
(* (fork_choice.rs:165-310, 429-459)!                                           *)
FcuLinkBlock(b) ==
    IF b = 3 /\ ~IsCanonical(canonical, 3) /\ ~IsCanonical(canonical, 2) THEN 2 ELSE b

FcuBranchSet(b) ==
    FcuBranchSetFor(canonical, b)

(* Exact shallow-FCU readiness predicate (`fork_choice.rs:286-310, 543-566`):  *)
(* shared by `ForkchoiceUpdate` (fires when TRUE) and `DeepReorgStart` (fires  *)
(* only after shallow FCU would fail with `StateNotReachable`, i.e., FALSE!).  *)
ShallowFcuReady(b) ==
    /\ Materialized(FcuLinkBlock(b))
    /\ FcuLinkBlock(b) \notin pendingTrie
    /\ (\A k \in FcuBranchSet(b) : HasBlockData(k) /\ k \notin liveStashed)

(* Next flush watermark computed by flush_block_data (store.rs:12529-12560):    *)
(* seeds from in-memory bufFlushedUpto and takes max with all flushed blocks!   *)
MaxFlushWatermark(base, blks) ==
    IF 3 \in blks THEN 2
    ELSE IF base < 1 /\ (1 \in blks \/ 2 \in blks) THEN 1
    ELSE base

(* Parent execution predicates (payload.rs:2550-2563, store.rs:10772):          *)
(* Pending parents block on wait_for_pending_trie_root and are NEITHER          *)
(* immediately executable NOR classified as unavailable!                        *)
ParentExecutable(p) ==
    Materialized(p) /\ p \notin pendingTrie /\ BlockValidated(p)

ParentUnavailable(p) ==
    p \notin pendingTrie /\ ~(Materialized(p) /\ BlockValidated(p))

(* Whether an active payload b can return VALID right now (payload.rs:2516-2592):*)
(* 1. Freshly executed & submitted (`activeSubmitted`, survives early flush!);   *)
(* 2. Existing stored block (`HasBlockData(b)`) materialized, not pending,       *)
(*    and validated (`BlockValidated(b)`);                                       *)
(* 3. Existing stored canonical block (`HasBlockData(b) /\ IsCanonical(...)`),   *)
(*    not pending, ONLY when its parent is genuinely unavailable (NOT pending!). *)
CanReturnValid(b) ==
    /\ b \in ValidBlks
    /\ stagingInFlight # b
    /\ ( activeSubmitted
         \/ (HasBlockData(b) /\ Materialized(b) /\ b \notin pendingTrie /\ BlockValidated(b))
         \/ (HasBlockData(b) /\ IsCanonical(canonical, b) /\ b \notin pendingTrie /\ ParentUnavailable(Parent[b])) )

(* Whether an active payload b can execute right now (buffered entries do NOT   *)
(* block re-execution per block_data_buffer.rs:112-125 & store.rs:5953-5956,    *)
(* while already-stored materialized+validated blocks short-circuit to VALID    *)
(* immediately without re-executing per payload.rs:2531-2541!).                 *)
CanExecute(b) ==
    /\ b \in ValidBlks
    /\ ~activeSubmitted
    /\ execReady = 0
    /\ stagingInFlight = 0
    /\ b \notin pendingTrie
    /\ ~(HasBlockData(b) /\ Materialized(b) /\ BlockValidated(b))
    /\ ParentExecutable(Parent[b])

(* Mutually exclusive reconciliation-layer predicate (store.rs:15771-15814):    *)
(* TRUE iff an active overlay has its bottom canonical layer ready to reconcile.*)
ReconcileLayerReady ==
    /\ reorgOverlayActive
    /\ headHeight > Height[reorgPivot]
    /\ LET b == canonical[Height[reorgPivot] + 1]
       IN /\ HasLayer(layerOrder, b)
          /\ Parent[b] = reorgPivot
          /\ b \in persistedHeaders
          /\ b \notin liveStashed
          /\ b \notin stashedMarkers
          /\ Height[b] <= flushedUpto

NextEpoch == IF cacheEpoch < MAX_EPOCH THEN cacheEpoch + 1 ELSE cacheEpoch

(* Synthetic ABA guard for finite MAX_EPOCH: when cacheEpoch < MAX_EPOCH, the   *)
(* epoch increment itself distinguishes stale fills (pendingFillEpoch # epoch); *)
(* ONLY when cacheEpoch = MAX_EPOCH (saturated) does pendingFillValid clear!    *)
NextPendingFillValid == IF cacheEpoch < MAX_EPOCH THEN pendingFillValid ELSE FALSE

ClearRecoverySnapshot ==
    /\ justRecovered' = FALSE
    /\ expectedRecoveryHead' = 0

TypeOK ==
    /\ activePayload \in Blocks
    /\ activeSubmitted \in BOOLEAN
    /\ persistedHeaders \subseteq {0, 1, 2, 3}
    /\ 0 \in persistedHeaders
    /\ stashedMarkers \subseteq Stashable
    /\ stashedMarkers \subseteq persistedHeaders
    /\ liveStashed \subseteq Stashable
    /\ liveStashed \subseteq persistedHeaders
    /\ verifiedHistory \subseteq ValidBlks
    /\ validatedLive \subseteq ValidBlks
    /\ execReady \in {0, 1, 2, 3}
    /\ responseProvenanceValid \in BOOLEAN
    /\ stagingInFlight \in {0, 1, 2, 3}
    /\ stagingAddedBuf \in BOOLEAN
    /\ (stagingInFlight = 0 => ~stagingAddedBuf)
    /\ buffered \subseteq ValidBlks
    /\ pendingTrie \subseteq ValidBlks
    /\ persistQueue \in Seq(ValidBlks)
    /\ Len(persistQueue) <= 2
    /\ workerFlushPending \in {0, 1, 2, 3}
    /\ flushErrPending \in BOOLEAN
    /\ layerOrder \in Seq(ValidBlks)
    /\ Len(layerOrder) <= 3
    /\ DistinctSeq(layerOrder)
    /\ diskTrieRoot \in {0, 1, 2, 3}
    /\ validWasStaged \subseteq NonGenesis
    /\ canonical \in {<<0,0,0>>, <<1,0,0>>, <<2,0,0>>, <<2,3,0>>, <<1,3,0>>}
    /\ headHeight \in 0..2
    /\ flushedUpto \in 0..2
    /\ bufFlushedUpto \in 0..2
    /\ reorgInProgress \in BOOLEAN
    /\ reorgIsOverlay \in BOOLEAN
    /\ (~reorgInProgress => ~reorgIsOverlay)
    /\ (reorgIsOverlay => reorgOverlayActive)
    /\ reorgTarget \in {0, 1, 2, 3}
    /\ reorgPivot \in {0, 2}
    /\ (~reorgOverlayActive => reorgPivot = 0)
    /\ markerPivot \in {0, 2}
    /\ markerOldTip \in {0, 1, 2, 3}
    /\ (reorgMarkerActive => (markerOldTip \in ValidBlks /\ IsAncestor(markerPivot, markerOldTip) /\ markerPivot # markerOldTip))
    /\ (~reorgMarkerActive => (markerPivot = 0 /\ markerOldTip = 0))
    /\ stashPivot \in {0, 2}
    /\ ((~reorgInProgress \/ reorgIsOverlay) => stashPivot = 0)
    /\ reorgStep \in 0..2
    /\ reorgOverlayActive \in BOOLEAN
    /\ reorgMarkerActive \in BOOLEAN
    /\ cacheEpoch \in 0..MAX_EPOCH
    /\ flatCacheValid \in BOOLEAN
    /\ flatCacheTip \in {0, 1, 2, 3}
    /\ flatCacheSlotVal \in {0, 1, 2, 3}
    /\ flatCacheEpoch \in 0..MAX_EPOCH
    /\ pendingFillActive \in BOOLEAN
    /\ pendingFillVal \in {0, 1, 2, 3}
    /\ pendingFillEpoch \in 0..MAX_EPOCH
    /\ pendingFillValid \in BOOLEAN
    /\ staleReadObserved \in BOOLEAN
    /\ crashed \in BOOLEAN
    /\ justRecovered \in BOOLEAN
    /\ expectedRecoveryHead \in {0, 1, 2, 3}

Init ==
    /\ activePayload = 0
    /\ activeSubmitted = FALSE
    /\ persistedHeaders = {0}
    /\ stashedMarkers = {}
    /\ liveStashed = {}
    /\ verifiedHistory = {}
    /\ validatedLive = {}
    /\ execReady = 0
    /\ responseProvenanceValid = TRUE
    /\ stagingInFlight = 0
    /\ stagingAddedBuf = FALSE
    /\ buffered = {}
    /\ pendingTrie = {}
    /\ persistQueue = <<>>
    /\ workerFlushPending = 0
    /\ flushErrPending = FALSE
    /\ layerOrder = <<>>
    /\ diskTrieRoot = 0
    /\ validWasStaged = {}
    /\ canonical = <<0, 0, 0>>
    /\ headHeight = 0
    /\ flushedUpto = 0
    /\ bufFlushedUpto = 0
    /\ reorgInProgress = FALSE
    /\ reorgIsOverlay = FALSE
    /\ reorgTarget = 0
    /\ reorgPivot = 0
    /\ markerPivot = 0
    /\ markerOldTip = 0
    /\ stashPivot = 0
    /\ reorgStep = 0
    /\ reorgOverlayActive = FALSE
    /\ reorgMarkerActive = FALSE
    /\ cacheEpoch = 0
    /\ flatCacheValid = FALSE
    /\ flatCacheTip = 0
    /\ flatCacheSlotVal = 0
    /\ flatCacheEpoch = 0
    /\ pendingFillActive = FALSE
    /\ pendingFillVal = 0
    /\ pendingFillEpoch = 0
    /\ pendingFillValid = FALSE
    /\ staleReadObserved = FALSE
    /\ crashed = FALSE
    /\ justRecovered = FALSE
    /\ expectedRecoveryHead = 0

(* ------------------------------------------------------------------------ *)
(* 1. NewPayloadArrive: Engine API receives a newPayload(b) request (even   *)
(*    if CanonHead's own layer was evicted, allowing live re-execution per  *)
(*    payload.rs:2542-2592!).                                               *)
(* ------------------------------------------------------------------------ *)
NewPayloadArrive(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b \in NonGenesis
    /\ activePayload = 0
    /\ execReady = 0
    /\ stagingInFlight = 0
    /\ activePayload' = b
    /\ activeSubmitted' = FALSE
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           validatedLive, execReady, responseProvenanceValid, stagingInFlight,
           stagingAddedBuf, buffered, pendingTrie, persistQueue, workerFlushPending,
           flushErrPending, layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 2. StashUnvalidatedHeader: durable + live ACCEPTED stash of header+body  *)
(*    (store.rs:11252-11306).                                               *)
(* ------------------------------------------------------------------------ *)
StashUnvalidatedHeader(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ Materialized(CanonHead)
    /\ activePayload = 0
    /\ execReady = 0
    /\ stagingInFlight = 0
    /\ b = 2
    /\ b \notin persistedHeaders
    /\ b \notin buffered
    /\ ~HasLayer(layerOrder, b)
    /\ ~BlockValidated(b)
    /\ persistedHeaders' = persistedHeaders \cup {b}
    /\ stashedMarkers' = stashedMarkers \cup {b}
    /\ liveStashed' = liveStashed \cup {b}
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, verifiedHistory, validatedLive,
           execReady, responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged, canonical,
           headHeight, flushedUpto, bufFlushedUpto, reorgInProgress, reorgIsOverlay,
           reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip, flatCacheSlotVal,
           flatCacheEpoch, pendingFillActive, pendingFillVal, pendingFillEpoch,
           pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 3. ExecuteAndVerify: executes valid payload b whose parent is strictly   *)
(*    Materialized, non-pending, AND validated (payload.rs:2550-2563).      *)
(*    Note: TrieLayerCache.validated_blocks (`validatedLive`) is populated  *)
(*    when `PersistInstallLayer` installs the layer (`layering.rs:1401`)!   *)
(* ------------------------------------------------------------------------ *)
ExecuteAndVerify(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b \in ValidBlks
    /\ activePayload = b
    /\ CanExecute(b)
    /\ verifiedHistory' = verifiedHistory \cup {b}
    /\ execReady' = b
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, validatedLive, responseProvenanceValid,
           stagingInFlight, stagingAddedBuf, buffered, pendingTrie, persistQueue,
           workerFlushPending, flushErrPending, layerOrder,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 4. RejectInvalidPayload: invalid payload (4) fails validate_state_root   *)
(*    and returns INVALID without touching storage, pendingTrie, or cache.  *)
(* ------------------------------------------------------------------------ *)
RejectInvalidPayload(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b = InvalidBlk
    /\ activePayload = b
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           validatedLive, execReady, responseProvenanceValid, stagingInFlight,
           stagingAddedBuf, buffered, pendingTrie, persistQueue, workerFlushPending,
           flushErrPending, layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 5. ReturnAcceptedOrSyncing: when active valid payload cannot execute and *)
(*    cannot return VALID, returns ACCEPTED/SYNCING. For noncanonical       *)
(*    b \in Stashable whose known parent (`HasBlockData`, checking BOTH     *)
(*    persisted disk AND BlockDataBuffer per store.rs:3558-3576!) is not    *)
(*    executable, writes persistedHeaders and sets stashedMarkers /         *)
(*    liveStashed IFF ~BlockValidated(b) (store.rs:11271-11289,             *)
(*    payload.rs:2566-2655)!                                                *)
(* ------------------------------------------------------------------------ *)
ReturnAcceptedOrSyncing ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ activePayload \in ValidBlks
    /\ ~activeSubmitted
    /\ execReady = 0
    /\ stagingInFlight = 0
    /\ Parent[activePayload] \notin pendingTrie
    /\ (~HasBlockData(activePayload) \/ activePayload \notin pendingTrie)
    /\ ~CanExecute(activePayload)
    /\ ~CanReturnValid(activePayload)
    /\ IF activePayload \in Stashable
          /\ ~IsCanonical(canonical, activePayload)
          /\ HasBlockData(Parent[activePayload])
          /\ ParentUnavailable(Parent[activePayload])
       THEN /\ persistedHeaders' = persistedHeaders \cup {activePayload}
            /\ IF BlockValidated(activePayload)
               THEN UNCHANGED <<stashedMarkers, liveStashed>>
               ELSE /\ stashedMarkers' = stashedMarkers \cup {activePayload}
                    /\ liveStashed' = liveStashed \cup {activePayload}
       ELSE UNCHANGED <<persistedHeaders, stashedMarkers, liveStashed>>
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           verifiedHistory, validatedLive, execReady, responseProvenanceValid,
           stagingInFlight, stagingAddedBuf, buffered, pendingTrie, persistQueue,
           workerFlushPending, flushErrPending, layerOrder,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 6. StageBegin: Store::apply_updates (!wait_for_flush) checks             *)
(*    take_last_flush_error (~flushErrPending, store.rs:5933), registers    *)
(*    PendingTrieRoots THEN inserts into BlockDataBuffer (already-buffered  *)
(*    blocks return None and do NOT block staging per store.rs:5953-5956!). *)
(* ------------------------------------------------------------------------ *)
StageBegin(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ ~flushErrPending
    /\ b \in ValidBlks
    /\ execReady = b
    /\ stagingInFlight = 0
    /\ b \notin pendingTrie
    /\ stagingInFlight' = b
    /\ stagingAddedBuf' = (b \notin buffered)
    /\ pendingTrie' = pendingTrie \cup {b}
    /\ buffered' = buffered \cup {b}
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, persistQueue, workerFlushPending,
           flushErrPending, layerOrder, diskTrieRoot,
           validWasStaged, canonical, headHeight, flushedUpto, bufFlushedUpto,
           reorgInProgress, reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot,
           reorgStep, reorgOverlayActive, reorgMarkerActive, cacheEpoch,
           flatCacheValid, flatCacheTip, flatCacheSlotVal, flatCacheEpoch,
           pendingFillActive, pendingFillVal, pendingFillEpoch,
           pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 7. StageCommitQueue: persist_tx.send succeeds (queue capacity 2), sets   *)
(*    activeSubmitted = TRUE (preserving VALID provenance across early      *)
(*    flushes!), and updates FlatStateCache if aligned at Parent[b].        *)
(* ------------------------------------------------------------------------ *)
StageCommitQueue(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b \in ValidBlks
    /\ stagingInFlight = b
    /\ Len(persistQueue) < 2
    /\ ~InQueue(b, persistQueue)
    /\ stagingInFlight' = 0
    /\ stagingAddedBuf' = FALSE
    /\ execReady' = 0
    /\ activeSubmitted' = TRUE
    /\ persistQueue' = Append(persistQueue, b)
    /\ validWasStaged' = validWasStaged \cup {b}
    /\ IF flatCacheValid /\ flatCacheTip = Parent[b] /\ flatCacheEpoch = cacheEpoch
       THEN /\ cacheEpoch' = NextEpoch
            /\ flatCacheTip' = b
            /\ flatCacheSlotVal' = b
            /\ flatCacheEpoch' = NextEpoch
            /\ pendingFillValid' = NextPendingFillValid
       ELSE /\ UNCHANGED <<cacheEpoch, flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillValid>>
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, persistedHeaders, stashedMarkers, liveStashed,
           verifiedHistory, validatedLive, responseProvenanceValid, buffered,
           pendingTrie, workerFlushPending, flushErrPending, layerOrder, diskTrieRoot, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, flatCacheValid, pendingFillActive, pendingFillVal,
           pendingFillEpoch, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 8. StageRollback: persist_tx.send fails -> rolls back BlockDataBuffer    *)
(*    ONLY if StageBegin newly inserted b (stagingAddedBuf = TRUE,          *)
(*    store.rs:5953-5956!) and clears PendingTrieRoots!                     *)
(* ------------------------------------------------------------------------ *)
StageRollback(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b \in ValidBlks
    /\ stagingInFlight = b
    /\ stagingInFlight' = 0
    /\ stagingAddedBuf' = FALSE
    /\ execReady' = 0
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ buffered' = IF stagingAddedBuf THEN buffered \ {b} ELSE buffered
    /\ pendingTrie' = pendingTrie \ {b}
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           validatedLive, responseProvenanceValid, persistQueue,
           workerFlushPending, flushErrPending, layerOrder,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 9. ReturnValid: returns VALID strictly when CanReturnValid(b) holds:     *)
(*    (1) `activeSubmitted` returns asynchronously after staging+enqueue    *)
(*        even while `b` is still in `pendingTrie` (store.rs:5985-5997);    *)
(*    (2) existing stored materialized+validated block fast path checks     *)
(*        `HasBlockData(b)` and `b \notin pendingTrie` without re-checking  *)
(*        `Parent[b]`'s pending state (payload.rs:2516-2541);               *)
(*    (3) existing stored canonical block with unavailable parent requires  *)
(*        `HasBlockData(b)`, `b \notin pendingTrie`, and                    *)
(*        `ParentUnavailable(Parent[b])` (so evicted canonical blocks whose *)
(*        parent is executable or pending never skip live re-execution,     *)
(*        payload.rs:2542-2592).                                            *)
(* ------------------------------------------------------------------------ *)
ReturnValid(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b \in ValidBlks
    /\ activePayload = b
    /\ stagingInFlight # b
    /\ ( activeSubmitted
         \/ (HasBlockData(b) /\ Materialized(b) /\ b \notin pendingTrie /\ BlockValidated(b))
         \/ (HasBlockData(b) /\ IsCanonical(canonical, b) /\ b \notin pendingTrie /\ ParentUnavailable(Parent[b])) )
    /\ responseProvenanceValid' =
           (responseProvenanceValid
            /\ CanReturnValid(b)
            /\ b \in verifiedHistory
            /\ b \in validWasStaged
            /\ b # InvalidBlk)
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ execReady' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           validatedLive, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid,
           staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 10. ConsumeDeferredFlushError: `take_last_flush_error` on `apply_updates`*)
(*     (store.rs:5933) or `Ping` (store.rs:6590) outside replay consumes    *)
(*     flushErrPending and aborts any un-staged execReady request.          *)
(* ------------------------------------------------------------------------ *)
ConsumeDeferredFlushError ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ flushErrPending
    /\ stagingInFlight = 0
    /\ flushErrPending' = FALSE
    /\ IF execReady # 0
       THEN /\ execReady' = 0
            /\ activePayload' = 0
            /\ activeSubmitted' = FALSE
       ELSE UNCHANGED <<execReady, activePayload, activeSubmitted>>
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           validatedLive, responseProvenanceValid, stagingInFlight,
           stagingAddedBuf, buffered, pendingTrie, persistQueue,
           workerFlushPending, layerOrder, diskTrieRoot,
           validWasStaged, canonical, headHeight, flushedUpto, bufFlushedUpto,
           reorgInProgress, reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot,
           reorgStep, reorgOverlayActive, reorgMarkerActive, cacheEpoch,
           flatCacheValid, flatCacheTip, flatCacheSlotVal, flatCacheEpoch,
           pendingFillActive, pendingFillVal, pendingFillEpoch,
           pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 11. PersistInstallLayer (apply_trie_phase1, store.rs:6479-6503,          *)
(*     15588-15613, layering.rs:1401-1446): pops FIFO head when             *)
(*     workerFlushPending = 0, UNCONDITIONALLY installs layer (supporting   *)
(*     detached layers whose parent may later arrive!) AND records          *)
(*     validatedLive, IMMEDIATELY clears in-memory `liveStashed` (while     *)
(*     durable `stashedMarkers` clears post-flush!), clears PendingTrieRoots*)
(*     and enters phase 2!                                                  *)
(* ------------------------------------------------------------------------ *)
PersistInstallLayer ==
    /\ ~crashed
    /\ workerFlushPending = 0
    /\ Len(persistQueue) > 0
    /\ LET b == Head(persistQueue)
       IN /\ layerOrder' = InsertLayer(b)
          /\ validatedLive' = validatedLive \cup {b}
          /\ liveStashed' = liveStashed \ {b}
          /\ pendingTrie' = pendingTrie \ {b}
          /\ persistQueue' = Tail(persistQueue)
          /\ workerFlushPending' = IF b \in liveStashed \/ b \in stashedMarkers THEN b ELSE 1
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           verifiedHistory, execReady, responseProvenanceValid,
           stagingInFlight, stagingAddedBuf, buffered, flushErrPending,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 12. PersistFlushHeaders (atomic flush_block_data + post-flush durable    *)
(*     stash clear, store.rs:6505-6522, 12521-12580): snapshots ALL         *)
(*     unflushed buffered entries (incl. stagingInFlight!), writes them +   *)
(*     clears durable stashedMarkers (leaving liveStashed untouched on      *)
(*     early flush!), and updates flushedUpto & bufFlushedUpto from         *)
(*     bufFlushedUpto!                                                      *)
(* ------------------------------------------------------------------------ *)
PersistFlushHeaders ==
    /\ ~crashed
    /\ workerFlushPending # 0
    /\ LET extraClear == IF workerFlushPending \in Stashable THEN {workerFlushPending} ELSE {}
       IN IF buffered # {}
          THEN LET newFlushed == MaxFlushWatermark(bufFlushedUpto, buffered)
               IN /\ persistedHeaders' = persistedHeaders \cup buffered
                  /\ stashedMarkers' = stashedMarkers \ (buffered \cup extraClear)
                  /\ validWasStaged' = validWasStaged \cup buffered
                  /\ buffered' = {}
                  /\ stagingAddedBuf' = FALSE
                  /\ flushedUpto' = newFlushed
                  /\ bufFlushedUpto' = newFlushed
          ELSE /\ UNCHANGED <<persistedHeaders, buffered, stagingAddedBuf, flushedUpto, bufFlushedUpto, validWasStaged>>
               /\ stashedMarkers' = stashedMarkers \ extraClear
    /\ workerFlushPending' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, liveStashed, verifiedHistory,
           validatedLive, execReady, responseProvenanceValid, stagingInFlight,
           pendingTrie, persistQueue, flushErrPending, layerOrder, diskTrieRoot, canonical, headHeight,
           reorgInProgress, reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot,
           reorgStep, reorgOverlayActive, reorgMarkerActive, cacheEpoch,
           flatCacheValid, flatCacheTip, flatCacheSlotVal, flatCacheEpoch,
           pendingFillActive, pendingFillVal, pendingFillEpoch,
           pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 13. PersistFlushFail (flush_block_data error, store.rs:6505-6555):       *)
(*     disk flush fails when buffered # {} -> records deferred error        *)
(*     `flushErrPending' = TRUE`, leaves disk/buffer/watermarks untouched!  *)
(* ------------------------------------------------------------------------ *)
PersistFlushFail ==
    /\ ~crashed
    /\ workerFlushPending # 0
    /\ buffered # {}
    /\ workerFlushPending' = 0
    /\ flushErrPending' = TRUE
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, layerOrder,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 14. CommitTrieToDisk (commit_trie_if_due): commits bottom canonical      *)
(*     layer immediately above diskTrieRoot onto disk and prunes layers     *)
(*     strictly by insertion order (`CommitPrune`: keeps every layer whose  *)
(*     insertion id > committed id and not in Ancestors(b), including       *)
(*     siblings, matching layering.rs:1420, 1523-1539)!                     *)
(* ------------------------------------------------------------------------ *)
CommitTrieToDisk(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ ~reorgMarkerActive
    /\ workerFlushPending = 0
    /\ b \in ValidBlks
    /\ b \in Ancestors(CanonHead)
    /\ HasLayer(layerOrder, b)
    /\ b \in persistedHeaders
    /\ b \notin liveStashed
    /\ b \notin stashedMarkers
    /\ Height[b] <= flushedUpto
    /\ Parent[b] = diskTrieRoot
    /\ diskTrieRoot' = b
    /\ layerOrder' = CommitPrune(layerOrder, b)
    /\ reorgOverlayActive' = FALSE
    /\ reorgPivot' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           validWasStaged, canonical, headHeight, flushedUpto, bufFlushedUpto,
           reorgInProgress, reorgIsOverlay, reorgTarget, markerPivot, markerOldTip, stashPivot,
           reorgStep, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid,
           staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 15. EvictLayerCache: evicts a leaf noncanonical layer while PRESERVING   *)
(*     `validatedLive` and relative insertion order of remaining layers!    *)
(* ------------------------------------------------------------------------ *)
EvictLayerCache(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ b \in ValidBlks
    /\ HasLayer(layerOrder, b)
    /\ b \notin Ancestors(CanonHead)
    /\ ~(\E c \in ValidBlks : HasLayer(layerOrder, c) /\ Parent[c] = b)
    /\ layerOrder' = RemoveElem(layerOrder, b)
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, reorgInProgress, reorgIsOverlay, reorgTarget,
           reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 16. ForkchoiceUpdate (shallow / direct-link FCU, fork_choice.rs:207-310, *)
(*     store.rs:5087-5106, 10766-10773): consults in-memory `liveStashed`,  *)
(*     enforces BOTH `Materialized(link)` AND `link \notin pendingTrie`     *)
(*     (`wait_for_pending_trie_root` barrier!), and updates `canonical`     *)
(*     deleting ONLY `(Height[b]+1)..headHeight`!                           *)
(* ------------------------------------------------------------------------ *)
ForkchoiceUpdate(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ activePayload = 0
    /\ b \in ValidBlks
    /\ b # CanonHead
    /\ stagingInFlight # b
    /\ ShallowFcuReady(b)
    /\ canonical' = UpdateCanonical(canonical, headHeight, b)
    /\ headHeight' = Height[b]
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           flushedUpto, bufFlushedUpto, reorgInProgress, reorgIsOverlay,
           reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 17. StashReplayStart (fork_choice.rs:629-648, 693-779): begins           *)
(*     INCREMENTAL direct stashed-branch replay (`reorgIsOverlay = FALSE`,  *)
(*     NO journal overlay install, NO worker rendezvous at start, NO        *)
(*     AbortReorgGuard, and NO `DeepReorgMarker` write on completion!)      *)
(*     whenever `Height[diskTrieRoot] < Height[pivot] + 1` (exact           *)
(*     `edge < to_block` check at `fork_choice.rs:693`), INCLUDING while an *)
(*     older `DeepReorgMarker`/overlay remains active from a prior deep     *)
(*     switch (leaving `reorgOverlayActive`, `reorgMarkerActive`, and       *)
(*     `reorgPivot` completely untouched!).                                 *)
(* ------------------------------------------------------------------------ *)
StashReplayStart(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ activePayload = 0
    /\ execReady = 0
    /\ stagingInFlight = 0
    /\ b \in Stashable
    /\ ~IsCanonical(canonical, b)
    /\ LET pivot == DeepReorgPivot(canonical, b)
           suffix == Ancestors(b) \ Ancestors(pivot)
       IN /\ Height[diskTrieRoot] < Height[pivot] + 1
          /\ Materialized(pivot)
          /\ pivot \notin pendingTrie
          /\ BlockValidated(pivot)
          /\ (\A k \in suffix : HasBlockData(k))
          /\ (\E k \in suffix : k \in liveStashed)
          /\ reorgInProgress' = TRUE
          /\ reorgIsOverlay' = FALSE
          /\ reorgTarget' = b
          /\ stashPivot' = pivot
          /\ reorgStep' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgPivot,
           markerPivot, markerOldTip, reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid,
           staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 18. DeepReorgStart (reorg_apply_deep, fork_choice.rs:286-310, 543-566,   *)
(*     629-693, 793-835): fires strictly when shallow FCU would fail with   *)
(*     `StateNotReachable` (`~ShallowFcuReady(t)`, without requiring        *)
(*     `Materialized(CanonHead)`!), requires worker rendezvous with         *)
(*     `~flushErrPending`, derives pivot strictly from canonical membership *)
(*     `DeepReorgPivot(canonical, t)`, enforces `Height[diskTrieRoot] >=    *)
(*     Height[pivot] + 1` + `JournalMatchesCanonical(pivot, diskTrieRoot)`, *)
(*     replaces TrieLayerCache (`layerOrder' = <<>>`, `validatedLive' = {}`),*)
(*     installs pivot overlay, and clears FlatStateCache!                   *)
(* ------------------------------------------------------------------------ *)
DeepReorgStart(t) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ ~flushErrPending
    /\ activePayload = 0
    /\ t \in ValidBlks
    /\ ~ShallowFcuReady(t)
    /\ LET pivot == DeepReorgPivot(canonical, t)
       IN /\ Height[diskTrieRoot] >= Height[pivot] + 1
          /\ IsAncestor(pivot, diskTrieRoot)
          /\ JournalMatchesCanonical(pivot, diskTrieRoot)
          /\ (\A k \in Ancestors(t) : HasBlockData(k))
          /\ persistQueue = <<>>
          /\ workerFlushPending = 0
          /\ stagingInFlight = 0
          /\ pendingTrie = {}
          /\ reorgInProgress' = TRUE
          /\ reorgIsOverlay' = TRUE
          /\ reorgTarget' = t
          /\ reorgPivot' = pivot
          /\ stashPivot' = 0
          /\ reorgStep' = 0
          /\ reorgOverlayActive' = TRUE
    /\ layerOrder' = <<>>
    /\ validatedLive' = {}
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ execReady' = 0
    /\ cacheEpoch' = NextEpoch
    /\ flatCacheValid' = FALSE
    /\ flatCacheTip' = 0
    /\ flatCacheSlotVal' = 0
    /\ flatCacheEpoch' = NextEpoch
    /\ pendingFillValid' = NextPendingFillValid
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, markerPivot, markerOldTip, reorgMarkerActive, pendingFillActive,
           pendingFillVal, pendingFillEpoch, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 19. DeepReorgStep: replays one suffix block above the active replay      *)
(*     pivot (`reorgPivot` for overlay deep reorg; `stashPivot` for direct  *)
(*     stashed-branch replay) via the asynchronous `Blockchain::add_block`  *)
(*     staging path (requires Materialized(Parent[nb]) /\                   *)
(*     Parent[nb] \notin pendingTrie and ~flushErrPending!).                *)
(* ------------------------------------------------------------------------ *)
DeepReorgStep ==
    /\ ~crashed
    /\ reorgInProgress
    /\ ~flushErrPending
    /\ LET curPivot == IF reorgIsOverlay THEN reorgPivot ELSE stashPivot
       IN /\ reorgStep < ReorgLen(curPivot, reorgTarget)
          /\ LET nb == NextReorgBlock(curPivot, reorgTarget, reorgStep)
             IN /\ Materialized(Parent[nb])
                /\ Parent[nb] \notin pendingTrie
                /\ Len(persistQueue) < 2
                /\ nb \notin pendingTrie
                /\ ~InQueue(nb, persistQueue)
                /\ verifiedHistory' = verifiedHistory \cup {nb}
                /\ validWasStaged' = validWasStaged \cup {nb}
                /\ buffered' = buffered \cup {nb}
                /\ pendingTrie' = pendingTrie \cup {nb}
                /\ persistQueue' = Append(persistQueue, nb)
                /\ reorgStep' = reorgStep + 1
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, validatedLive, execReady, responseProvenanceValid,
           stagingInFlight, stagingAddedBuf, workerFlushPending,
           flushErrPending, layerOrder, diskTrieRoot,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid,
           staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 20. DeepReorgComplete: once all suffix blocks are replayed and           *)
(*     PendingOrMaterialized(reorgTarget) holds, updates canonical (per     *)
(*     UpdateCanonical!) and writes durable DeepReorgMarker IFF this was a  *)
(*     journal-backed overlay reorg (`reorgIsOverlay = TRUE`; direct        *)
(*     stashed-branch replay passes `None` marker at fork_choice.rs:766,    *)
(*     leaving any pre-existing overlay/marker untouched per                *)
(*     store.rs:5245-5262!). Under the SAFE P0.C10 CONTRACT, writing a      *)
(*     durable marker at `reorgPivot` (all ancestors of which are already   *)
(*     committed on disk) atomically ensures `flushedUpto >= Height[pivot]` *)
(*     so a subsequent crash recovery never clamps `recHead < markerPivot`! *)
(* ------------------------------------------------------------------------ *)
DeepReorgComplete ==
    /\ ~crashed
    /\ reorgInProgress
    /\ LET curPivot == IF reorgIsOverlay THEN reorgPivot ELSE stashPivot
       IN reorgStep = ReorgLen(curPivot, reorgTarget)
    /\ PendingOrMaterialized(reorgTarget)
    /\ canonical' = UpdateCanonical(canonical, headHeight, reorgTarget)
    /\ headHeight' = Height[reorgTarget]
    /\ reorgInProgress' = FALSE
    /\ reorgIsOverlay' = FALSE
    /\ reorgTarget' = 0
    /\ stashPivot' = 0
    /\ reorgStep' = 0
    /\ IF reorgIsOverlay
       THEN /\ reorgOverlayActive' = TRUE
            /\ reorgMarkerActive' = TRUE
            /\ markerPivot' = reorgPivot
            /\ markerOldTip' = diskTrieRoot
            /\ flushedUpto' = IF flushedUpto < Height[reorgPivot] THEN Height[reorgPivot] ELSE flushedUpto
            /\ bufFlushedUpto' = IF bufFlushedUpto < Height[reorgPivot] THEN Height[reorgPivot] ELSE bufFlushedUpto
            /\ UNCHANGED reorgPivot
       ELSE UNCHANGED <<reorgOverlayActive, reorgMarkerActive, reorgPivot, markerPivot, markerOldTip, flushedUpto, bufFlushedUpto>>
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid,
           staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 21. DeepReorgAbort: independent abort.                                   *)
(*     - Journal-backed overlay reorg (`reorgIsOverlay = TRUE`): requires   *)
(*       ~flushErrPending AND worker rendezvous; AbortReorgGuard replaces   *)
(*       TrieLayerCache (`layerOrder' = <<>>`, `validatedLive' = {}`),      *)
(*       clears FlatStateCache, and under the SAFE P0.C8 CONTRACT restores  *)
(*       the active durable marker's overlay when `~IsAncestor(diskTrieRoot,*)
(*       CanonHead)` (skipping this reproduces `store.rs:11644-11661` via   *)
(*       Mutant 3k!).                                                       *)
(*     - Direct stashed replay (`reorgIsOverlay = FALSE`): NO worker        *)
(*       rendezvous and can fail independently (e.g. safe/finalized lookup  *)
(*       or FCU publication at fork_choice.rs:746-773) even while           *)
(*       `flushErrPending = TRUE` (preserving `flushErrPending`!), leaving  *)
(*       any pre-existing overlay/marker/layers/FlatStateCache untouched!   *)
(* ------------------------------------------------------------------------ *)
DeepReorgAbort ==
    /\ ~crashed
    /\ reorgInProgress
    /\ (reorgIsOverlay => (~flushErrPending /\ persistQueue = <<>> /\ workerFlushPending = 0 /\ pendingTrie = {}))
    /\ reorgInProgress' = FALSE
    /\ reorgIsOverlay' = FALSE
    /\ reorgTarget' = 0
    /\ stashPivot' = 0
    /\ reorgStep' = 0
    /\ IF reorgIsOverlay
       THEN /\ IF reorgMarkerActive /\ ~IsAncestor(diskTrieRoot, CanonHead)
               THEN /\ reorgOverlayActive' = TRUE
                    /\ reorgPivot' = markerPivot
               ELSE /\ reorgOverlayActive' = FALSE
                    /\ reorgPivot' = 0
            /\ layerOrder' = <<>>
            /\ validatedLive' = {}
            /\ cacheEpoch' = NextEpoch
            /\ flatCacheValid' = FALSE
            /\ flatCacheTip' = 0
            /\ flatCacheSlotVal' = 0
            /\ flatCacheEpoch' = NextEpoch
            /\ pendingFillValid' = NextPendingFillValid
       ELSE UNCHANGED <<reorgOverlayActive, reorgPivot, layerOrder, validatedLive,
                        cacheEpoch, flatCacheValid, flatCacheTip,
                        flatCacheSlotVal, flatCacheEpoch, pendingFillValid>>
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ execReady' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           diskTrieRoot, validWasStaged, canonical, headHeight, flushedUpto,
           bufFlushedUpto, markerPivot, markerOldTip, reorgMarkerActive, pendingFillActive,
           pendingFillVal, pendingFillEpoch, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 22. DeepReorgAbortOnFlushError: abort triggered by a deferred replay     *)
(*     flush failure (`flushErrPending = TRUE`):                            *)
(*     - Journal-backed overlay reorg (`reorgIsOverlay = TRUE`): once       *)
(*       worker drains, abort-time `Ping` consumes `flushErrPending` AND    *)
(*       MUST still replace `TrieLayerCache` (`layerOrder' = <<>>`,         *)
(*       `validatedLive' = {}`) and clear `FlatStateCache`, restoring the   *)
(*       durable marker's overlay (`reorgOverlayActive' = TRUE`,            *)
(*       `reorgPivot' = markerPivot`) under the SAFE P0.C8 CONTRACT when    *)
(*       `reorgMarkerActive /\ ~IsAncestor(diskTrieRoot, CanonHead)` (and   *)
(*       clearing `reorgOverlayActive' = FALSE`, `reorgPivot' = 0` otherwise;*)
(*       skipping ONLY the `TrieLayerCache` wipe reproduces `store.rs:11652`*)
(*       via Mutant 3i!).                                                   *)
(*     - Direct stashed replay (`reorgIsOverlay = FALSE`): NO abort-time    *)
(*       Ping — ONLY triggers while `reorgStep < ReorgLen` (when the next   *)
(*       replay step's `apply_updates` calls `take_last_flush_error`!) and  *)
(*       exits cleanly without touching any pre-existing overlay/layers!    *)
(* ------------------------------------------------------------------------ *)
DeepReorgAbortOnFlushError ==
    /\ ~crashed
    /\ reorgInProgress
    /\ flushErrPending
    /\ IF reorgIsOverlay
       THEN persistQueue = <<>> /\ workerFlushPending = 0 /\ pendingTrie = {}
       ELSE reorgStep < ReorgLen(stashPivot, reorgTarget)
    /\ flushErrPending' = FALSE
    /\ reorgInProgress' = FALSE
    /\ reorgIsOverlay' = FALSE
    /\ reorgTarget' = 0
    /\ stashPivot' = 0
    /\ reorgStep' = 0
    /\ IF reorgIsOverlay
       THEN /\ IF reorgMarkerActive /\ ~IsAncestor(diskTrieRoot, CanonHead)
               THEN /\ reorgOverlayActive' = TRUE
                    /\ reorgPivot' = markerPivot
               ELSE /\ reorgOverlayActive' = FALSE
                    /\ reorgPivot' = 0
            /\ layerOrder' = <<>>
            /\ validatedLive' = {}
            /\ cacheEpoch' = NextEpoch
            /\ flatCacheValid' = FALSE
            /\ flatCacheTip' = 0
            /\ flatCacheSlotVal' = 0
            /\ flatCacheEpoch' = NextEpoch
            /\ pendingFillValid' = NextPendingFillValid
       ELSE UNCHANGED <<reorgOverlayActive, reorgPivot, layerOrder, validatedLive,
                        cacheEpoch, flatCacheValid, flatCacheTip,
                        flatCacheSlotVal, flatCacheEpoch, pendingFillValid>>
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ execReady' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, liveStashed, verifiedHistory,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, diskTrieRoot,
           validWasStaged, canonical, headHeight, flushedUpto, bufFlushedUpto,
           markerPivot, markerOldTip, reorgMarkerActive, pendingFillActive, pendingFillVal,
           pendingFillEpoch, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 23. ReconcileReorgMarker (store.rs:15729, 15771-15825, 16384-16450):     *)
(*     STRICTLY MUTUALLY EXCLUSIVE single-successor commit matching Rust    *)
(*     1-to-1, pruning strictly by insertion order (`CommitPrune`,          *)
(*     layering.rs:1523-1539), NEVER manufacturing a layerless commit, and  *)
(*     under the SAFE P0.C9 CONTRACT deleting durable `DEEP_REORG_MARKER_KEY`*)
(*     (`reorgMarkerActive' = FALSE`, `markerPivot' = 0`, `markerOldTip' = 0`) *)
(*     on disk-rooted commits even after an overlay abort cleared           *)
(*     `reorgOverlayActive` (omitting this reproduces `store.rs:15776,      *)
(*     15934-15935, 16444` via Mutant 3l!).                                 *)
(* ------------------------------------------------------------------------ *)
ReconcileReorgMarker ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ reorgMarkerActive
    /\ workerFlushPending = 0
    /\ IF ReconcileLayerReady
       THEN LET b == canonical[Height[reorgPivot] + 1]
            IN /\ diskTrieRoot' = b
               /\ layerOrder' = CommitPrune(layerOrder, b)
       ELSE /\ IsAncestor(diskTrieRoot, CanonHead)
            /\ headHeight > Height[diskTrieRoot]
            /\ LET b == canonical[Height[diskTrieRoot] + 1]
               IN /\ HasLayer(layerOrder, b)
                  /\ Parent[b] = diskTrieRoot
                  /\ (~reorgOverlayActive \/ Parent[b] # reorgPivot)
                  /\ b \in persistedHeaders
                  /\ b \notin liveStashed
                  /\ b \notin stashedMarkers
                  /\ Height[b] <= flushedUpto
                  /\ diskTrieRoot' = b
                  /\ layerOrder' = CommitPrune(layerOrder, b)
    /\ reorgMarkerActive' = FALSE
    /\ markerPivot' = 0
    /\ markerOldTip' = 0
    /\ reorgOverlayActive' = FALSE
    /\ reorgPivot' = 0
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           validWasStaged, canonical, headHeight, flushedUpto, bufFlushedUpto,
           reorgInProgress, reorgIsOverlay, reorgTarget, stashPivot, reorgStep,
           cacheEpoch, flatCacheValid, flatCacheTip, flatCacheSlotVal,
           flatCacheEpoch, pendingFillActive, pendingFillVal, pendingFillEpoch,
           pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 24. RegenerateCanonicalLayer: post-restart or post-abort canonical layer *)
(*     replay (add_block_pipeline_bounded) restoring one canonical block    *)
(*     layer on top of a Materialized parent ONLY when no persistence /     *)
(*     live-stash work for `b` is still outstanding (`store.rs:15588-15613`)!*)
(* ------------------------------------------------------------------------ *)
RegenerateCanonicalLayer(b) ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ activePayload = 0
    /\ b \in ValidBlks
    /\ b \in Ancestors(CanonHead)
    /\ b \notin pendingTrie
    /\ ~InQueue(b, persistQueue)
    /\ b \notin liveStashed
    /\ ~Materialized(b)
    /\ Materialized(Parent[b])
    /\ layerOrder' = InsertLayer(b)
    /\ validatedLive' = validatedLive \cup {b}
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, execReady, responseProvenanceValid,
           stagingInFlight, stagingAddedBuf, buffered, pendingTrie,
           persistQueue, workerFlushPending, flushErrPending, diskTrieRoot,
           validWasStaged, canonical, headHeight, flushedUpto, bufFlushedUpto,
           reorgInProgress, reorgIsOverlay, reorgTarget, reorgPivot,
           markerPivot, markerOldTip, stashPivot, reorgStep, reorgOverlayActive,
           reorgMarkerActive, cacheEpoch, flatCacheValid, flatCacheTip,
           flatCacheSlotVal, flatCacheEpoch, pendingFillActive, pendingFillVal,
           pendingFillEpoch, pendingFillValid, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 25. FlatStateCacheAttach: attaches/unwinds FlatStateCache to the current *)
(*     Materialized canonical head (starting at epoch 0 from empty, bumping *)
(*     cacheEpoch & updating saturation guard on live re-attach)!           *)
(* ------------------------------------------------------------------------ *)
FlatStateCacheAttach ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ activePayload = 0
    /\ Materialized(CanonHead)
    /\ (~flatCacheValid \/ flatCacheTip # CanonHead)
    /\ IF flatCacheValid
       THEN /\ cacheEpoch' = NextEpoch
            /\ flatCacheValid' = TRUE
            /\ flatCacheTip' = CanonHead
            /\ flatCacheSlotVal' = CanonHead
            /\ flatCacheEpoch' = NextEpoch
            /\ pendingFillValid' = NextPendingFillValid
       ELSE /\ UNCHANGED cacheEpoch
            /\ flatCacheValid' = TRUE
            /\ flatCacheTip' = CanonHead
            /\ flatCacheSlotVal' = CanonHead
            /\ flatCacheEpoch' = cacheEpoch
            /\ UNCHANGED pendingFillValid
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, pendingFillActive,
           pendingFillVal, pendingFillEpoch, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 26. StartCacheFill: pinned FlatStateView captures BOTH flatCacheSlotVal  *)
(*     AND pendingFillEpoch = cacheEpoch (flat_state_cache.rs:1549-1723).   *)
(* ------------------------------------------------------------------------ *)
StartCacheFill ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ activePayload = 0
    /\ flatCacheValid
    /\ flatCacheTip = CanonHead
    /\ flatCacheEpoch = cacheEpoch
    /\ ~pendingFillActive
    /\ pendingFillActive' = TRUE
    /\ pendingFillVal' = flatCacheSlotVal
    /\ pendingFillEpoch' = cacheEpoch
    /\ pendingFillValid' = TRUE
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, staleReadObserved,
           crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 27. FinishCacheFill: applies pendingFillVal to flatCacheSlotVal IFF      *)
(*     flatCacheValid /\ pendingFillEpoch = cacheEpoch /\ pendingFillValid. *)
(*     BOTH guards are strictly non-redundant!                              *)
(* ------------------------------------------------------------------------ *)
FinishCacheFill ==
    /\ ~crashed
    /\ pendingFillActive
    /\ pendingFillActive' = FALSE
    /\ pendingFillVal' = 0
    /\ pendingFillEpoch' = 0
    /\ pendingFillValid' = FALSE
    /\ flatCacheSlotVal' = IF flatCacheValid /\ pendingFillEpoch = cacheEpoch /\ pendingFillValid
                           THEN pendingFillVal
                           ELSE flatCacheSlotVal
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheEpoch, staleReadObserved, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 28. ReadFlatState: pinned-tip read checks flatCacheSlotVal and           *)
(*     flatCacheEpoch against CanonHead / cacheEpoch (pure observer in a    *)
(*     sound model; flips staleReadObserved if a stale fill leaked!).       *)
(* ------------------------------------------------------------------------ *)
ReadFlatState ==
    /\ ~crashed
    /\ ~reorgInProgress
    /\ flatCacheValid
    /\ flatCacheTip = CanonHead
    /\ staleReadObserved' =
           (staleReadObserved \/ (flatCacheSlotVal # CanonHead) \/ (flatCacheEpoch # cacheEpoch))
    /\ ClearRecoverySnapshot
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           liveStashed, verifiedHistory, validatedLive, execReady,
           responseProvenanceValid, stagingInFlight, stagingAddedBuf, buffered,
           pendingTrie, persistQueue, workerFlushPending, flushErrPending,
           layerOrder, diskTrieRoot, validWasStaged,
           canonical, headHeight, flushedUpto, bufFlushedUpto, reorgInProgress,
           reorgIsOverlay, reorgTarget, reorgPivot, markerPivot, markerOldTip, stashPivot, reorgStep,
           reorgOverlayActive, reorgMarkerActive, cacheEpoch, flatCacheValid,
           flatCacheTip, flatCacheSlotVal, flatCacheEpoch, pendingFillActive,
           pendingFillVal, pendingFillEpoch, pendingFillValid, crashed
       >>

(* ------------------------------------------------------------------------ *)
(* 29. SigkillCrash: abrupt crash destroys ALL volatile memory (including   *)
(*     liveStashed, validatedLive, stagingAddedBuf, workerFlushPending,     *)
(*     flushErrPending, activeSubmitted, bufFlushedUpto) while preserving   *)
(*     durable disk state AND snapshotting expectedRecoveryHead via an      *)
(*     independent relational max-durable-height oracle!                    *)
(* ------------------------------------------------------------------------ *)
SigkillCrash ==
    /\ ~crashed
    /\ crashed' = TRUE
    /\ LET durableHeights == {h \in 0..headHeight : h <= flushedUpto /\ (h = 0 \/ canonical[h] \in persistedHeaders)}
           maxH == CHOOSE h \in durableHeights : \A k \in durableHeights : k <= h
       IN expectedRecoveryHead' = IF maxH = 0 THEN 0 ELSE canonical[maxH]
    /\ justRecovered' = FALSE
    /\ activePayload' = 0
    /\ activeSubmitted' = FALSE
    /\ liveStashed' = {}
    /\ execReady' = 0
    /\ stagingInFlight' = 0
    /\ stagingAddedBuf' = FALSE
    /\ validatedLive' = {}
    /\ buffered' = {}
    /\ pendingTrie' = {}
    /\ persistQueue' = <<>>
    /\ workerFlushPending' = 0
    /\ flushErrPending' = FALSE
    /\ layerOrder' = <<>>
    /\ bufFlushedUpto' = 0
    /\ reorgInProgress' = FALSE
    /\ reorgIsOverlay' = FALSE
    /\ reorgTarget' = 0
    /\ stashPivot' = 0
    /\ reorgStep' = 0
    /\ reorgOverlayActive' = FALSE
    /\ reorgPivot' = 0
    /\ flatCacheValid' = FALSE
    /\ flatCacheTip' = 0
    /\ flatCacheSlotVal' = 0
    /\ pendingFillActive' = FALSE
    /\ pendingFillVal' = 0
    /\ pendingFillEpoch' = 0
    /\ pendingFillValid' = FALSE
    /\ UNCHANGED <<
           persistedHeaders, stashedMarkers, verifiedHistory,
           responseProvenanceValid, diskTrieRoot, validWasStaged, canonical,
           headHeight, flushedUpto, markerPivot, markerOldTip, reorgMarkerActive, cacheEpoch,
           flatCacheEpoch, staleReadObserved
       >>

(* ------------------------------------------------------------------------ *)
(* 30. Recover: restarts from durable disk state ONLY — walks down from     *)
(*     min(flushedUpto, headHeight) checking ONLY canonical[h]'s header     *)
(*     (store.rs:12301-12316), rewrites durable flushedUpto, seeds          *)
(*     bufFlushedUpto, and under the SAFE P0.C7 CONTRACT atomically deletes *)
(*     stale CANONICAL_BLOCK_HASHES entries above recHead BEFORE hydrating  *)
(*     liveStashed (omitting this cleanup reproduces the real production    *)
(*     bug at store.rs:12330-12335 + fork_choice.rs:171,437 -> Mutant 3j!). *)
(* ------------------------------------------------------------------------ *)
Recover ==
    /\ crashed
    /\ LET start == IF flushedUpto < headHeight THEN flushedUpto ELSE headHeight
           recHead == IF start >= 2 /\ canonical[2] \in persistedHeaders THEN canonical[2]
                      ELSE IF start >= 1 /\ canonical[1] \in persistedHeaders THEN canonical[1]
                      ELSE 0
           recH == Height[recHead]
           newCanon == << IF 1 <= recH THEN canonical[1] ELSE 0,
                          IF 2 <= recH THEN canonical[2] ELSE 0,
                          0 >>
           markerValid == reorgMarkerActive
                          /\ markerOldTip = diskTrieRoot
                          /\ (markerPivot = 0 \/ IsCanonical(newCanon, markerPivot))
       IN /\ canonical' = newCanon
          /\ headHeight' = recH
          /\ flushedUpto' = recH
          /\ bufFlushedUpto' = flushedUpto
          /\ liveStashed' = {b \in stashedMarkers : b \notin {newCanon[1], newCanon[2], newCanon[3]}}
          /\ reorgOverlayActive' = markerValid
          /\ reorgPivot' = IF markerValid THEN markerPivot ELSE 0
    /\ crashed' = FALSE
    /\ justRecovered' = TRUE
    /\ layerOrder' = <<>>
    /\ validatedLive' = {}
    /\ cacheEpoch' = NextEpoch
    /\ flatCacheValid' = FALSE
    /\ flatCacheTip' = 0
    /\ flatCacheSlotVal' = 0
    /\ flatCacheEpoch' = NextEpoch
    /\ UNCHANGED <<
           activePayload, activeSubmitted, persistedHeaders, stashedMarkers,
           verifiedHistory, execReady, responseProvenanceValid,
           stagingInFlight, stagingAddedBuf, buffered, pendingTrie,
           persistQueue, workerFlushPending, flushErrPending, diskTrieRoot,
           validWasStaged, reorgInProgress, reorgIsOverlay, reorgTarget,
           markerPivot, markerOldTip, stashPivot, reorgStep, reorgMarkerActive,
           pendingFillActive, pendingFillVal, pendingFillEpoch,
           pendingFillValid, staleReadObserved, expectedRecoveryHead
       >>

Next ==
    \/ \E b \in NonGenesis : NewPayloadArrive(b)
    \/ StashUnvalidatedHeader(2)
    \/ \E b \in ValidBlks : ExecuteAndVerify(b)
    \/ RejectInvalidPayload(InvalidBlk)
    \/ ReturnAcceptedOrSyncing
    \/ \E b \in ValidBlks : StageBegin(b)
    \/ \E b \in ValidBlks : StageCommitQueue(b)
    \/ \E b \in ValidBlks : StageRollback(b)
    \/ \E b \in ValidBlks : ReturnValid(b)
    \/ ConsumeDeferredFlushError
    \/ PersistInstallLayer
    \/ PersistFlushHeaders
    \/ PersistFlushFail
    \/ \E b \in ValidBlks : CommitTrieToDisk(b)
    \/ \E b \in ValidBlks : EvictLayerCache(b)
    \/ \E b \in ValidBlks : ForkchoiceUpdate(b)
    \/ \E b \in Stashable : StashReplayStart(b)
    \/ \E t \in ValidBlks : DeepReorgStart(t)
    \/ DeepReorgStep
    \/ DeepReorgComplete
    \/ DeepReorgAbort
    \/ DeepReorgAbortOnFlushError
    \/ ReconcileReorgMarker
    \/ \E b \in ValidBlks : RegenerateCanonicalLayer(b)
    \/ FlatStateCacheAttach
    \/ StartCacheFill
    \/ FinishCacheFill
    \/ ReadFlatState
    \/ SigkillCrash
    \/ Recover

Fairness ==
    /\ WF_vars(PersistInstallLayer)
    /\ WF_vars(PersistFlushHeaders)
    /\ WF_vars(DeepReorgStep)
    /\ WF_vars(DeepReorgComplete)
    /\ WF_vars(DeepReorgAbortOnFlushError)
    /\ WF_vars(Recover)

Spec == Init /\ [][Next]_vars /\ Fairness

(* ======================================================================== *)
(* SAFETY INVARIANTS (6)                                                    *)
(* ======================================================================== *)

NeverValidBeforeVerifiedRoot ==
    /\ responseProvenanceValid
    /\ InvalidBlk \notin verifiedHistory
    /\ InvalidBlk \notin validWasStaged

HeadNeverAdvancesPastUnverifiedBlock ==
    /\ (CanonHead = 0 \/ (CanonHead \in verifiedHistory /\ CanonHead \in validWasStaged))
    /\ InvalidBlk \notin {canonical[1], canonical[2], canonical[3]}
    /\ (\A h \in 1..headHeight :
           /\ canonical[h] \in ValidBlks
           /\ ((h = 1 /\ Parent[canonical[1]] = 0) \/ (h > 1 /\ Parent[canonical[h]] = canonical[h - 1])))
    /\ (~crashed => (\A h \in 1..headHeight : canonical[h] \in liveStashed => canonical[h] \in pendingTrie))

HeadAlwaysReadable ==
    (~crashed /\ ~reorgInProgress) => AnchoredToBase(CanonHead)

ReorgNeverLeaksStaleState ==
    /\ ~staleReadObserved
    /\ (~crashed /\ flatCacheValid) => (flatCacheSlotVal = flatCacheTip /\ flatCacheEpoch = cacheEpoch)

CrashRecoversExactLastDurableHead ==
    justRecovered => (/\ CanonHead = expectedRecoveryHead
                      /\ (CanonHead = 0 \/ CanonHead \in persistedHeaders)
                      /\ flushedUpto = Height[CanonHead]
                      /\ (reorgMarkerActive => markerOldTip = diskTrieRoot)
                      /\ reorgOverlayActive = reorgMarkerActive
                      /\ reorgPivot = markerPivot)

(* ======================================================================== *)
(* TEMPORAL LIVENESS PROPERTIES (2)                                         *)
(* ======================================================================== *)

ReorgAlwaysCompletesOrRecovers ==
    [](reorgInProgress => <>(~reorgInProgress))

CrashAlwaysRecovers ==
    [](crashed => <>(~crashed))

=============================================================================
