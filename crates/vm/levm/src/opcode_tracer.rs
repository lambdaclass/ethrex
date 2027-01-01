use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    tracing::{MemoryChunk, OpcodeStep, OpcodeTraceResult},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The slots of one contract that a trace has seen, with their latest values.
type ContractStorage = Arc<BTreeMap<H256, H256>>;

/// Configuration for the per-opcode (EIP-3155) tracer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpcodeTracerConfig {
    /// When true, stack values are not included in each step.
    pub disable_stack: bool,
    /// When true, memory contents are included in each step.
    pub enable_memory: bool,
    /// When true, storage diffs at SLOAD/SSTORE steps are not captured.
    pub disable_storage: bool,
    /// When true, return data from the previous sub-call is included.
    pub enable_return_data: bool,
    /// Maximum number of log entries to collect.  0 = unlimited.
    pub limit: usize,
}

/// Snapshot of [`LevmOpcodeTracer`] state so an aborted or unwinding transaction can roll back
/// partial opcode trace entries cleanly.
#[derive(Debug, Clone)]
pub(crate) struct OpcodeTracerCheckpoint {
    logs_len: usize,
    output: Vec<u8>,
    output_ptr: usize,
    output_len: usize,
    error: Option<String>,
    gas_used: u64,
    last_opcode_gas_cost: Option<u64>,
    last_step_index: Option<usize>,
    cumulative_storage: Option<Arc<BTreeMap<Address, ContractStorage>>>,
}

/// Per-opcode (EIP-3155) tracer, emitted under the de-facto cross-client
/// `structLogger` wrapper shape.
///
/// Use `LevmOpcodeTracer::disabled()` when tracing is not wanted;
/// the dispatch-loop guard is a single `if self.opcode_tracer.active` branch
/// with no other overhead on the fast path.
#[derive(Debug)]
pub struct LevmOpcodeTracer {
    /// Whether this tracer is active.
    pub active: bool,
    /// Configuration.
    pub cfg: OpcodeTracerConfig,
    /// Collected per-step entries.
    pub logs: Vec<OpcodeStep>,
    /// Final output bytes (from RETURN / REVERT).
    pub output: Bytes,
    /// Top-level error string, if the transaction reverted.
    pub error: Option<String>,
    /// Gas used by the transaction.
    pub gas_used: u64,
    /// Explicit gas cost written by CALL/CALLCODE/DELEGATECALL/STATICCALL/CREATE/CREATE2
    /// handlers before invoking the child frame, and by `jump()` when JUMP/JUMPI is
    /// fused with JUMPDEST under active tracing.  The dispatch loop prefers this value
    /// over the (incorrect) gas-diff that would include forwarded gas.
    pub last_opcode_gas_cost: Option<u64>,
    /// Index in `logs` of the entry that the next `finalize_step` should patch.
    /// `Some(i)` is set by `pre_step_capture` after a push; `None` after the
    /// `limit` cap is reached (so `finalize_step` is a no-op).  Synthesized
    /// steps (e.g. fused JUMPDEST) push directly without touching this index,
    /// preserving the parent opcode's pending finalize target.
    pub last_step_index: Option<usize>,
    /// Per contract, every storage slot touched by an SLOAD/SSTORE so far in this
    /// transaction, with the most recent value observed. Each SLOAD/SSTORE step has a
    /// snapshot of the map of its contract under its `storage` field, so slots add up
    /// over the calls into a contract and never mix with those of another one. What a frame
    /// accessed stays here when that frame reverts later, as in geth.
    /// Shared with the steps that have it: a step that leaves the map as it was
    /// takes another reference, and only a step that changes it copies the map.
    ///
    /// `None` when the tracer is disabled — no heap allocation, no `Arc` refcount
    /// bounce in `checkpoint()` / `rollback()` / `drop()`.
    pub cumulative_storage: Option<Arc<BTreeMap<Address, ContractStorage>>>,
    /// The slot that the step in progress changed in the map, and its value before, `None` if
    /// it was not there. An SLOAD or SSTORE that halts its frame did not access the slot.
    storage_undo: Option<(Address, H256, Option<H256>)>,
    /// Set by the handler of bytes that are no opcode at the fork of the block.
    pub(crate) undefined_opcode: bool,
}

