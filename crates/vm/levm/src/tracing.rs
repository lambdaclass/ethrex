pub use crate::opcode_tracer::{LevmOpcodeTracer, OpcodeTracerConfig};
use crate::{
    errors::{ContextResult, InternalError, TxResult, VMError},
    memory::CallData,
    vm::VM,
};
use bytes::Bytes;
use ethrex_common::{
    Address, U256,
    tracing::{CallLog, CallTraceFrame, CallType},
    types::Log,
};

/// Snapshot of [`LevmCallTracer`] stack depth and parent frame entry counts so an aborted or
/// unwinding frame can roll back both open contexts and child calls/logs already appended to the
/// enclosing frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallTracerCheckpoint {
    depth: usize,
    parent_calls_len: usize,
    parent_logs_len: usize,
    next_log_index: u64,
}

/// Default cap on the bytes a [`LevmCallTracer`] keeps for one transaction.
pub const DEFAULT_MAX_TRACE_BYTES: usize = 256 * 1024 * 1024;

/// Geth's callTracer (https://geth.ethereum.org/docs/developers/evm-tracing/built-in-tracers)
/// Use `LevmCallTracer::disabled()` when tracing is not wanted.
#[derive(Debug, Default)]
pub struct LevmCallTracer {
    /// Stack for tracer callframes, at the end of execution there will be only one element.
    pub callframes: Vec<CallTraceFrame>,
    /// If true, trace only the top call (a.k.a. the external transaction)
    pub only_top_call: bool,
    /// If true, trace logs
    pub with_log: bool,
    /// If active is set to false it won't trace.
    pub active: bool,
    /// Next block-absolute log index to assign (geth's `log.Index`). Seeded with the
    /// count of logs emitted by preceding txs in the block and bumped on each log.
    pub next_log_index: u64,
    /// Bytes of frames, inputs, outputs and logs kept so far.
    pub retained_bytes: usize,
    /// Tracing fails once `retained_bytes` would pass this cap.
    pub max_retained_bytes: usize,
}

impl LevmCallTracer {
    /// `log_index_base` is the number of logs emitted by preceding txs in the block, so
    /// the first log this tx traces gets geth's block-absolute index. Pass 0 when there
    /// is no preceding context (e.g. the first tx, or `with_log` disabled).
    pub fn new(only_top_call: bool, with_log: bool, log_index_base: u64) -> Self {
        LevmCallTracer {
            callframes: vec![],
            only_top_call,
            with_log,
            active: true,
            next_log_index: log_index_base,
            retained_bytes: 0,
            max_retained_bytes: DEFAULT_MAX_TRACE_BYTES,
        }
    }

    /// This is to keep LEVM's code clean, like `self.tracer.enter(...)`,
    /// instead of something more complex or uglier when we don't want to trace.
    /// (For now that we only implement one tracer it may be the most convenient solution)
    pub fn disabled() -> Self {
        LevmCallTracer {
            active: false,
            ..Default::default()
        }
    }

    /// Starts trace call.
    #[inline(always)]
    pub fn enter(
        &mut self,
        call_type: CallType,
        from: Address,
        to: Address,
        value: U256,
        gas: u64,
        input: &CallData,
    ) -> Result<(), VMError> {
        if !self.active {
            return Ok(());
        }
        self.enter_slow(call_type, from, to, value, gas, input)
    }

    #[cold]
    #[inline(never)]
    fn enter_slow(
        &mut self,
        call_type: CallType,
        from: Address,
        to: Address,
        value: U256,
        gas: u64,
        input: &CallData,
    ) -> Result<(), VMError> {
        // geth traces STATICCALL with a nil value; every other call type carries one.
        let value = if matches!(call_type, CallType::STATICCALL) {
            None
        } else {
            Some(value)
        };

        self.retain(size_of::<CallTraceFrame>().saturating_add(input.len()))?;
        let callframe = CallTraceFrame {
            call_type,
            from,
            to: Some(to),
            value,
            gas,
            input: input.to_bytes()?,
            ..Default::default()
        };

        self.callframes.push(callframe);
        Ok(())
    }

