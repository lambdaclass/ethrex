//! EIP-8141 mempool validation-trace observer.
//!
//! A lightweight, opt-in observer attached to [`VM`](crate::vm::VM) that enforces
//! the ERC-7562-style validation-trace rules during *mempool* simulation of a
//! frame transaction's validation prefix (the verify/pay/deploy frames that must
//! run before the transaction's payer is established). It is a **local peer
//! policy**, never a consensus rule: it is active ONLY behind
//! [`LEVM::simulate_frame_validation_prefix`](crate::vm::VM) (the mempool entry
//! point) and is constructed with [`ValidationObserver::disabled`] everywhere
//! else, so normal block execution and block building pay a single `if active`
//! branch in the dispatch loop and nothing more (mirrors `LevmOpcodeTracer`).
//!
//! ## Deploy-frame state writes
//! The deploy frame may install code at the sender: the observer permits
//! `CREATE`/`CREATE2` and `SSTORE` to the sender's own storage inside it, and
//! bans every other state write. The EIP's rules also name a `SETDELEGATE`
//! operation (EIP-7819) for the deploy frame, which the opcode set does not
//! have, so there is no allowance to model for it. EIP-7851's
//! `SETSELFDELEGATE` (`0xA7`) is banned in every prefix frame, deploy frame
//! included, as `SELFDESTRUCT` is (see `VM::check_validation_banned_opcode`).
//!
//! ## Canonical-pay-frame exemption
//! ERC-7562 exempts the canonical paymaster's pay frame from the storage/call
//! access restrictions (a canonical paymaster is trusted to touch shared
//! reservation state). ethrex cannot resolve the canonical paymaster bytecode
//! (OQ1: not pinned in the draft EIP or any reference implementation), so
//! [`canonical_paymaster_pay_frame`](ValidationObserver::canonical_paymaster_pay_frame)
//! is always `None` here and the exemption never fires. The field and the
//! `current_frame_index == canonical_paymaster_pay_frame` skip are wired up so
//! the exemption flips on for free once the canonical code hash is pinned.

use ethrex_common::{Address, H256};

/// An address `ecrecover` recovered during prefix simulation (EIP-8151).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveredSigner {
    pub address: Address,
    /// Index of the frame that recovered it.
    pub frame_index: usize,
    /// Whether the recovered digest is the transaction's signature hash.
    pub over_sig_hash: bool,
}

/// A validation-trace rule violation detected during prefix simulation.
///
/// The first violation observed is recorded; the simulation harness treats any
/// recorded violation as a failed validation (the transaction is rejected from
/// the mempool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameSimViolation {
    /// A banned opcode was executed (carries the raw opcode byte). The banned
    /// set is enforced in the dispatch loop; see
    /// [`VM::run_execution`](crate::vm::VM::run_execution).
    BannedOpcode(u8),
    /// A state write (`SSTORE`/`CREATE`/`CREATE2`) occurred outside the deploy
    /// frame, or an `SSTORE` inside the deploy frame targeted storage other than
    /// the sender's own account.
    StateWriteOutsideDeploy,
    /// An `SLOAD` read storage of an account other than the sender.
    StorageReadNonSender,
    /// A `CALL`/`CALLCODE`/`DELEGATECALL`/`STATICCALL`/`EXTCODE*` referenced a
    /// target that does not exist (no code, no balance, no nonce, not a
    /// precompile) or that is EIP-7702-delegated; carries the offending target.
    CallToNonexistentOrDelegated(Address),
    /// A deploy frame finished without leaving non-empty code installed at the
    /// sender's address.
    DeployInstalledNoCode,
}