impl LevmOpcodeTracer {
    /// Returns an inactive tracer.  No allocations; zero overhead on the hot path.
    pub fn disabled() -> Self {
        Self {
            active: false,
            cfg: OpcodeTracerConfig::default(),
            logs: Vec::new(),
            output: Bytes::new(),
            error: None,
            gas_used: 0,
            last_opcode_gas_cost: None,
            last_step_index: None,
            cumulative_storage: None,
            storage_undo: None,
            undefined_opcode: false,
        }
    }

    /// Returns an active tracer with the given config.
    pub fn new(cfg: OpcodeTracerConfig) -> Self {
        Self {
            active: true,
            cfg,
            logs: Vec::new(),
            output: Bytes::new(),
            error: None,
            gas_used: 0,
            last_opcode_gas_cost: None,
            last_step_index: None,
            cumulative_storage: Some(Arc::default()),
            storage_undo: None,
            undefined_opcode: false,
        }
    }

    /// Captures pre-step state, building and buffering an `OpcodeStep` entry.
    ///
    /// Called BEFORE the opcode executes.  `pc` must be the address of the
    /// current opcode (before `advance_pc()`).
    ///
    /// `stack_view` must already be bottom-first (caller reverses LEVM's top-first
    /// layout) and empty when `cfg.disable_stack` is true.
    ///
    /// `memory_view` is the live byte slice for the current frame (caller provides
    /// this only when `cfg.enable_memory` is true; otherwise pass `&[]`).
    ///
    /// `storage_kv` is pre-fetched by the caller via `read_storage_for_trace`; it is
    /// `None` for all opcodes except SLOAD/SSTORE (or when storage capture is disabled).
    #[expect(
        clippy::too_many_arguments,
        reason = "all fields are required per-step state from the dispatch-loop hook"
    )]
    pub fn pre_step_capture(
        &mut self,
        pc: u64,
        opcode: u8,
        gas: u64,
        depth: u32,
        refund: u64,
        stack_view: &[U256],
        memory_view: &[u8],
        mem_size: u64,
        return_data: &Bytes,
        storage_kv: Option<(Address, H256, H256)>,
    ) {
        self.undefined_opcode = false;
        self.storage_undo = None;
        // Update the cumulative storage map BEFORE the limit check so that the
        // observed slot value is preserved even when a later step is dropped by
        // the limit cap. Lazily initializes the map on the first storage-touching step.
        if let Some((contract, key, value)) = storage_kv {
            let contracts = self.cumulative_storage.get_or_insert_with(Arc::default);
            let before = contracts.get(&contract).and_then(|slots| slots.get(&key));
            if before != Some(&value) {
                // Only the slot is kept for the undo: another reference to the map would make
                // every change copy it, also when no step holds it any more.
                self.storage_undo = Some((contract, key, before.copied()));
                let slots = Arc::make_mut(contracts).entry(contract).or_default();
                Arc::make_mut(slots).insert(key, value);
            }
        }

        // Enforce limit: stop appending once the cap is reached. Clearing the
        // patch index ensures `finalize_step` does not clobber the last retained
        // step on subsequent opcodes.
        if self.cfg.limit > 0 && self.logs.len() >= self.cfg.limit {
            self.last_step_index = None;
            return;
        }

        let mut log = build_step(
            &self.cfg,
            pc,
            opcode,
            gas,
            /* gas_cost */ 0, // patched in finalize_step
            depth,
            refund,
            stack_view,
            memory_view,
            mem_size,
            return_data,
            // The storage field is filled in below.
            None,
        );

        // SLOAD/SSTORE steps embed the cumulative map rather than the single slot
        // they touched, as structLogger output does. Building the step without it
        // and sharing the snapshot here spares a single-slot map per step.
        if let Some((contract, ..)) = storage_kv
            && let Some(slots) = self
                .cumulative_storage
                .as_ref()
                .and_then(|c| c.get(&contract))
        {
            log.storage = Some(Arc::clone(slots));
        }

        self.last_step_index = Some(self.logs.len());
        self.logs.push(log);
    }

    /// Captures the current opcode-tracer state so an aborted transaction can roll back steps.
    /// Copies non-empty `output` into a plain `Vec<u8>` (empty `Vec::new()` in the common case)
    /// and records the original `(ptr, len)` identity so rollback skips overwriting an unchanged
    /// pre-existing `Bytes` buffer.
    #[inline]
    pub(crate) fn checkpoint(&self) -> OpcodeTracerCheckpoint {
        OpcodeTracerCheckpoint {
            logs_len: self.logs.len(),
            output: if self.output.is_empty() {
                Vec::new()
            } else {
                self.output.to_vec()
            },
            output_ptr: self.output.as_ptr().addr(),
            output_len: self.output.len(),
            error: self.error.clone(),
            gas_used: self.gas_used,
            last_opcode_gas_cost: self.last_opcode_gas_cost,
            last_step_index: self.last_step_index,
            cumulative_storage: self.cumulative_storage.as_ref().map(Arc::clone),
        }
    }

    /// Rolls the opcode tracer back to `checkpoint`, discarding steps from an aborted transaction.
    #[inline]
    pub(crate) fn rollback(&mut self, checkpoint: OpcodeTracerCheckpoint) {
        self.logs.truncate(checkpoint.logs_len);
        if (self.output.as_ptr().addr(), self.output.len())
            != (checkpoint.output_ptr, checkpoint.output_len)
            || self.output.as_ref() != checkpoint.output.as_slice()
        {
            self.output = Bytes::from(checkpoint.output);
        }
        self.error = checkpoint.error;
        self.gas_used = checkpoint.gas_used;
        self.last_opcode_gas_cost = checkpoint.last_opcode_gas_cost;
        self.last_step_index = checkpoint.last_step_index;
        self.cumulative_storage = checkpoint.cumulative_storage;
        self.storage_undo = None;
        self.undefined_opcode = false;
    }

    /// Removes the uncommitted pre-step entry captured for an instruction whose execution was
    /// aborted and rewound (e.g., cooperative cancellation or callback panic unwind) so resuming
    /// execution never leaves an incomplete or duplicate trace step.
    #[inline]
    pub(crate) fn rollback_last_step(&mut self) {
        if let Some(idx) = self.last_step_index.take()
            && idx.saturating_add(1) == self.logs.len()
        {
            self.logs.pop();
        }
    }

    /// Records no step for the opcode about to run, and makes the following
    /// `finalize_step` a no-op so it cannot patch an earlier entry.
    ///
    /// Used for the implicit STOP of a frame whose code is empty, which geth's
    /// tracers never see because geth does not run the interpreter for it.
    pub fn skip_step(&mut self) {
        self.last_step_index = None;
    }

    /// Patches the entry recorded by the most recent `pre_step_capture` with the
    /// actual gas cost, the post-execution refund counter, and any step-level
    /// error string. Called immediately after the opcode handler returns.
    ///
    /// `refund_after` is for EIP-3155 traces, where the refund counter of a step is the
    /// value *after* the opcode's gas+refund accounting has been applied. `debug_trace*`
    /// gives the one before, which `pre_step_capture` recorded. For opcodes that don't mutate the refund
    /// counter (every opcode except SSTORE and pre-London SELFDESTRUCT) this is
    /// a no-op since the captured pre-op refund already equals the post-op one.
    ///
    /// No-op when the most recent `pre_step_capture` did not push (limit reached).
    /// Synthesized entries (e.g. fused JUMPDEST) push directly into `logs` without
    /// updating `last_step_index`, so this still patches the correct parent entry.
    ///
    /// `halted` says that the opcode halted its frame exceptionally. It did not access its slot
    /// then, so later steps do not show it. This step keeps the snapshot with the slot it tried,
    /// for EIP-3155 traces.
    pub fn finalize_step(
        &mut self,
        gas_cost: u64,
        refund_after: u64,
        error: Option<&str>,
        halted: bool,
    ) {
        let undefined = std::mem::take(&mut self.undefined_opcode);
        let undo = self.storage_undo.take();
        if halted
            && let Some((contract, key, before)) = undo
            && let Some(contracts) = &mut self.cumulative_storage
            && let Some(slots) = Arc::make_mut(contracts).get_mut(&contract)
        {
            let slots = Arc::make_mut(slots);
            match before {
                Some(value) => slots.insert(key, value),
                None => slots.remove(&key),
            };
        }
        let Some(idx) = self.last_step_index.take() else {
            return;
        };
        if let Some(log) = self.logs.get_mut(idx) {
            log.gas_cost = gas_cost;
            log.refund = refund_after;
            log.halted = halted;
            // 0xfe is the one byte that is defined to be invalid.
            log.undefined = undefined && log.op != 0xfe;
            log.error = error.map(str::to_owned);
        }
    }

    /// Pushes a fully-formed synthetic step (used for fused JUMPDEST under JUMP/JUMPI).
    ///
    /// Does **not** update `last_step_index`, so the pending `finalize_step` for the
    /// parent opcode continues to patch the parent's entry. The limit cap is honored
    /// — synthetic pushes are dropped once `cfg.limit` is reached.
    pub fn synthesize_step(&mut self, step: OpcodeStep) {
        if self.cfg.limit > 0 && self.logs.len() >= self.cfg.limit {
            return;
        }
        self.logs.push(step);
    }

    /// Pushes a synthetic step and makes it the target of the next `finalize_step`.
    ///
    /// Used when the synthetic step is the one that faulted, so the dispatch
    /// loop's post-step hook patches the error onto it rather than onto the
    /// parent opcode that fused it. Returns `false` when the `limit` cap dropped
    /// the push.
    ///
    /// Either way the next `finalize_step` will not reach the parent: on a drop
    /// the patch index is cleared, the same way `pre_step_capture` clears it at
    /// the cap. Leaving it on the parent would write the dropped step's error
    /// onto a record that is inside the cap and error-free in the uncapped log,
    /// so a capped log would no longer be a prefix of the uncapped one.
    pub fn synthesize_faulting_step(&mut self, step: OpcodeStep) -> bool {
        if self.cfg.limit > 0 && self.logs.len() >= self.cfg.limit {
            self.last_step_index = None;
            return false;
        }
        self.last_step_index = Some(self.logs.len());
        self.logs.push(step);
        true
    }

    /// Assembles the final `OpcodeTraceResult` after the transaction finishes.
    pub fn take_result(&mut self) -> OpcodeTraceResult {
        OpcodeTraceResult {
            pass: self.error.is_none(),
            gas_used: self.gas_used,
            output: std::mem::take(&mut self.output),
            steps: std::mem::take(&mut self.logs),
        }
    }
}

