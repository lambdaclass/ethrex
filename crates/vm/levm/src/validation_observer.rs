//! EIP-8141 mempool validation-trace observer.
//!
//! A lightweight, opt-in observer attached to [`VM`](crate::vm::VM) that enforces
//! the public mempool's trace rules (EIP-8141 §Mempool, Validation Prefix) while
//! the mempool simulates the sender's `VERIFY` frame, the frame of the validation
//! prefix that approves execution and payment. It is a **local peer policy**,
//! never a consensus rule: the mempool simulation turns it on for that frame
//! alone, and it is constructed with [`ValidationObserver::disabled`] everywhere
//! else, so block execution and block building pay a single `if active` branch in
//! the dispatch loop and nothing more (mirrors `LevmOpcodeTracer`).
//!
//! The proof frames before the sender's `VERIFY` frame target protocol verifiers,
//! which the mempool verifies natively before reading any state, and the expiry
//! verifier frame runs canonical code whose only dependency is the block
//! timestamp, so neither is traced.
//!
//! A `VERIFY` frame runs as a `STATICCALL`, so the static execution rules already
//! halt every state write in it. On top of them the frame may not read storage
//! outside the sender, read a balance or another account's code, read the chain or
//! the block, call anything but a precompile the pure context permits, read the
//! gas left except right before such a call, or read a completed frame's execution
//! gas usage. See [`VM::check_validation_banned_opcode`](crate::vm::VM).

use ethrex_common::{Address, H256};

/// A validation-trace rule violation detected while simulating the sender's
/// `VERIFY` frame.
///
/// The first violation observed is recorded; the simulation treats any recorded
/// violation as a failed validation (the transaction is rejected from the
/// mempool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameSimViolation {
    /// A banned opcode was executed (carries the raw opcode byte): a balance,
    /// code, chain or block read, a call other than a `STATICCALL`, or a `GAS`
    /// that does not immediately precede a permitted `STATICCALL`.
    BannedOpcode(u8),
    /// An `SLOAD` read storage of an account other than the sender.
    StorageReadOutsideSender,
    /// A `STATICCALL` to an account other than a precompile the pure context
    /// permits; carries the callee.
    StaticCallOutsidePureContext(Address),
    /// `FRAMEPARAM` read `FRAMEPARAM_EXECUTION_GAS_USED` of a frame.
    ExecutionGasUsedRead,
}

/// EIP-8141 validation-trace observer. Inert (`active == false`) in every VM
/// construction and frame except the sender's `VERIFY` frame in mempool
/// simulation.
///
/// The dispatch-loop and handler hooks read this only behind
/// `if self.validation_observer.active`, so an inactive observer has zero
/// overhead on the perf-sensitive execution path (one branch), exactly like
/// [`LevmOpcodeTracer`](crate::opcode_tracer::LevmOpcodeTracer).
#[derive(Debug, Clone)]
pub struct ValidationObserver {
    /// Whether this observer is active. `false` disables every hook.
    pub active: bool,
    /// The frame transaction's sender, the only account whose storage the frame
    /// may read.
    pub sender: Address,
    /// The opcode byte executed on the previous dispatch-loop iteration, or 0.
    /// Used to enforce that `GAS` immediately precedes a permitted `STATICCALL`.
    pub last_opcode: u8,
    /// Sender storage slots the frame read, each listed once in the order first
    /// read, the slots of a keyed sender's key among them: the transaction's
    /// storage dependencies.
    pub touched_sender_slots: Vec<H256>,
    /// First violation observed, if any.
    pub violation: Option<FrameSimViolation>,
}

impl ValidationObserver {
    /// Returns an inactive observer. No allocations; zero overhead on the hot
    /// path (every hook is gated by `if active`).
    pub fn disabled() -> Self {
        Self {
            active: false,
            sender: Address::zero(),
            last_opcode: 0,
            touched_sender_slots: Vec::new(),
            violation: None,
        }
    }

    /// Returns an observer for simulating the validation prefix of a frame
    /// transaction sent by `sender`, inactive until the simulation reaches the
    /// sender's `VERIFY` frame.
    pub fn new(sender: Address) -> Self {
        Self {
            sender,
            ..Self::disabled()
        }
    }

    /// Records the first violation observed; later violations are ignored (the
    /// transaction is already rejected).
    pub fn record_violation(&mut self, violation: FrameSimViolation) {
        if self.violation.is_none() {
            self.violation = Some(violation);
        }
    }

    /// EIP-8141 validation-trace `SLOAD` check (mempool simulation only): storage
    /// of the sender only, each slot recorded as a dependency.
    pub(crate) fn check_sload(&mut self, address: Address, slot: H256) {
        if address != self.sender {
            self.record_violation(FrameSimViolation::StorageReadOutsideSender);
        } else if !self.touched_sender_slots.contains(&slot) {
            self.touched_sender_slots.push(slot);
        }
    }
}