    /// Exits trace call.
    /// Has no validations because it's a private method.
    fn exit(
        &mut self,
        gas_used: u64,
        output: Bytes,
        error: Option<String>,
        revert_reason: Option<String>,
    ) -> Result<(), InternalError> {
        self.retain(output.len())?;
        let callframe = self.callframes.last_mut().ok_or(InternalError::CallFrame)?;
        process_output(callframe, gas_used, output, error, revert_reason);

        // Append executed child callframe to its parent; top-level frame stays in place.
        if self.callframes.len() > 1
            && let Some(finished) = self.callframes.pop()
            && let Some(parent_callframe) = self.callframes.last_mut()
        {
            parent_callframe.calls.push(finished);
        }
        Ok(())
    }

    /// Exits trace call using the ContextResult.
    #[inline(always)]
    pub fn exit_context(
        &mut self,
        ctx_result: &ContextResult,
        is_top_call: bool,
    ) -> Result<(), InternalError> {
        if !self.active {
            return Ok(());
        }
        self.exit_context_slow(ctx_result, is_top_call)
    }

    #[cold]
    #[inline(never)]
    fn exit_context_slow(
        &mut self,
        ctx_result: &ContextResult,
        is_top_call: bool,
    ) -> Result<(), InternalError> {
        if is_top_call {
            // After finishing transaction execution clear all logs of callframes that reverted,
            // then assign block-absolute indices to the survivors in emission order.
            //
            // The top frame's own `error` is still unset here — it is applied by the `exit`
            // call at the end of this function, and moving the sweep after that is not an
            // option because `exit` pops the frame. So its failure is read from
            // `ctx_result` and seeded as the sweep's `parent_failed`; without that, a
            // transaction whose top-level frame reverts would keep its logs, while geth
            // drops them. Sub-frames are unaffected either way: they exited earlier, so
            // their own `error` is already set.
            let top_failed = matches!(ctx_result.result, TxResult::Revert(_));
            clear_reverted_logs(self.current_callframe_mut()?, top_failed);
            let mut next_index = self.next_log_index;
            assign_log_indices(self.current_callframe_mut()?, &mut next_index);
            self.next_log_index = next_index;
            // onlyTopCall drops the subcalls only now: the full tree is needed above so
            // the unreported nested logs still consume their block-absolute indices.
            if self.only_top_call {
                let callframe = self.current_callframe_mut()?;
                callframe.calls.clear();
                for log in &mut callframe.logs {
                    log.position = 0;
                }
            }
        }
        // The top-level frame reports the transaction's total gas used, matching the
        // receipt (post-refund). geth does the same: `callstack[0].GasUsed = receipt.GasUsed`.
        // `ctx_result.gas_used` is the EIP-7778 block-accounting value on Amsterdam+ and the
        // pre-refund total elsewhere; `gas_spent` is always the post-refund amount the sender
        // pays. Inner frames keep their own consumed gas (`gas_used`).
        let gas_used = if is_top_call {
            ctx_result.gas_spent
        } else {
            ctx_result.gas_used
        };
        // A successful frame carries the return data; a REVERT with data exposes the
        // data and decodes any `Error(string)` or `Panic(uint256)` revert reason; any
        // other failure (exceptional halt / empty revert) carries neither.
        let output = ctx_result.output.clone().into_bytes();
        let (output, error, revert_reason) = match ctx_result.result {
            TxResult::Revert(ref err) => {
                let error = Some(geth_error_string(err));
                if err.is_revert_opcode() && !output.is_empty() {
                    (output.clone(), error, decode_revert_reason(&output))
                } else {
                    (Bytes::new(), error, None)
                }
            }
            _ => (output, None, None),
        };

        self.exit(gas_used, output, error, revert_reason)
    }

    /// Exits trace call when CALL or CREATE opcodes return early or in case SELFDESTRUCT is called.
    #[inline(always)]
    pub fn exit_early(
        &mut self,
        gas_used: u64,
        error: Option<String>,
    ) -> Result<(), InternalError> {
        if !self.active {
            return Ok(());
        }
        self.exit_early_slow(gas_used, error)
    }