/// Constructs an [`OpcodeStep`] from raw VM state. Shared between the
/// dispatch-loop hook (`pre_step_capture`) and synthetic-step builders
/// (e.g. fused JUMPDEST under JUMP/JUMPI). Callers pass `gas_cost = 0` when
/// they intend to patch it later in `finalize_step`; synthetic steps pass the
/// known cost directly.
#[expect(
    clippy::too_many_arguments,
    reason = "all fields are required per-step state captured from VM"
)]
pub fn build_step(
    cfg: &OpcodeTracerConfig,
    pc: u64,
    opcode: u8,
    gas: u64,
    gas_cost: u64,
    depth: u32,
    refund: u64,
    stack_view: &[U256],
    memory_view: &[u8],
    mem_size: u64,
    return_data: &Bytes,
    storage_kv: Option<(H256, H256)>,
) -> OpcodeStep {
    // Stack: Some(vec) when capture enabled; None when disabled.
    let stack = if !cfg.disable_stack {
        Some(stack_view.to_vec())
    } else {
        None
    };

    // Memory: chunked 32-byte slices when enabled; field omitted otherwise.
    // When enabled and memory is empty, emit `Some(vec![])` so the field
    // stays present (an empty array signals "captured, just empty").
    let memory = if cfg.enable_memory {
        if memory_view.is_empty() {
            Some(vec![])
        } else {
            let chunks = memory_view
                .chunks(32)
                .map(|c| {
                    let mut arr = [0u8; 32];
                    if let Some(dst) = arr.get_mut(..c.len()) {
                        dst.copy_from_slice(c);
                    }
                    MemoryChunk(arr)
                })
                .collect();
            Some(chunks)
        }
    } else {
        None
    };

    // Storage: presence/absence of `storage_kv` is what signals "this step
    // touches storage". Callers from `pre_step_capture` overwrite this with a
    // snapshot of the tracer's cumulative storage map; callers from synthetic-
    // step paths (e.g. fused JUMPDEST) pass `None` and get `None` here.
    let storage = storage_kv.map(|(key, value)| Arc::new(BTreeMap::from([(key, value)])));

    // returnData: actual bytes when enabled; empty Bytes otherwise.
    let return_data_field = if cfg.enable_return_data {
        return_data.clone()
    } else {
        Bytes::new()
    };

    OpcodeStep {
        pc,
        op: opcode,
        gas,
        gas_cost,
        mem_size,
        depth,
        return_data: return_data_field,
        refund,
        refund_before: refund,
        halted: false,
        undefined: false,
        stack,
        memory,
        storage,
        error: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    /// The slots of the zero address that `tracer` has seen.
    fn slots(tracer: &LevmOpcodeTracer) -> &BTreeMap<H256, H256> {
        &tracer.cumulative_storage.as_ref().unwrap()[&Address::zero()]
    }

    /// Records one step of `opcode` touching `storage_kv`, as the dispatch loop does.
    fn capture(tracer: &mut LevmOpcodeTracer, opcode: u8, storage_kv: Option<(H256, H256)>) {
        let storage_kv = storage_kv.map(|(key, value)| (Address::zero(), key, value));
        tracer.pre_step_capture(0, opcode, 100, 1, 0, &[], &[], 0, &Bytes::new(), storage_kv);
    }

    /// Steps SHALL share one storage snapshot until a step changes the cumulative map,
    /// and each step SHALL keep the map as it stood at that step.
    #[test]
    fn storage_snapshots_are_shared_until_the_map_changes() {
        let mut tracer = LevmOpcodeTracer::new(OpcodeTracerConfig::default());
        let (sload, sstore, push1) = (0x54, 0x55, 0x60);
        capture(&mut tracer, sload, Some((slot(1), slot(10))));
        capture(&mut tracer, sload, Some((slot(1), slot(10))));
        capture(&mut tracer, push1, None);
        capture(&mut tracer, sstore, Some((slot(2), slot(20))));
        capture(&mut tracer, sload, Some((slot(2), slot(20))));
        capture(&mut tracer, sstore, Some((slot(1), slot(11))));
        let steps = tracer.take_result().steps;

        let storage = |index: usize| steps[index].storage.as_ref();
        let same = |a: usize, b: usize| Arc::ptr_eq(storage(a).unwrap(), storage(b).unwrap());
        assert!(same(0, 1), "an SLOAD of a known value shares the snapshot");
        assert!(storage(2).is_none(), "a step without storage carries none");
        assert!(!same(1, 3), "a new slot copies the map");
        assert!(
            same(3, 4),
            "reading back the written value shares the snapshot"
        );
        assert!(!same(4, 5), "a changed value copies the map");

        let expected: [&[(u64, u64)]; 6] = [
            &[(1, 10)],
            &[(1, 10)],
            &[],
            &[(1, 10), (2, 20)],
            &[(1, 10), (2, 20)],
            &[(1, 11), (2, 20)],
        ];
        for (index, pairs) in expected.iter().enumerate() {
            if index == 2 {
                continue;
            }
            let map: BTreeMap<H256, H256> = pairs
                .iter()
                .map(|(key, value)| (slot(*key), slot(*value)))
                .collect();
            assert_eq!(storage(index).map(|map| &**map), Some(&map), "step {index}");
        }
    }

    /// The slots of two contracts SHALL NOT mix. A step that halts its frame SHALL have the slot
    /// it tried, for EIP-3155 traces, and leave nothing behind for later steps.
    #[test]
    fn storage_is_kept_per_contract_and_without_halted_steps() {
        let mut tracer = LevmOpcodeTracer::new(OpcodeTracerConfig::default());
        let (one, two) = (Address::repeat_byte(1), Address::repeat_byte(2));
        let mut step = |contract, key, value, halted: bool| {
            let kv = Some((contract, slot(key), slot(value)));
            tracer.pre_step_capture(0, 0x55, 100, 1, 0, &[], &[], 0, &Bytes::new(), kv);
            tracer.finalize_step(1, 0, halted.then_some("Out Of Gas"), halted);
        };
        step(one, 1, 10, false);
        step(two, 1, 20, false);
        step(one, 1, 11, true);
        step(two, 9, 90, true);
        step(one, 2, 12, false);
        step(two, 2, 22, false);
        let expected: [Option<&[(u64, u64)]>; 6] = [
            Some(&[(1, 10)]),
            Some(&[(1, 20)]),
            Some(&[(1, 11)]),
            Some(&[(1, 20), (9, 90)]),
            Some(&[(1, 10), (2, 12)]),
            Some(&[(1, 20), (2, 22)]),
        ];
        for (index, (step, pairs)) in tracer.take_result().steps.iter().zip(expected).enumerate() {
            let pairs =
                pairs.map(|pairs| pairs.iter().map(|(k, v)| (slot(*k), slot(*v))).collect());
            assert_eq!(step.storage.as_deref().cloned(), pairs, "step {index}");
        }
    }

    /// Past the `limit` cap no step holds the map, so a new slot SHALL NOT copy it: a trace of
    /// many slots would take time in the square of their number.
    #[test]
    fn slots_past_the_limit_do_not_copy_the_map() {
        let mut tracer = LevmOpcodeTracer::new(OpcodeTracerConfig {
            limit: 1,
            ..Default::default()
        });
        let step = |tracer: &mut LevmOpcodeTracer, n| {
            capture(tracer, 0x54, Some((slot(n), slot(n))));
            tracer.finalize_step(100, 0, None, false);
        };
        // The first is kept, and the second copies the map that the first one holds.
        step(&mut tracer, 1);
        step(&mut tracer, 2);
        let map: *const _ = slots(&tracer);
        for n in 3..100 {
            step(&mut tracer, n);
            assert!(std::ptr::eq(map, slots(&tracer)), "slot {n}");
        }
        assert_eq!(slots(&tracer).len(), 99);
    }

    /// A step past the `limit` cap SHALL still update the map later steps embed.
    #[test]
    fn steps_past_the_limit_still_update_the_map() {
        let mut tracer = LevmOpcodeTracer::new(OpcodeTracerConfig {
            limit: 1,
            ..Default::default()
        });
        capture(&mut tracer, 0x54, Some((slot(1), slot(10))));
        capture(&mut tracer, 0x55, Some((slot(2), slot(20))));
        assert_eq!(slots(&tracer).len(), 2);
        assert_eq!(tracer.take_result().steps.len(), 1);
    }

    #[test]
    fn disabled_tracer_has_no_cumulative_storage() {
        let tracer = LevmOpcodeTracer::disabled();
        assert!(!tracer.active);
        assert!(tracer.cumulative_storage.is_none());
    }

    #[test]
    fn active_tracer_pre_step_capture_checkpoint_rollback() {
        let mut tracer = LevmOpcodeTracer::new(OpcodeTracerConfig::default());
        assert!(tracer.cumulative_storage.is_some());
        assert!(tracer.cumulative_storage.as_ref().unwrap().is_empty());

        capture(&mut tracer, 0x54, Some((slot(1), slot(10))));
        assert_eq!(tracer.logs.len(), 1);
        assert_eq!(slots(&tracer).len(), 1);

        let cp = tracer.checkpoint();

        capture(&mut tracer, 0x55, Some((slot(2), slot(20))));
        capture(&mut tracer, 0x54, Some((slot(3), slot(30))));
        assert_eq!(tracer.logs.len(), 3);
        assert_eq!(slots(&tracer).len(), 3);

        tracer.rollback(cp);
        assert_eq!(tracer.logs.len(), 1);
        assert_eq!(slots(&tracer).len(), 1);
        assert_eq!(slots(&tracer).get(&slot(1)), Some(&slot(10)));
        assert!(!slots(&tracer).contains_key(&slot(2)));
    }

    #[test]
    fn disabled_tracer_checkpoint_rollback_no_alloc() {
        let tracer = LevmOpcodeTracer::disabled();
        let cp = tracer.checkpoint();
        assert!(cp.cumulative_storage.is_none());

        let mut tracer2 = LevmOpcodeTracer::disabled();
        tracer2.rollback(cp);
        assert!(tracer2.cumulative_storage.is_none());
    }
}