/// EIP-8141 validation-trace observer. Inert (`active == false`) in every VM
/// construction except mempool prefix simulation.
///
/// The dispatch-loop and handler hooks read this only behind
/// `if self.validation_observer.active`, so an inactive observer has zero
/// overhead on the perf-sensitive execution path (one branch), exactly like
/// [`LevmOpcodeTracer`](crate::opcode_tracer::LevmOpcodeTracer).
#[derive(Debug, Clone)]
pub struct ValidationObserver {
    /// Whether this observer is active. `false` disables every hook.
    pub active: bool,
    /// The frame transaction's sender. SLOAD/SSTORE are restricted to this
    /// address; CALL/EXTCODE targets equal to this address are exempt.
    pub sender: Address,
    /// Index (into `FrameTransaction.frames`) of the deploy frame, if the
    /// prefix has one. `SSTORE`/`CREATE`/`CREATE2` are allowed only while this
    /// frame is executing.
    pub deploy_frame_index: Option<usize>,
    /// Index of the currently executing prefix frame. Set by the harness before
    /// each frame runs.
    pub current_frame_index: usize,
    /// Execution mode of the currently executing prefix frame (raw `mode` byte:
    /// 0 = DEFAULT, 1 = VERIFY, 2 = SENDER). Set by the harness before each
    /// frame runs.
    pub current_frame_mode: u8,
    /// `EXPIRY_VERIFIER`. `TIMESTAMP` is permitted only when
    /// `current_call_frame.code_address` equals this value, which allows TIMESTAMP
    /// inside a nested call *into* the verifier while correctly banning it in any
    /// callee of an expiry frame that routes execution elsewhere (an under-reject the
    /// per-top-frame boolean could not prevent). Matching the address is matching the
    /// canonical code: the address belongs to a keyless deployment transaction, so
    /// that code is the only code it can ever hold.
    pub expiry_verifier: Address,
    /// Index of the canonical paymaster's pay frame, if any. Always `None`
    /// (OQ1, see module docs); the access-restriction skip is wired for the
    /// future canonical-paymaster case.
    pub canonical_paymaster_pay_frame: Option<usize>,
    /// The opcode byte executed on the previous dispatch-loop iteration. Used to
    /// enforce the `GAS` sequential rule (`GAS` is allowed only immediately
    /// before a `*CALL`). Reset each iteration.
    pub last_opcode: u8,
    /// Sender storage slots touched (read or written) during the prefix. Recorded
    /// for the admission-time revalidation affected-set (Phase 3).
    pub touched_sender_slots: Vec<H256>,
    /// Set while the default code reads the key of a keyed account from its
    /// storage (EIP-8141 `account_key`). Those reads are protocol-defined, so a
    /// keyed payer's key slots are allowed and recorded in `key_slots` rather
    /// than reported as a read of storage other than the sender's.
    pub native_key_read: bool,
    /// The key slots of keyed accounts other than the sender that the default
    /// code read: the transaction depends on them as it depends on the sender's
    /// slots.
    pub key_slots: Vec<(Address, H256)>,
    /// The addresses `ecrecover` recovered and checked the code of (EIP-8151),
    /// other than the sender, each with the index of the frame that recovered it
    /// and whether the recovery was over the transaction's signature hash. The
    /// pool limits how many pending transactions depend on one such address.
    pub recovered_signers: Vec<RecoveredSigner>,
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
            deploy_frame_index: None,
            current_frame_index: 0,
            current_frame_mode: 0,
            expiry_verifier: Address::zero(),
            canonical_paymaster_pay_frame: None,
            last_opcode: 0,
            touched_sender_slots: Vec::new(),
            native_key_read: false,
            key_slots: Vec::new(),
            recovered_signers: Vec::new(),
            violation: None,
        }
    }

    /// Returns an active observer for simulating the validation prefix of a
    /// frame transaction sent by `sender`, whose deploy frame (if any) is at
    /// `deploy_frame_index`.
    pub fn new(
        sender: Address,
        deploy_frame_index: Option<usize>,
        expiry_verifier: Address,
    ) -> Self {
        Self {
            active: true,
            sender,
            deploy_frame_index,
            current_frame_index: 0,
            current_frame_mode: 0,
            expiry_verifier,
            canonical_paymaster_pay_frame: None,
            last_opcode: 0,
            touched_sender_slots: Vec::new(),
            native_key_read: false,
            key_slots: Vec::new(),
            recovered_signers: Vec::new(),
            violation: None,
        }
    }

    /// Records an address `ecrecover` recovered in the current frame, unless it
    /// is the sender, whose code the transaction already depends on.
    pub fn record_recovered_signer(&mut self, address: Address, over_sig_hash: bool) {
        if address == self.sender {
            return;
        }
        let signer = RecoveredSigner {
            address,
            frame_index: self.current_frame_index,
            over_sig_hash,
        };
        if !self.recovered_signers.contains(&signer) {
            self.recovered_signers.push(signer);
        }
    }

    /// Records the first violation observed; later violations are ignored (the
    /// transaction is already rejected).
    pub fn record_violation(&mut self, violation: FrameSimViolation) {
        if self.violation.is_none() {
            self.violation = Some(violation);
        }
    }

    /// Whether the currently executing frame is the canonical paymaster pay
    /// frame (always `false` while `canonical_paymaster_pay_frame` is `None`).
    pub fn in_canonical_pay_frame(&self) -> bool {
        self.canonical_paymaster_pay_frame == Some(self.current_frame_index)
    }

    /// EIP-8141 validation-trace `SLOAD` check (mempool simulation only).
    ///
    /// `SLOAD` is restricted to the transaction sender's own storage unless the
    /// executing frame is the canonical paymaster pay frame.
    pub(crate) fn check_sload(&mut self, address: Address, slot: H256) {
        if self.in_canonical_pay_frame() {
            return;
        }
        if address == self.sender {
            self.touched_sender_slots.push(slot);
        } else if self.native_key_read {
            if !self.key_slots.contains(&(address, slot)) {
                self.key_slots.push((address, slot));
            }
        } else {
            self.record_violation(FrameSimViolation::StorageReadNonSender);
        }
    }

    /// Whether the currently executing frame is the deploy frame.
    pub fn in_deploy_frame(&self) -> bool {
        self.deploy_frame_index == Some(self.current_frame_index)
    }
}