    #[cold]
    #[inline(never)]
    fn exit_early_slow(
        &mut self,
        gas_used: u64,
        error: Option<String>,
    ) -> Result<(), InternalError> {
        // Early-out reasons are internal tokens (e.g. "OutOfFund"); normalize to the
        // geth-compatible error string the callTracer reports.
        let error = error.map(|token| geth_error_from_token(&token));
        self.exit(gas_used, Bytes::new(), error, None)
    }

    /// Registers log when opcode log is executed.
    /// Note: Logs of callframes that reverted will be removed at end of execution.
    #[inline(always)]
    pub fn log(&mut self, log: &Log) -> Result<(), InternalError> {
        if !self.active || !self.with_log {
            return Ok(());
        }
        self.log_slow(log)
    }

    #[cold]
    #[inline(never)]
    fn log_slow(&mut self, log: &Log) -> Result<(), InternalError> {
        let topics_len = log.topics.len().saturating_mul(32);
        self.retain(
            size_of::<CallLog>()
                .saturating_add(topics_len)
                .saturating_add(log.data.len()),
        )?;
        let callframe = self.current_callframe_mut()?;

        let log = CallLog {
            address: log.address,
            topics: log.topics.clone(),
            data: log.data.clone(),
            // Placeholder: the block-absolute index is assigned in `assign_log_indices`
            // after reverted logs are pruned, so surviving logs stay gap-free like geth.
            index: 0,
            position: match callframe.calls.len().try_into() {
                Ok(pos) => pos,
                Err(_) => return Err(InternalError::TypeConversion),
            },
        };

        callframe.logs.push(log);
        Ok(())
    }

    /// Current call-frame nesting depth recorded by the tracer.
    #[inline]
    pub(crate) fn depth(&self) -> usize {
        self.callframes.len()
    }

    /// Captures the current tracer stack depth and parent frame entry counts so an aborted or
    /// unwinding frame can roll back both open contexts and already-appended child traces.
    #[inline]
    pub(crate) fn checkpoint(&self) -> CallTracerCheckpoint {
        let (parent_calls_len, parent_logs_len) = self
            .callframes
            .last()
            .map_or((0, 0), |frame| (frame.calls.len(), frame.logs.len()));
        CallTracerCheckpoint {
            depth: self.callframes.len(),
            parent_calls_len,
            parent_logs_len,
            next_log_index: self.next_log_index,
        }
    }

    /// Rolls the tracer stack back to `checkpoint`, removing both abandoned nested contexts and
    /// any calls/logs appended to the enclosing frame since the checkpoint was taken.
    #[inline]
    pub(crate) fn rollback(&mut self, checkpoint: CallTracerCheckpoint) {
        self.callframes.truncate(checkpoint.depth);
        if let Some(parent) = self.callframes.last_mut() {
            parent.calls.truncate(checkpoint.parent_calls_len);
            parent.logs.truncate(checkpoint.parent_logs_len);
        }
        self.next_log_index = checkpoint.next_log_index;
    }

    /// Charges `bytes` to the retained-data budget, failing once it is exceeded.
    fn retain(&mut self, bytes: usize) -> Result<(), InternalError> {
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        if self.retained_bytes > self.max_retained_bytes {
            return Err(InternalError::msg(
                "callTracer exceeded its limit on retained trace data",
            ));
        }
        Ok(())
    }

    fn current_callframe_mut(&mut self) -> Result<&mut CallTraceFrame, InternalError> {
        self.callframes.last_mut().ok_or(InternalError::CallFrame)
    }
}

fn process_output(
    callframe: &mut CallTraceFrame,
    gas_used: u64,
    output: Bytes,
    error: Option<String>,
    revert_reason: Option<String>,
) {
    callframe.gas_used = gas_used;
    callframe.output = output;
    // geth drops `to` on a failed CREATE/CREATE2 (no contract was deployed).
    if error.is_some() && matches!(callframe.call_type, CallType::CREATE | CallType::CREATE2) {
        callframe.to = None;
    }
    callframe.error = error;
    callframe.revert_reason = revert_reason;
}

/// Maps a LEVM [`VMError`] to the error string geth's callTracer emits (from
/// `core/vm/errors.go`).
///
/// The static errors match geth byte-for-byte. `stack underflow`, `stack overflow`
/// and `invalid opcode` are geth-formatted with operands (`stack underflow (1 <=> 2)`,
/// `invalid opcode: STOP`) that LEVM's unit variants don't carry, so we emit geth's
/// base wording for those. Variants without a geth analogue keep LEVM's own message.
fn geth_error_string(err: &VMError) -> String {
    use crate::errors::ExceptionalHalt::*;
    let mapped = match err {
        VMError::RevertOpcode => "execution reverted",
        VMError::ExceptionalHalt(halt) => match halt {
            OutOfGas => "out of gas",
            InvalidJump => "invalid jump destination",
            OpcodeNotAllowedInStaticContext => "write protection",
            AddressAlreadyOccupied => "contract address collision",
            ContractOutputTooBig => "max code size exceeded",
            InvalidContractPrefix => "invalid code: must not begin with 0xef",
            // geth formats these with operands we don't carry — emit its base wording.
            StackUnderflow => "stack underflow",
            StackOverflow => "stack overflow",
            InvalidOpcode => "invalid opcode",
            // No direct geth analogue; keep LEVM's message.
            VeryLargeNumber | OutOfBounds | Precompile(_) => return err.to_string(),
        },
        _ => return err.to_string(),
    };
    mapped.to_string()
}

/// Maps a CALL/CREATE early-out token (passed to [`LevmCallTracer::exit_early`]) to
/// the geth-compatible error string the callTracer reports.
fn geth_error_from_token(token: &str) -> String {
    match token {
        "OutOfFund" => "insufficient balance for transfer",
        "MaxDepth" => "max call depth exceeded",
        "MaxNonce" => "nonce uint64 overflow",
        "CreateAccExists" => "contract address collision",
        other => return other.to_string(),
    }
    .to_string()
}

/// Decodes the revert data of a reverted frame into the callTracer `revertReason`.
///
/// An `Error(string)` payload gives its message and a `Panic(uint256)` payload gives a
/// short description of its code. Any other payload (e.g. custom errors) and an
/// `Error(string)` with an empty message give `None`, so the field is omitted.
fn decode_revert_reason(output: &[u8]) -> Option<String> {
    // selector("Error(string)") = 0x08c379a0
    const ERROR_SELECTOR: [u8; 4] = [0x08, 0xc3, 0x79, 0xa0];
    // selector("Panic(uint256)") = 0x4e487b71
    const PANIC_SELECTOR: [u8; 4] = [0x4e, 0x48, 0x7b, 0x71];
    let selector = output.get(..4)?;
    if selector == PANIC_SELECTOR {
        // The code is the single 32-byte argument after the selector.
        let code = U256::from_big_endian(output.get(4..36)?);
        return Some(panic_reason(code));
    }
    if selector != ERROR_SELECTOR {
        return None;
    }
    let word_as_usize = |start: usize| -> Option<usize> {
        let word = output.get(start..start.checked_add(32)?)?;
        usize::try_from(U256::from_big_endian(word)).ok()
    };
    // head: offset to the string's dynamic-data region (relative to the args block,
    // i.e. after the 4-byte selector).
    let len_start = 4usize.checked_add(word_as_usize(4)?)?;
    let len = word_as_usize(len_start)?;
    let data_start = len_start.checked_add(32)?;
    let data = output.get(data_start..data_start.checked_add(len)?)?;
    let reason = String::from_utf8(data.to_vec()).ok()?;
    // An empty `Error(string)` message carries no reason, so it is not reported.
    (!reason.is_empty()).then_some(reason)
}

/// Describes a `Panic(uint256)` code with geth's text for each code the Solidity
/// compiler emits (`abi.UnpackRevert`). An unknown code is reported by its value.
fn panic_reason(code: U256) -> String {
    let description = match u64::try_from(code) {
        Ok(0x00) => "generic panic",
        Ok(0x01) => "assert(false)",
        Ok(0x11) => "arithmetic underflow or overflow",
        Ok(0x12) => "division or modulo by zero",
        Ok(0x21) => "enum overflow",
        Ok(0x22) => "invalid encoded storage byte array accessed",
        Ok(0x31) => "out-of-bounds array access; popping on an empty array",
        Ok(0x32) => "out-of-bounds access of an array or bytesN",
        Ok(0x41) => "out of memory",
        Ok(0x51) => "uninitialized function",
        _ => return format!("unknown panic code: {code:#x}"),
    };
    description.to_string()
}

/// Assigns each surviving log its block-absolute `index` (geth's `log.Index`) by walking
/// the frame tree in emission order and counting from `*next`. A log with `position == p`
/// was emitted after `p` subcalls completed, so within a frame the order is: logs at
/// position 0, subcall 0, logs at position 1, subcall 1, …, trailing logs. Because
/// reverted logs were already pruned, the survivors get contiguous, gap-free indices —
/// matching geth, which decrements `logSize` on revert.
fn assign_log_indices(callframe: &mut CallTraceFrame, next: &mut u64) {
    let mut logs = callframe.logs.iter_mut().peekable();
    for (call_idx, subcall) in callframe.calls.iter_mut().enumerate() {
        let call_idx = u64::try_from(call_idx).unwrap_or(u64::MAX);
        while let Some(log) = logs.next_if(|l| l.position == call_idx) {
            log.index = *next;
            *next = next.saturating_add(1);
        }
        assign_log_indices(subcall, next);
    }
    for log in logs {
        log.index = *next;
        *next = next.saturating_add(1);
    }
}

/// Clears logs of any frame that failed *or* whose ancestor failed, since a reverted
/// frame rolls back its whole subtree's state (including subcall logs). Mirrors geth's
/// `clearFailedLogs`, which threads a `parentFailed` flag down the tree.
fn clear_reverted_logs(callframe: &mut CallTraceFrame, parent_failed: bool) {
    let failed = parent_failed || callframe.error.is_some();
    if failed {
        callframe.logs.clear();
    }
    for subcall in &mut callframe.calls {
        clear_reverted_logs(subcall, failed);
    }
}

impl<'a> VM<'a> {
    /// This method is intended to be accessed after transaction execution
    pub fn get_trace_result(&mut self) -> Result<CallTraceFrame, VMError> {
        self.tracer
            .callframes
            .pop()
            .ok_or(InternalError::CallFrame.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enter(tracer: &mut LevmCallTracer, input: &[u8]) -> Result<(), VMError> {
        let input = CallData::Owned(Bytes::copy_from_slice(input));
        let (zero, value) = (Address::zero(), U256::zero());
        tracer.enter(CallType::CALL, zero, zero, value, 0, &input)
    }

    /// A trace whose frames together keep more input than the budget SHALL fail instead of
    /// growing without bound.
    #[test]
    fn many_large_frames_exceed_the_trace_budget() {
        let mut tracer = LevmCallTracer::new(false, false, 0);
        tracer.max_retained_bytes = 8 * 1024 * 1024;
        let input = vec![0u8; 1024 * 1024];
        enter(&mut tracer, &[]).unwrap();
        let result: Result<(), VMError> = (0..16).try_for_each(|_| {
            enter(&mut tracer, &input)?;
            Ok(tracer.exit(0, Bytes::new(), None, None)?)
        });
        assert!(result.is_err(), "kept {} bytes", tracer.retained_bytes);
        assert!(tracer.callframes.first().unwrap().calls.len() < 8);
    }

    /// Output kept by a frame SHALL count toward the same budget as its input.
    #[test]
    fn large_output_exceeds_the_trace_budget() {
        let mut tracer = LevmCallTracer::new(false, false, 0);
        tracer.max_retained_bytes = 1024 * 1024;
        enter(&mut tracer, &[]).unwrap();
        let output = Bytes::from(vec![0u8; 2 * 1024 * 1024]);
        assert!(tracer.exit(0, output, None, None).is_err());
    }
}
