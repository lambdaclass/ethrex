use std::{cell::RefCell, fmt, rc::Rc};

use crate::{
    constants::{MEMORY_EXPANSION_QUOTIENT, WORD_SIZE_IN_BYTES_U64, WORD_SIZE_IN_BYTES_USIZE},
    errors::{ExceptionalHalt, InternalError, VMError},
};
use ExceptionalHalt::OutOfBounds;
use bytes::Bytes;
use ethrex_common::{
    U256,
    utils::{u256_from_big_endian_const, u256_to_big_endian},
};

/// The input of a call frame: a transaction's data, or a range of the calling frame's memory.
///
/// A call's arguments are read where they are instead of being copied for each call, so a
/// CALL-family opcode costs the same whatever the size of its argument region. This is safe
/// because the caller's memory cannot change while the callee runs: the caller grows its
/// memory over the argument and return regions before the call, and only the running frame
/// writes memory, past its own base. The callee's growth can still move the whole buffer to a
/// new allocation, so a range is located through the buffer on every read rather than held
/// as a pointer.
#[derive(Debug, Clone)]
pub enum CallData {
    Owned(Bytes),
    CallerMemory(CallerRange),
}

/// A range of a calling frame's memory, built only by [`Memory::calldata_view`] so that it
/// always lies in a region that stays unchanged while the callee runs.
#[derive(Clone)]
pub struct CallerRange {
    pub(crate) buffer: Rc<RefCell<Vec<u8>>>,
    /// Offset of the range in the shared buffer, not relative to the caller's base.
    start: usize,
    len: usize,
}

impl CallerRange {
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    pub(crate) fn start(&self) -> usize {
        self.start
    }

    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

impl core::fmt::Debug for CallerRange {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Release any `RefCell` borrow BEFORE calling into `fmt::Formatter` so a custom
        // `fmt::Write` cannot reentrantly observe a live borrow on the shared backing buffer.
        let buffer_len = self.buffer.try_borrow().ok().map(|b| b.len());
        f.debug_struct("CallerRange")
            .field("start", &self.start)
            .field("len", &self.len)
            .field("buffer_len", &buffer_len)
            .finish()
    }
}

impl Default for CallData {
    fn default() -> Self {
        Self::Owned(Bytes::new())
    }
}

impl From<Bytes> for CallData {
    fn from(bytes: Bytes) -> Self {
        Self::Owned(bytes)
    }
}

impl CallData {
    /// Borrows `bytes` into an owned [`CallData`] without invoking `Bytes::clone()` (and its
    /// vtable / atomic refcount bump) when `bytes` is empty.
    #[inline(always)]
    pub fn from_bytes_ref(bytes: &Bytes) -> Self {
        if bytes.is_empty() {
            Self::Owned(Bytes::new())
        } else {
            Self::Owned(bytes.clone())
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Owned(bytes) => bytes.len(),
            Self::CallerMemory(range) => range.len,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Passes the input to `f` as a slice. For a range of caller memory the buffer stays
    /// borrowed while `f` runs, so `f` must not write memory.
    #[inline]
    pub(crate) fn with_slice<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Result<R, VMError> {
        match self {
            Self::Owned(bytes) => Ok(f(bytes)),
            Self::CallerMemory(range) => {
                let buffer = range.buffer.try_borrow().map_err(|_| {
                    InternalError::Custom(
                        "EVM memory backing buffer is actively mutably borrowed".to_owned(),
                    )
                })?;
                let end = range.start.checked_add(range.len).ok_or(OutOfBounds)?;
                // The buffer never shrinks below a live frame's memory, so this only fails
                // if that invariant is broken.
                let data = buffer.get(range.start..end).ok_or_else(|| {
                    InternalError::Custom("call data outside the memory buffer".to_owned())
                })?;
                Ok(f(data))
            }
        }
    }

    /// The input as `Bytes`: shared when owned, copied when it is a range of caller memory.
    /// For uses that outlive the call, such as traces.
    pub fn to_bytes(&self) -> Result<Bytes, VMError> {
        match self {
            Self::Owned(bytes) => Ok(bytes.clone()),
            Self::CallerMemory(_) => self.with_slice(Bytes::copy_from_slice),
        }
    }

    /// Fast bounds-checked slice access for hot TCO `CALLDATALOAD` paths.
    ///
    /// Returns `None` if a retained `CallerMemory` backing buffer is currently mutably borrowed or
    /// its range is out of bounds of its backing buffer.
    ///
    /// # Safety
    /// Single active call frame; no untracked overlapping mutable reference (`&mut Vec<u8>` or
    /// `&mut [u8]` created outside `RefCell`'s borrow tracking) may exist when this method is
    /// called or while the returned slice is live, and the backing buffer must not be mutated
    /// while the slice is live.
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    #[expect(
        unsafe_code,
        reason = "single active frame; caller memory immutable during callee"
    )]
    pub(crate) unsafe fn try_as_slice(&self) -> Option<&[u8]> {
        match self {
            Self::Owned(bytes) => Some(bytes),
            Self::CallerMemory(range) => {
                // Guard against aliasing a live `RefMut` (e.g. if a host hook leaked a mutable
                // borrow and `Memory::next_memory` fell back to a detached callee buffer).
                if range.buffer.try_borrow().is_err() {
                    return None;
                }
                let buf = unsafe { &*range.buffer.as_ptr() };
                let end = range.start.checked_add(range.len)?;
                buf.get(range.start..end)
            }
        }
    }

    /// The 32-byte word at `offset`, zero-padded past the end of the input (CALLDATALOAD).
    #[inline]
    pub fn load_word(&self, offset: usize) -> Result<U256, VMError> {
        self.with_slice(|data| {
            if let Some(tail) = data.get(offset..) {
                if let Some(chunk) = tail.first_chunk::<WORD_SIZE_IN_BYTES_USIZE>() {
                    return u256_from_big_endian_const(*chunk);
                }
                let mut word = [0u8; WORD_SIZE_IN_BYTES_USIZE];
                #[expect(clippy::indexing_slicing, reason = "tail.len() < 32")]
                word[..tail.len()].copy_from_slice(tail);
                u256_from_big_endian_const(word)
            } else {
                U256::zero()
            }
        })
    }
}

const RETURN_DATA_INLINE_CAP: usize = 64;

static ZERO_WORD: [u8; 32] = [0u8; 32];
static ONE_WORD: [u8; 32] = {
    let mut w = [0u8; 32];
    w[31] = 1;
    w
};

#[derive(Clone)]
pub struct ReturnData(ReturnDataInner);

#[derive(Clone)]
enum ReturnDataInner {
    Empty,
    Inline {
        buf: [u8; RETURN_DATA_INLINE_CAP],
        len: u8,
    },
    Heap(Bytes),
}

impl Default for ReturnData {
    #[inline(always)]
    fn default() -> Self {
        Self(ReturnDataInner::Empty)
    }
}

impl ReturnData {
    #[inline]
    pub fn from_slice(slice: &[u8]) -> Self {
        if slice.is_empty() {
            return Self(ReturnDataInner::Empty);
        }
        if let Ok(len) = u8::try_from(slice.len())
            && usize::from(len) <= RETURN_DATA_INLINE_CAP
        {
            let mut buf = [0u8; RETURN_DATA_INLINE_CAP];
            buf.get_mut(..usize::from(len))
                .unwrap_or(&mut [])
                .copy_from_slice(slice);
            return Self(ReturnDataInner::Inline { buf, len });
        }
        Self(ReturnDataInner::Heap(Bytes::copy_from_slice(slice)))
    }

    #[inline]
    pub fn from_bytes(bytes: Bytes) -> Self {
        Self(ReturnDataInner::Heap(bytes))
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            ReturnDataInner::Empty => &[],
            ReturnDataInner::Inline { buf, len } => buf.get(..usize::from(*len)).unwrap_or(&[]),
            ReturnDataInner::Heap(b) => b,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            ReturnDataInner::Empty => 0,
            ReturnDataInner::Inline { len, .. } => usize::from(*len),
            ReturnDataInner::Heap(b) => b.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn clear(&mut self) {
        match &mut self.0 {
            ReturnDataInner::Empty => {}
            ReturnDataInner::Inline { .. } => self.0 = ReturnDataInner::Empty,
            ReturnDataInner::Heap(b) => b.clear(),
        }
    }

    /// Returns a reference to the backing [`Bytes`] when stored on the heap, avoiding any clone
    /// or refcount bump when only a borrowed `&Bytes` is needed.
    #[inline]
    pub(crate) fn as_bytes_ref(&self) -> Option<&Bytes> {
        match &self.0 {
            ReturnDataInner::Heap(b) => Some(b),
            ReturnDataInner::Empty | ReturnDataInner::Inline { .. } => None,
        }
    }

    #[inline]
    pub fn into_bytes(self) -> Bytes {
        match self.0 {
            ReturnDataInner::Empty | ReturnDataInner::Inline { len: 0, .. } => Bytes::new(),
            ReturnDataInner::Inline { buf, len } => {
                let n = usize::from(len);
                if n == 32
                    && let Some(word) = buf.get(..32)
                {
                    if word == ZERO_WORD.as_slice() {
                        return Bytes::from_static(&ZERO_WORD);
                    }
                    if word == ONE_WORD.as_slice() {
                        return Bytes::from_static(&ONE_WORD);
                    }
                }
                Bytes::copy_from_slice(buf.get(..n).unwrap_or(&[]))
            }
            ReturnDataInner::Heap(b) => b,
        }
    }
}

impl core::ops::Deref for ReturnData {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for ReturnData {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for ReturnData {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for ReturnData {}

impl fmt::Debug for ReturnData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            ReturnDataInner::Empty => f.write_str("ReturnData::Empty"),
            ReturnDataInner::Inline { len, .. } => f
                .debug_struct("ReturnData::Inline")
                .field("len", &usize::from(*len))
                .field("data", &self.as_slice())
                .finish(),
            ReturnDataInner::Heap(b) => f
                .debug_struct("ReturnData::Heap")
                .field("len", &b.len())
                .field("data", &b.as_ref())
                .finish(),
        }
    }
}

impl From<Bytes> for ReturnData {
    #[inline]
    fn from(b: Bytes) -> Self {
        Self::from_bytes(b)
    }
}

impl From<ReturnData> for Bytes {
    #[inline]
    fn from(rd: ReturnData) -> Self {
        rd.into_bytes()
    }
}

/// A cheaply clonable callframe-shared memory buffer.
///
/// When a new callframe is created a RC clone of this memory is made, with the current base offset at the length of the buffer at that time.
#[derive(Clone)]
pub struct Memory {
    pub(crate) buffer: Rc<RefCell<Vec<u8>>>,
    pub(crate) len: usize,
    current_base: usize,
    /// Cached direct pointer to `buffer.as_mut_ptr() + current_base` for hot TCO loads/stores,
    /// avoiding the `Rc -> RefCell<Vec<u8>> -> ptr + current_base` pointer chase.
    /// Null when `len == 0`; refreshed on resize and upon every TCO chain entry.
    pub(crate) cached_base: *mut u8,
}

impl core::fmt::Debug for Memory {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Release any `RefCell` borrow BEFORE calling into `fmt::Formatter` so a custom
        // `fmt::Write` cannot reentrantly mutate a retained `Memory` clone while a borrow is live.
        let buffer_len = self.buffer.try_borrow().ok().map(|b| b.len());
        f.debug_struct("Memory")
            .field("len", &self.len)
            .field("current_base", &self.current_base)
            .field("buffer_len", &buffer_len)
            .finish()
    }
}

#[inline]
fn grow_zeroed(buffer: &mut Vec<u8>, new_size: usize) {
    if new_size <= buffer.len() {
        return;
    }
    let additional = new_size.saturating_sub(buffer.len());
    if new_size > buffer.capacity() && buffer.try_reserve(additional).is_err() {
        // Prefer amortized growth, but fall back to exact reservation if doubling would overflow
        // `isize::MAX` (e.g. near 2 GiB on 32-bit targets); actual host heap exhaustion uses
        // standard allocation abort uniformly across all buffers so hosts with different RAM
        // limits can never diverge in consensus.
        buffer.reserve_exact(additional);
    }
    buffer.resize(new_size, 0);
}

impl Memory {
    /// Returns a copy of the active frame's memory slice `[0..self.len]`.
    pub fn copy_contents(&self) -> Vec<u8> {
        let buf = self.buffer.borrow();
        let end = self.current_base.saturating_add(self.len).min(buf.len());
        let start = self.current_base.min(end);
        buf.get(start..end).unwrap_or_default().to_vec()
    }
    #[inline]
    pub fn new() -> Self {
        Self {
            buffer: Rc::new(RefCell::new(Vec::new())),
            len: 0,
            current_base: 0,
            cached_base: core::ptr::null_mut(),
        }
    }

    /// Allocation-free refresh of [`Self::cached_base`] for use inside `Drop` / unwind guards.
    ///
    /// If the backing buffer already covers `current_base..current_base+self.len` (the common
    /// case, including after a callback swaps the `Vec<u8>` to a replacement buffer of sufficient
    /// length), updates `cached_base` in place without allocating. If the buffer was truncated
    /// shorter than `current_base + self.len`, leaves `self.len` untouched and nulls `cached_base`
    /// without allocating so unwinding can never abort on OOM; callers restore the backing buffer
    /// outside `Drop` via [`Self::refresh_cached_base`].
    #[inline(always)]
    #[expect(
        unsafe_code,
        reason = "buffer length is checked >= current_base + len before offsetting"
    )]
    fn cached_base_from_buf(
        buf: &mut Vec<u8>,
        current_base: usize,
        len: usize,
        required: usize,
    ) -> (*mut u8, *mut u8, usize) {
        let raw = buf.as_mut_ptr();
        let buf_len = buf.len();
        let cached = if len == 0 || buf_len < required {
            core::ptr::null_mut()
        } else {
            unsafe { raw.add(current_base) }
        };
        (raw, cached, buf_len)
    }

    #[inline(always)]
    pub(crate) fn refresh_cached_base_no_alloc(&mut self) {
        let Some(required) = self.current_base.checked_add(self.len) else {
            self.cached_base = core::ptr::null_mut();
            return;
        };
        // Use a checked borrow so unwinding while another borrow of `buffer` is still active
        // simply invalidates `cached_base` without aliasing or panicking.
        let Ok(mut buf) = self.buffer.try_borrow_mut() else {
            self.cached_base = core::ptr::null_mut();
            return;
        };
        // Drop any unused tail appended past `current_base + self.len` (e.g. if a host callback
        // called `next_memory().store_data()` on a retained clone) while preserving Vec capacity.
        if buf.len() > required {
            buf.truncate(required);
        }
        let (_, ptr, _) =
            Self::cached_base_from_buf(&mut buf, self.current_base, self.len, required);
        drop(buf);
        self.cached_base = ptr;
    }

    /// Checks that expanding to `new_size` bytes fits within the host's `Vec` capacity
    /// (accounting for `current_base` and word rounding) before charging gas.
    #[inline]
    pub(crate) fn check_host_capacity(&self, new_size: u64) -> Result<usize, VMError> {
        let new_size = usize::try_from(new_size).map_err(|_| {
            VMError::from(InternalError::Custom(
                "EVM memory size exceeds host capacity".to_owned(),
            ))
        })?;
        let target_len = self.len.max(new_size);
        let max_vec_len = usize::try_from(isize::MAX).unwrap_or(usize::MAX / 2);
        if target_len > max_vec_len.saturating_sub(self.current_base) {
            return Err(
                InternalError::Custom("EVM memory size exceeds host capacity".to_owned()).into(),
            );
        }
        Ok(new_size)
    }

    /// Returns the base offset of this frame's slice inside the shared backing buffer.
    #[inline(always)]
    pub(crate) fn current_base(&self) -> usize {
        self.current_base
    }

    /// Refreshes [`Self::cached_base`] after a child frame returns, after host callbacks, or
    /// before entering a dispatch loop. Also ensures the backing buffer covers
    /// `0..current_base+len` (restoring both ancestor and current-frame backing even when
    /// `self.len == 0` in a child frame) if a retained clone cleared or truncated the shared
    /// `Vec<u8>`.
    ///
    /// Uses a checked `RefCell::try_borrow_mut` for the entire repair so an active borrow on
    /// `self.buffer` returns `Err(InternalError)` instead of aliasing through `buf_mut()`.
    #[inline(always)]
    pub(crate) fn refresh_cached_base(&mut self) -> Result<(), VMError> {
        self.refresh_cached_base_with_buf_ptr().map(|_| ())
    }

    /// Same as [`Self::refresh_cached_base`], additionally returning the root backing-buffer
    /// pointer and length derived from the **same** `Vec::as_mut_ptr()` borrow as
    /// [`Self::cached_base`]. Callers that cache a disjoint `CallData::CallerMemory` slice inside
    /// the shared buffer derive its pointer from this root so both pointers share provenance.
    #[inline(always)]
    pub(crate) fn refresh_cached_base_with_buf_ptr(&mut self) -> Result<(*mut u8, usize), VMError> {
        let Some(required) = self.current_base.checked_add(self.len) else {
            self.cached_base = core::ptr::null_mut();
            return Err(InternalError::Overflow.into());
        };
        let max_vec_len = usize::try_from(isize::MAX).unwrap_or(usize::MAX / 2);
        if required > max_vec_len {
            self.cached_base = core::ptr::null_mut();
            return Err(
                InternalError::Custom("EVM memory size exceeds host capacity".to_owned()).into(),
            );
        }
        let Ok(mut buf) = self.buffer.try_borrow_mut() else {
            self.cached_base = core::ptr::null_mut();
            return Err(InternalError::Custom(
                "EVM memory backing buffer is actively borrowed".to_owned(),
            )
            .into());
        };
        if required == 0 {
            if !buf.is_empty() {
                buf.clear();
            }
            self.cached_base = core::ptr::null_mut();
            return Ok((core::ptr::null_mut(), 0));
        }
        if buf.len() < required {
            grow_zeroed(&mut buf, required);
        } else if buf.len() > required {
            buf.truncate(required);
        }
        let (raw, ptr, buf_len) =
            Self::cached_base_from_buf(&mut buf, self.current_base, self.len, required);
        drop(buf);
        self.cached_base = ptr;
        Ok((raw, buf_len))
    }

    /// Resets this memory so its buffer can be reused from a pool by the next transaction:
    /// drops all contents (length → 0, capacity retained) and rebases to 0.
    ///
    /// Truncating the buffer to length 0 is REQUIRED for correctness, not just hygiene:
    /// [`Memory::resize`] only zero-fills bytes grown *past* `buffer.len()`, so handing a
    /// non-empty buffer to the next tx would expose stale data from the previous one (a
    /// consensus bug). Capacity is kept so the grown allocation is reused.
    #[inline]
    pub fn reset_for_reuse(&mut self) {
        if let Some(buf) = Rc::get_mut(&mut self.buffer) {
            buf.get_mut().clear();
        } else {
            // Another `Memory` handle still shares the old backing buffer (e.g. an active or
            // suspended call frame); detach instead of clearing the shared `Vec<u8>` under it.
            self.buffer = Rc::new(RefCell::new(Vec::new()));
        }
        self.len = 0;
        self.current_base = 0;
        self.cached_base = core::ptr::null_mut();
    }

    /// Capacity in bytes of the backing memory buffer, or `usize::MAX` if currently borrowed.
    #[inline]
    pub fn buffer_capacity(&self) -> usize {
        self.buffer
            .try_borrow()
            .map_or(usize::MAX, |buf| buf.capacity())
    }

    /// Gets the Memory for the next children callframe.
    #[inline]
    pub fn next_memory(&self) -> Memory {
        let Ok(buf) = self.buffer.try_borrow() else {
            // Backing buffer is currently mutably borrowed: detach into a fresh private buffer
            // so the child frame can never overlap live caller memory or alias the active borrow.
            return Memory::new();
        };
        let buf_len = buf.len();
        drop(buf);
        Memory {
            buffer: Rc::clone(&self.buffer),
            len: 0,
            current_base: buf_len.max(self.current_base.saturating_add(self.len)),
            cached_base: core::ptr::null_mut(),
        }
    }

    /// Cleans the memory from base onwards, this must be used in callframes when handling returns.
    ///
    /// On the callframe that is about to be dropped.
    #[inline]
    pub fn clean_from_base(&self) {
        let mut buf = self.buffer.borrow_mut();
        let start = self.current_base;
        let end = start.saturating_add(self.len).min(buf.len());
        if let Some(slice) = buf.get_mut(start..end) {
            slice.fill(0);
        }
    }

    /// Truncates the memory back to base. The memory is not freed, only shrunk in `len`,
    /// so that the already allocated `capacity` is reused by subsequent sibling calls
    /// without unbounded monotonic growth or eager zeroing.
    #[inline]
    pub(crate) fn truncate_to_base(&self) {
        if let Ok(mut buf) = self.buffer.try_borrow_mut()
            && buf.len() > self.current_base
        {
            buf.truncate(self.current_base);
        }
    }

    /// Truncates any child tail past `child.current_base`, optionally copies `ret_slice` into
    /// this parent frame at `ret_offset`, and refreshes [`Self::cached_base`] in a single
    /// `RefCell::try_borrow_mut` whenever parent and child share the backing buffer.
    #[inline]
    pub(crate) fn restore_after_child_return(
        &mut self,
        child: &Memory,
        ret_offset: usize,
        ret_slice: &[u8],
    ) -> Result<(), VMError> {
        if ret_slice.is_empty() {
            child.truncate_to_base();
            return Ok(());
        }
        if Rc::ptr_eq(&self.buffer, &child.buffer) {
            let mut buffer = self.buffer.try_borrow_mut().map_err(|_| {
                VMError::from(InternalError::Custom(
                    "memory buffer is currently borrowed".to_owned(),
                ))
            })?;
            // Always truncate the child tail first so error exits (e.g., return-offset overflow)
            // never leave stale child bytes in the shared backing buffer.
            if buffer.len() > child.current_base {
                buffer.truncate(child.current_base);
            }
            if let Some(new_size) = ret_offset.checked_add(ret_slice.len())
                && new_size <= self.len
                && let Some(required) = self.current_base.checked_add(self.len)
                && let Some(real_end) = self.current_base.checked_add(new_size)
                && buffer.len() >= required
                && let Some(dst) =
                    buffer.get_mut(self.current_base.wrapping_add(ret_offset)..real_end)
            {
                dst.copy_from_slice(ret_slice);
                let (_, ptr, _) =
                    Self::cached_base_from_buf(&mut buffer, self.current_base, self.len, required);
                drop(buffer);
                self.cached_base = ptr;
                return Ok(());
            }
            drop(buffer);
            return self.store_data(ret_offset, ret_slice);
        }
        child.truncate_to_base();
        self.store_data(ret_offset, ret_slice)
    }

    /// Unchecked shared access to the backing buffer, skipping `RefCell`'s runtime
    /// borrow-flag read/branch/inc/dec. Sound because the guest is single-threaded
    /// and only the current call frame ever mutates its own memory region, so
    /// these borrows never overlap or alias — the same invariant `clean_from_base`
    /// and the `get_unchecked` reads already rely on. Used only on the hot
    /// MLOAD/MSTORE paths where the borrow is taken, used locally, and dropped.
    #[expect(unsafe_code, reason = "single active frame; no overlapping borrows")]
    #[inline]
    fn buf(&self) -> &Vec<u8> {
        unsafe { &*self.buffer.as_ptr() }
    }

    /// Unchecked mutable counterpart of [`Memory::buf`]; same invariant.
    #[expect(unsafe_code, reason = "single active frame; no overlapping borrows")]
    #[expect(clippy::mut_from_ref, reason = "single active frame; see buf()")]
    #[inline]
    fn buf_mut(&self) -> &mut Vec<u8> {
        unsafe { &mut *self.buffer.as_ptr() }
    }

    /// Returns the len of the current memory, from the current base.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a copy of the live byte slice for this frame (from `current_base` to
    /// `current_base + len`).  Used by the struct-log tracer for memory capture.
    pub fn live_bytes(&self) -> Vec<u8> {
        if self.len == 0 {
            return Vec::new();
        }
        let buf = self.buf();
        let end = self.current_base.saturating_add(self.len);
        buf.get(self.current_base..end)
            .map(<[u8]>::to_vec)
            .unwrap_or_default()
    }

    /// Returns the base address of the underlying shared backing allocation.
    /// Useful in tests asserting that buffer reallocation preserves caller views.
    #[inline]
    pub fn buffer_addr(&self) -> usize {
        self.buffer.borrow().as_ptr().addr()
    }

    /// Resizes the from the current base to fit the memory specified at new_memory_size.
    ///
    /// Note: new_memory_size is increased to the next 32 byte multiple.
    #[inline(always)]
    pub fn resize(&mut self, new_memory_size: usize) -> Result<(), VMError> {
        if new_memory_size == 0 {
            return Ok(());
        }

        let new_memory_size = new_memory_size
            .checked_next_multiple_of(WORD_SIZE_IN_BYTES_USIZE)
            .ok_or(OutOfBounds)?;

        let current_len = self.len();
        let target_len = current_len.max(new_memory_size);
        let max_vec_len = usize::try_from(isize::MAX).unwrap_or(usize::MAX / 2);
        if target_len > max_vec_len.saturating_sub(self.current_base) {
            // Host address-space limit (e.g. >= 2 GiB on 32-bit targets, including when
            // `target_len + current_base` would overflow `usize` on 32-bit): propagate as a
            // non-consensus `InternalError` rather than an EVM `OutOfBounds` halt so 32-bit and
            // 64-bit hosts can never accept divergent transaction results.
            return Err(
                InternalError::Custom("EVM memory size exceeds host capacity".to_owned()).into(),
            );
        }
        let real_target_len = target_len.wrapping_add(self.current_base);
        let mut buffer = self.buffer.try_borrow_mut().map_err(|_| {
            VMError::from(InternalError::Custom(
                "memory buffer is currently borrowed".to_owned(),
            ))
        })?;
        if real_target_len > buffer.len() {
            grow_zeroed(&mut buffer, real_target_len);
        }
        #[expect(unsafe_code, reason = "current_base < real_target_len <= buffer.len()")]
        let new_cached_base = unsafe { buffer.as_mut_ptr().add(self.current_base) };
        drop(buffer);
        self.len = target_len;
        self.cached_base = new_cached_base;

        Ok(())
    }

    /// Load `size` bytes from the given offset. Returning a Bytes.
    #[inline]
    pub fn load_range(&mut self, offset: usize, size: usize) -> Result<Bytes, VMError> {
        if size == 0 {
            return Ok(Bytes::new());
        }

        let new_size = offset.checked_add(size).ok_or(OutOfBounds)?;
        self.resize(new_size)?;

        let true_offset = offset.wrapping_add(self.current_base);

        let buf = self.buf();

        // SAFETY: resize already makes sure bounds are correct.
        #[allow(unsafe_code)]
        unsafe {
            Ok(Bytes::copy_from_slice(buf.get_unchecked(
                true_offset..(true_offset.wrapping_add(size)),
            )))
        }
    }

    /// The `size` bytes at `offset` as a call's input, read in place rather than copied; see
    /// [`CallData`]. Grows memory over the range first, like `load_range`, so reads past the
    /// current length see zeros.
    #[inline]
    pub fn calldata_view(&mut self, offset: usize, size: usize) -> Result<CallData, VMError> {
        if size == 0 {
            return Ok(CallData::default());
        }

        let new_size = offset.checked_add(size).ok_or(OutOfBounds)?;
        self.resize(new_size)?;

        Ok(CallData::CallerMemory(CallerRange {
            buffer: Rc::clone(&self.buffer),
            start: self.current_base.checked_add(offset).ok_or(OutOfBounds)?,
            len: size,
        }))
    }

    /// Resize memory AND build a [`CallData`] view in a single `try_borrow_mut()`. Used by
    /// CALL-family opcodes to replace the separate `resize()` + `calldata_view()` calls.
    #[inline]
    pub fn resize_and_calldata_view(
        &mut self,
        new_memory_size: usize,
        args_offset: usize,
        args_len: usize,
    ) -> Result<CallData, VMError> {
        if args_len == 0 {
            self.resize(new_memory_size)?;
            return Ok(CallData::default());
        }
        let args_end = args_offset.checked_add(args_len).ok_or(OutOfBounds)?;
        let effective = new_memory_size.max(args_end);
        self.resize(effective)?;
        Ok(CallData::CallerMemory(CallerRange {
            buffer: Rc::clone(&self.buffer),
            start: self
                .current_base
                .checked_add(args_offset)
                .ok_or(OutOfBounds)?,
            len: args_len,
        }))
    }

    /// Fast variant of [`Self::resize_and_calldata_view`] for CALL-family opcodes that have
    /// already called [`Self::refresh_cached_base`] with no intervening host callbacks: skips
    /// the second `RefCell::try_borrow_mut` whenever the required memory is already allocated
    /// (`effective <= self.len`).
    #[inline]
    pub(crate) fn resize_and_calldata_view_after_refresh(
        &mut self,
        new_memory_size: usize,
        args_offset: usize,
        args_len: usize,
    ) -> Result<CallData, VMError> {
        if args_len == 0 {
            if new_memory_size > self.len {
                self.resize(new_memory_size)?;
            }
            return Ok(CallData::default());
        }
        let args_end = args_offset.checked_add(args_len).ok_or(OutOfBounds)?;
        let effective = new_memory_size.max(args_end);
        if effective > self.len {
            self.resize(effective)?;
        }
        Ok(CallData::CallerMemory(CallerRange {
            buffer: Rc::clone(&self.buffer),
            start: self
                .current_base
                .checked_add(args_offset)
                .ok_or(OutOfBounds)?,
            len: args_len,
        }))
    }

    /// Copies `size` bytes of `calldata` from `src_offset` to `dst_offset`, zero-filling past
    /// the end of the input (CALLDATACOPY).
    pub fn store_calldata(
        &mut self,
        dst_offset: usize,
        calldata: &CallData,
        src_offset: usize,
        size: usize,
    ) -> Result<(), VMError> {
        if size == 0 {
            return Ok(());
        }

        // Grow first: growing can move the buffer, and with it a caller range being read.
        let new_size = dst_offset.checked_add(size).ok_or(OutOfBounds)?;
        self.resize(new_size)?;

        let copied = calldata.len().saturating_sub(src_offset).min(size);
        if copied > 0 {
            match calldata {
                CallData::CallerMemory(range) if Rc::ptr_eq(&range.buffer, &self.buffer) => {
                    let from = range.start.checked_add(src_offset).ok_or(OutOfBounds)?;
                    let to = self
                        .current_base
                        .checked_add(dst_offset)
                        .ok_or(OutOfBounds)?;
                    let from_end = from.checked_add(copied).ok_or(OutOfBounds)?;
                    let buffer = self.buf_mut();
                    if from_end > buffer.len() {
                        return Err(InternalError::Custom(
                            "call data outside the memory buffer".to_owned(),
                        )
                        .into());
                    }
                    buffer.copy_within(from..from_end, to);
                }
                _ => calldata.with_slice(|data| {
                    let data = data.get(src_offset..).unwrap_or_default();
                    self.store(data, dst_offset, copied)
                })??,
            }
        }

        if copied < size {
            #[expect(clippy::arithmetic_side_effects, reason = "copied < size")]
            self.store_zeros(dst_offset.wrapping_add(copied), size - copied)?;
        }

        Ok(())
    }

    /// Borrow `size` bytes from the given offset and pass them to `f`, without
    /// allocating a `Bytes` copy of the range.
    ///
    /// `load_range` reads through `self.buf()`, whose `Ref` guard cannot
    /// outlive this call — so a `-> &[u8]` accessor can't be written. Callers that
    /// only need to read the range (e.g. hashing) take the borrow via this closure
    /// instead. Semantics match `load_range` exactly, including zero-padding reads
    /// past the current length (handled by `resize`).
    #[inline]
    pub(crate) fn with_range<R>(
        &mut self,
        offset: usize,
        size: usize,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, VMError> {
        if size == 0 {
            return Ok(f(&[]));
        }

        let new_size = offset.checked_add(size).ok_or(OutOfBounds)?;
        if new_size <= self.len
            && let Some(required) = self.current_base.checked_add(self.len)
            && let Some(true_offset) = offset.checked_add(self.current_base)
            && let Some(end) = true_offset.checked_add(size)
        {
            let buf = self.buffer.try_borrow().map_err(|_| {
                VMError::from(InternalError::Custom(
                    "EVM memory backing buffer is actively borrowed".to_owned(),
                ))
            })?;
            if buf.len() >= required
                && let Some(range) = buf.get(true_offset..end)
            {
                return Ok(f(range));
            }
            drop(buf);
        }

        self.resize(new_size)?;

        let true_offset = offset.checked_add(self.current_base).ok_or(OutOfBounds)?;
        let end = true_offset.checked_add(size).ok_or(OutOfBounds)?;

        // Hold a shared `RefCell` borrow across `f` so safe code inside `f` cannot reallocate
        // or mutate the backing buffer through a retained `Memory` clone while `range` is live.
        let buf = self.buffer.try_borrow().map_err(|_| {
            VMError::from(InternalError::Custom(
                "EVM memory backing buffer is actively borrowed".to_owned(),
            ))
        })?;
        let range = buf.get(true_offset..end).ok_or(OutOfBounds)?;
        Ok(f(range))
    }

    /// Load N bytes from the given offset.
    #[inline(always)]
    pub fn load_range_const<const N: usize>(&mut self, offset: usize) -> Result<[u8; N], VMError> {
        if N == 0 {
            return Ok([0u8; N]);
        }
        let new_size = offset.checked_add(N).ok_or(OutOfBounds)?;
        self.resize(new_size)?;

        let true_offset = offset.checked_add(self.current_base).ok_or(OutOfBounds)?;

        let buf = self.buf();
        // SAFETY: resize already makes sure bounds are correct.
        #[allow(unsafe_code)]
        unsafe {
            Ok(*buf
                .get_unchecked(true_offset..(true_offset.wrapping_add(N)))
                .as_ptr()
                .cast::<[u8; N]>())
        }
    }

    /// Load a word from at the given offset.
    #[inline(always)]
    pub fn load_word(&mut self, offset: usize) -> Result<U256, VMError> {
        let value: [u8; 32] = self.load_range_const(offset)?;
        Ok(u256_from_big_endian_const(value))
    }

    /// Stores the given data and data size at the given offset.
    ///
    /// Internal use.
    #[inline(always)]
    fn store(&self, data: &[u8], at_offset: usize, data_size: usize) -> Result<(), VMError> {
        if data_size == 0 {
            return Ok(());
        }

        let real_offset = self.current_base.wrapping_add(at_offset);

        let buffer = self.buf_mut();

        let real_data_size = data_size.min(data.len());

        // SAFETY: Used internally, resize always called before this function.
        #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.get_unchecked(..real_data_size).as_ptr(),
                buffer
                    .get_unchecked_mut(real_offset..(real_offset + real_data_size))
                    .as_mut_ptr(),
                real_data_size,
            );
        }

        Ok(())
    }

    /// Stores the given data at the given offset.
    #[inline(always)]
    pub fn store_data(&mut self, offset: usize, data: &[u8]) -> Result<(), VMError> {
        if data.is_empty() {
            return Ok(());
        }
        let new_size = offset.checked_add(data.len()).ok_or(OutOfBounds)?;
        if new_size <= self.len
            && let Some(required) = self.current_base.checked_add(self.len)
            && let Some(real_end) = self.current_base.checked_add(new_size)
        {
            let mut buffer = self.buffer.try_borrow_mut().map_err(|_| {
                VMError::from(InternalError::Custom(
                    "memory buffer is currently borrowed".to_owned(),
                ))
            })?;
            if buffer.len() >= required
                && let Some(dst) = buffer.get_mut(self.current_base.wrapping_add(offset)..real_end)
            {
                dst.copy_from_slice(data);
                let (_, ptr, _) =
                    Self::cached_base_from_buf(&mut buffer, self.current_base, self.len, required);
                drop(buffer);
                self.cached_base = ptr;
                return Ok(());
            }
        }
        self.resize(new_size)?;
        self.store(data, offset, data.len())
    }

    /// Stores data and zero-pads up to total_size at the given offset.
    #[inline(always)]
    pub fn store_data_zero_padded(
        &mut self,
        offset: usize,
        data: &[u8],
        total_size: usize,
    ) -> Result<(), VMError> {
        if total_size == 0 {
            return Ok(());
        }

        let new_size = offset.checked_add(total_size).ok_or(OutOfBounds)?;
        self.resize(new_size)?;

        let copy_size = data.len().min(total_size);
        if copy_size > 0 {
            self.store(data, offset, copy_size)?;
        }

        #[allow(clippy::arithmetic_side_effects)]
        if copy_size < total_size {
            // SAFETY: copy_size < total_size and offset + total_size didn't overflow (checked above),
            // so offset + copy_size cannot overflow.
            let zero_offset = offset.wrapping_add(copy_size);
            let zero_size = total_size - copy_size;
            let real_offset = self.current_base.wrapping_add(zero_offset);
            let buffer = self.buf_mut();

            // resize ensures bounds are correct
            #[expect(unsafe_code)]
            unsafe {
                buffer
                    .get_unchecked_mut(real_offset..real_offset.wrapping_add(zero_size))
                    .fill(0);
            }
        }

        Ok(())
    }

    /// Stores a word at the given offset, resizing memory if needed.
    #[inline(always)]
    pub fn store_word(&mut self, offset: usize, word: U256) -> Result<(), VMError> {
        let new_size: usize = offset
            .checked_add(WORD_SIZE_IN_BYTES_USIZE)
            .ok_or(OutOfBounds)?;

        self.resize(new_size)?;
        self.store(&u256_to_big_endian(word), offset, WORD_SIZE_IN_BYTES_USIZE)?;
        Ok(())
    }

    /// Like [`resize`], but `new_memory_size` MUST already be rounded up to a
    /// multiple of `WORD_SIZE_IN_BYTES_USIZE` (e.g. the value returned by
    /// `calculate_memory_size`). Skips the internal re-rounding the caller has
    /// already performed for the gas charge.
    #[inline]
    pub fn resize_prerounded(&mut self, new_memory_size: usize) -> Result<(), VMError> {
        debug_assert_eq!(new_memory_size % WORD_SIZE_IN_BYTES_USIZE, 0);
        if new_memory_size == 0 {
            return Ok(());
        }
        let current_len = self.len();
        let target_len = current_len.max(new_memory_size);
        let max_vec_len = usize::try_from(isize::MAX).unwrap_or(usize::MAX / 2);
        if target_len > max_vec_len.saturating_sub(self.current_base) {
            // Host address-space limit (e.g. >= 2 GiB on 32-bit targets, including when
            // `target_len + current_base` would overflow `usize` on 32-bit): propagate as a
            // non-consensus `InternalError` rather than an EVM `OutOfBounds` halt so 32-bit and
            // 64-bit hosts can never accept divergent transaction results.
            return Err(
                InternalError::Custom("EVM memory size exceeds host capacity".to_owned()).into(),
            );
        }
        let real_target_len = target_len.wrapping_add(self.current_base);
        let mut buffer = self.buffer.try_borrow_mut().map_err(|_| {
            VMError::from(InternalError::Custom(
                "memory buffer is currently borrowed".to_owned(),
            ))
        })?;
        if real_target_len > buffer.len() {
            grow_zeroed(&mut buffer, real_target_len);
        }
        #[expect(unsafe_code, reason = "current_base < real_target_len <= buffer.len()")]
        let new_cached_base = unsafe { buffer.as_mut_ptr().add(self.current_base) };
        drop(buffer);
        self.len = target_len;
        self.cached_base = new_cached_base;
        Ok(())
    }

    /// Fast in-bounds 32-byte word load using [`Self::cached_base`].
    ///
    /// # Safety
    /// Caller must guarantee:
    /// - `offset + 32 <= self.len()`.
    /// - [`Self::cached_base`] was updated via [`Self::refresh_cached_base`], [`Self::resize`],
    ///   or [`Self::resize_prerounded`] and the backing `Vec<u8>` has not been reallocated,
    ///   cleared, truncated, or mutably borrowed through `RefCell` / `&mut [u8]` (including
    ///   in-bounds mutators such as `store_data`) since that update.
    /// - No live mutable reference (e.g., via a `RefCell` borrow on a cloned `Memory`) overlaps
    ///   the read byte range `[cached_base + offset .. cached_base + offset + 32]`.
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    #[expect(unsafe_code, reason = "caller verifies offset + 32 <= self.len()")]
    pub(crate) unsafe fn load_word_cached(&self, offset: usize) -> U256 {
        let value = unsafe {
            self.cached_base
                .add(offset)
                .cast::<[u8; WORD_SIZE_IN_BYTES_USIZE]>()
                .read_unaligned()
        };
        u256_from_big_endian_const(value)
    }

    /// Fast in-bounds 32-byte word store using [`Self::cached_base`].
    ///
    /// # Safety
    /// Caller must guarantee:
    /// - `offset + 32 <= self.len()`.
    /// - [`Self::cached_base`] was updated via [`Self::refresh_cached_base`], [`Self::resize`],
    ///   or [`Self::resize_prerounded`] and the backing `Vec<u8>` has not been reallocated,
    ///   cleared, truncated, or mutably borrowed through `RefCell` / `&mut [u8]` (including
    ///   in-bounds mutators such as `store_data`) since that update.
    /// - No other live shared or mutable reference (e.g., via `with_range` or a `RefCell` borrow
    ///   on a cloned `Memory`) overlaps `[cached_base + offset .. cached_base + offset + 32]`.
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    #[expect(unsafe_code, reason = "caller verifies offset + 32 <= self.len()")]
    pub(crate) unsafe fn store_word_cached(&mut self, offset: usize, word: U256) {
        let bytes = u256_to_big_endian(word);
        unsafe {
            self.cached_base
                .add(offset)
                .cast::<[u8; WORD_SIZE_IN_BYTES_USIZE]>()
                .write_unaligned(bytes);
        }
    }

    /// Fast in-bounds 1-byte store using [`Self::cached_base`].
    ///
    /// # Safety
    /// Caller must guarantee:
    /// - `offset < self.len()`.
    /// - [`Self::cached_base`] was updated via [`Self::refresh_cached_base`], [`Self::resize`],
    ///   or [`Self::resize_prerounded`] and the backing `Vec<u8>` has not been reallocated,
    ///   cleared, truncated, or mutably borrowed through `RefCell` / `&mut [u8]` (including
    ///   in-bounds mutators such as `store_data`) since that update.
    /// - No other live shared or mutable reference (e.g., via `with_range` or a `RefCell` borrow
    ///   on a cloned `Memory`) overlaps `cached_base + offset`.
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    #[expect(unsafe_code, reason = "caller verifies offset < self.len()")]
    pub(crate) unsafe fn store_byte_cached(&mut self, offset: usize, byte: u8) {
        unsafe {
            *self.cached_base.add(offset) = byte;
        }
    }

    /// Fast in-bounds memmove using [`Self::cached_base`].
    ///
    /// # Safety
    /// Caller must guarantee:
    /// - `from + len <= self.len()` and `to + len <= self.len()`.
    /// - [`Self::cached_base`] was updated via [`Self::refresh_cached_base`], [`Self::resize`],
    ///   or [`Self::resize_prerounded`] and the backing `Vec<u8>` has not been reallocated,
    ///   cleared, truncated, or mutably borrowed through `RefCell` / `&mut [u8]` (including
    ///   in-bounds mutators such as `store_data`) since that update.
    /// - No other live shared or mutable reference (e.g., via `with_range` or a `RefCell` borrow
    ///   on a cloned `Memory`) overlaps the written range `[cached_base + to .. cached_base + to + len]`
    ///   (and no live mutable reference overlaps the read range).
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    #[expect(unsafe_code, reason = "caller verifies src/dst ranges <= self.len()")]
    pub(crate) unsafe fn copy_within_cached(&mut self, from: usize, to: usize, len: usize) {
        unsafe {
            core::ptr::copy(self.cached_base.add(from), self.cached_base.add(to), len);
        }
    }

    /// Fast in-bounds copy from a disjoint slice (zero-padded past `src.len()`) using
    /// [`Self::cached_base`].
    ///
    /// # Safety
    /// Caller must guarantee:
    /// - `dst + len <= self.len()`.
    /// - [`Self::cached_base`] was updated via [`Self::refresh_cached_base`], [`Self::resize`],
    ///   or [`Self::resize_prerounded`] and the backing `Vec<u8>` has not been reallocated,
    ///   cleared, truncated, or mutably borrowed through `RefCell` / `&mut [u8]` (including
    ///   in-bounds mutators such as `store_data`) since that update.
    /// - The entire destination range `[cached_base + dst .. cached_base + dst + len]`
    ///   (including any zero-filled tail when `copied < len`) does not overlap `src` or any other
    ///   live shared or mutable reference into the backing buffer.
    #[inline(always)]
    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    #[expect(
        unsafe_code,
        reason = "caller verifies dst + len <= self.len() and destination disjoint from src"
    )]
    pub(crate) unsafe fn store_slice_zero_padded_cached(
        &mut self,
        dst: usize,
        src: &[u8],
        src_offset: usize,
        len: usize,
    ) {
        let copied = src.len().saturating_sub(src_offset).min(len);
        unsafe {
            let dst_ptr = self.cached_base.add(dst);
            if copied > 0 {
                core::ptr::copy(src.as_ptr().add(src_offset), dst_ptr, copied);
            }
            if copied < len {
                #[expect(clippy::arithmetic_side_effects, reason = "copied < len")]
                core::ptr::write_bytes(dst_ptr.add(copied), 0, len - copied);
            }
        }
    }

    /// Fast in-bounds 32-byte word load.
    ///
    /// # Safety
    /// The caller must guarantee `offset.checked_add(32).is_some_and(|end| end <= self.len())`
    /// and that no mutable reference into `self.buffer` is live.
    #[inline(always)]
    #[expect(
        unsafe_code,
        reason = "bounds checked against buf.len() before unchecked read"
    )]
    pub(crate) unsafe fn load_word_in_bounds(&self, offset: usize) -> U256 {
        let Some(true_offset) = self.current_base.checked_add(offset) else {
            return U256::zero();
        };
        let Some(end) = true_offset.checked_add(WORD_SIZE_IN_BYTES_USIZE) else {
            return U256::zero();
        };
        let buf = self.buf();
        if end > buf.len() {
            // Backing buffer was externally truncated (e.g. via a retained clone). Preserve any
            // surviving prefix in `[true_offset..buf.len()]` and zero-pad the truncated tail.
            let mut value = [0u8; WORD_SIZE_IN_BYTES_USIZE];
            if let Some(tail) = buf.get(true_offset..) {
                let copy_len = tail.len().min(WORD_SIZE_IN_BYTES_USIZE);
                if let (Some(dst), Some(src)) = (value.get_mut(..copy_len), tail.get(..copy_len)) {
                    dst.copy_from_slice(src);
                }
            }
            return u256_from_big_endian_const(value);
        }
        let value: [u8; WORD_SIZE_IN_BYTES_USIZE] = unsafe {
            *buf.get_unchecked(true_offset..end)
                .as_ptr()
                .cast::<[u8; WORD_SIZE_IN_BYTES_USIZE]>()
        };
        u256_from_big_endian_const(value)
    }

    /// Fast in-bounds 32-byte word store.
    ///
    /// # Safety
    /// The caller must guarantee `offset.checked_add(32).is_some_and(|end| end <= self.len())`
    /// and that no other reference into `self.buffer` is live.
    #[inline(always)]
    #[expect(
        unsafe_code,
        reason = "bounds checked and restored against buf.len() before unchecked write"
    )]
    pub(crate) unsafe fn store_word_in_bounds(&mut self, offset: usize, word: U256) {
        let Some(true_offset) = self.current_base.checked_add(offset) else {
            return;
        };
        let Some(end) = true_offset.checked_add(WORD_SIZE_IN_BYTES_USIZE) else {
            return;
        };
        let bytes = u256_to_big_endian(word);
        if end > self.buf().len() {
            // Backing buffer was externally truncated (e.g. via a retained clone). Restore it
            // through `current_base + self.len` before writing.
            if self.refresh_cached_base().is_err() || end > self.buf().len() {
                return;
            }
        }
        let buf = self.buf_mut();
        unsafe {
            buf.get_unchecked_mut(true_offset..end)
                .copy_from_slice(&bytes);
        }
    }

    /// [`store_word`] variant taking the pre-rounded memory size (see
    /// [`resize_prerounded`]) so the word-rounding is computed once by the
    /// caller instead of twice per MSTORE.
    #[inline(always)]
    pub fn store_word_prerounded(
        &mut self,
        offset: usize,
        word: U256,
        new_memory_size: usize,
    ) -> Result<(), VMError> {
        let end = offset
            .checked_add(WORD_SIZE_IN_BYTES_USIZE)
            .ok_or(ExceptionalHalt::OutOfBounds)?;
        self.resize_prerounded(new_memory_size.max(end))?;
        #[expect(unsafe_code, reason = "memory resized to at least offset + 32")]
        unsafe {
            self.store_word_in_bounds(offset, word);
        }
        Ok(())
    }

    /// [`load_word`] variant taking the pre-rounded memory size (see
    /// [`resize_prerounded`]) so MLOAD computes the word-rounding once (for its
    /// gas charge) instead of twice.
    #[inline(always)]
    pub fn load_word_prerounded(
        &mut self,
        offset: usize,
        new_memory_size: usize,
    ) -> Result<U256, VMError> {
        let end = offset
            .checked_add(WORD_SIZE_IN_BYTES_USIZE)
            .ok_or(ExceptionalHalt::OutOfBounds)?;
        self.resize_prerounded(new_memory_size.max(end))?;
        #[expect(unsafe_code, reason = "memory resized to at least offset + 32")]
        Ok(unsafe { self.load_word_in_bounds(offset) })
    }

    /// Copies memory within 2 offsets. Like a memmove.
    ///
    /// Resizes if needed, because one can copy from "expanded memory", which is initialized with zeroes.
    pub fn copy_within(
        &mut self,
        from_offset: usize,
        to_offset: usize,
        size: usize,
    ) -> Result<(), VMError> {
        if size == 0 {
            return Ok(());
        }

        self.resize(
            to_offset
                .max(from_offset)
                .checked_add(size)
                .ok_or(InternalError::Overflow)?,
        )?;

        let true_from_offset = from_offset
            .checked_add(self.current_base)
            .ok_or(OutOfBounds)?;

        let true_to_offset = to_offset
            .checked_add(self.current_base)
            .ok_or(OutOfBounds)?;
        let buffer = self.buf_mut();

        buffer.copy_within(
            true_from_offset
                ..(true_from_offset
                    .checked_add(size)
                    .ok_or(InternalError::Overflow)?),
            true_to_offset,
        );

        Ok(())
    }

    #[inline(always)]
    pub fn store_zeros(&mut self, offset: usize, size: usize) -> Result<(), VMError> {
        if size == 0 {
            return Ok(());
        }

        let new_size = offset.checked_add(size).ok_or(OutOfBounds)?;
        self.resize(new_size)?;

        let real_offset = self.current_base.wrapping_add(offset);
        let buffer = self.buf_mut();

        // resize ensures bounds are correct
        #[expect(unsafe_code)]
        unsafe {
            buffer
                .get_unchecked_mut(real_offset..(real_offset.wrapping_add(size)))
                .fill(0);
        }

        Ok(())
    }

    #[allow(dead_code, reason = "used by nightly-tco fast dispatch")]
    pub(crate) fn try_copy_caller_calldata_in_bounds(
        &mut self,
        dst_offset: usize,
        range: &CallerRange,
        src_offset: usize,
        size: usize,
    ) -> bool {
        if size == 0 {
            return true;
        }
        if !Rc::ptr_eq(&range.buffer, &self.buffer) {
            return false;
        }
        let Ok(mut buf) = self.buffer.try_borrow_mut() else {
            return false;
        };
        let Some(frame_end) = self.current_base.checked_add(self.len) else {
            return false;
        };
        let Some(to) = self.current_base.checked_add(dst_offset) else {
            return false;
        };
        let Some(to_end) = to.checked_add(size) else {
            return false;
        };
        if frame_end > buf.len() || to_end > frame_end {
            return false;
        }
        let copied = range.len.saturating_sub(src_offset).min(size);
        if copied > 0 {
            let Some(from) = range.start.checked_add(src_offset) else {
                return false;
            };
            let Some(from_end) = from.checked_add(copied) else {
                return false;
            };
            if from_end > buf.len() {
                return false;
            }
            buf.copy_within(from..from_end, to);
        }
        if copied < size {
            if let Some(zeros_start) = to.checked_add(copied) {
                if let Some(zeros) = buf.get_mut(zeros_start..to_end) {
                    zeros.fill(0);
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
        drop(buf);
        self.refresh_cached_base_no_alloc();
        true
    }
}

impl Default for Memory {
    fn default() -> Self {
        Self::new()
    }
}

/// When a memory expansion is triggered, only the additional bytes of memory
/// must be paid for.
#[inline]
pub fn expansion_cost(new_memory_size: usize, current_memory_size: usize) -> Result<u64, VMError> {
    let cost = if new_memory_size <= current_memory_size {
        0
    } else {
        // We already know new_memory_size > current_memory_size,
        // and cost(x) > cost(y) where x > y, so cost should not underflow.
        cost(new_memory_size)?.wrapping_sub(cost(current_memory_size)?)
    };
    Ok(cost)
}

/// Host-independent `u64` memory expansion cost used before narrowing an allocation target to
/// `usize` so 32-bit and 64-bit hosts agree on `OutOfGas` vs host-capacity failures.
#[inline]
pub(crate) fn expansion_cost_u64(
    new_memory_size: u64,
    current_memory_size: u64,
) -> Result<u64, VMError> {
    if new_memory_size <= current_memory_size {
        Ok(0)
    } else {
        let diff = cost_u128(new_memory_size)?
            .checked_sub(cost_u128(current_memory_size)?)
            .ok_or(InternalError::Underflow)?;
        u64::try_from(diff).map_err(|_| ExceptionalHalt::OutOfGas.into())
    }
}

/// The total cost for a given `u64` memory size in `u128` to avoid premature overflow before
/// subtracting incremental expansion costs.
#[inline]
fn cost_u128(memory_size: u64) -> Result<u128, VMError> {
    let words = u128::from(memory_size.div_ceil(WORD_SIZE_IN_BYTES_U64));
    let quad = words
        .saturating_mul(words)
        .checked_div(u128::from(MEMORY_EXPANSION_QUOTIENT))
        .ok_or(InternalError::DivisionByZero)?;
    let linear = words.saturating_mul(3);
    Ok(quad.saturating_add(linear))
}

/// The total cost for a given `u64` memory size, computed in `u128` to avoid premature overflow.
#[inline]
fn cost_u64(memory_size: u64) -> Result<u64, VMError> {
    u64::try_from(cost_u128(memory_size)?).map_err(|_| ExceptionalHalt::OutOfGas.into())
}

/// The total cost for a given memory size.
/// Gas cost should always be computed in u64
#[inline]
fn cost(memory_size: usize) -> Result<u64, VMError> {
    let memory_size = u64::try_from(memory_size).map_err(|_| InternalError::TypeConversion)?;
    cost_u64(memory_size)
}

#[inline]
pub fn calculate_memory_size(offset: usize, size: usize) -> Result<usize, VMError> {
    if size == 0 {
        return Ok(0);
    }

    offset
        .checked_add(size)
        .and_then(|sum| sum.checked_next_multiple_of(WORD_SIZE_IN_BYTES_USIZE))
        .ok_or(OutOfBounds.into())
}

/// Host-independent `u64` rounded memory size used before `check_gas` so 32-bit and 64-bit hosts
/// agree on `OutOfGas` (and witness side effects like `observe_cold_check`) before narrowing to
/// `usize`.
#[inline]
pub(crate) fn calculate_memory_size_u64(offset: u64, size: u64) -> Result<u64, VMError> {
    if size == 0 {
        return Ok(0);
    }

    offset
        .checked_add(size)
        .and_then(|sum| sum.checked_next_multiple_of(WORD_SIZE_IN_BYTES_U64))
        .ok_or(OutOfBounds.into())
}

#[cfg(test)]
mod miri_growth_tests;
#[cfg(test)]
mod miri_hotpath_torture_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn caller_range(c: &CallData) -> Option<&CallerRange> {
        if let CallData::CallerMemory(r) = c {
            Some(r)
        } else {
            None
        }
    }

    struct OwnedDropFlag {
        dropped: Arc<AtomicBool>,
        data: Vec<u8>,
    }

    impl AsRef<[u8]> for OwnedDropFlag {
        fn as_ref(&self) -> &[u8] {
            &self.data
        }
    }

    impl Drop for OwnedDropFlag {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn caller_memory_try_as_slice_returns_none_after_reset_or_truncation() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        let view = parent.calldata_view(0, 4).unwrap();

        #[expect(
            unsafe_code,
            reason = "single-threaded test; buffer not mutated during read"
        )]
        let slice_before = unsafe { view.try_as_slice() };
        assert_eq!(slice_before, Some(&[0x11, 0x22, 0x33, 0x44][..]));

        // Truncating a child base below the view invalidates a child view.
        let mut child = parent.next_memory();
        child.store_data(0, &[0xAA, 0xBB, 0xCC, 0xDD]).unwrap();
        let child_view = child.calldata_view(0, 4).unwrap();
        #[expect(
            unsafe_code,
            reason = "single-threaded test; buffer not mutated during read"
        )]
        let child_before = unsafe { child_view.try_as_slice() };
        assert_eq!(child_before, Some(&[0xAA, 0xBB, 0xCC, 0xDD][..]));

        child.truncate_to_base();
        #[expect(
            unsafe_code,
            reason = "single-threaded test; checking stale view bounds"
        )]
        let child_after_truncate = unsafe { child_view.try_as_slice() };
        assert_eq!(child_after_truncate, None);

        // Resetting parent while a view still shares its Rc detaches parent without corrupting
        // the live view; clearing the underlying buffer directly still returns None.
        let shared_buf = Rc::clone(&parent.buffer);
        parent.reset_for_reuse();
        #[expect(
            unsafe_code,
            reason = "single-threaded test; checking detached view stays valid then stale bounds"
        )]
        let (parent_after_reset, while_mut_borrowed, parent_after_clear) = unsafe {
            let after_reset = view.try_as_slice().map(<[u8]>::to_vec);
            let while_borrowed = {
                let mut guard = shared_buf.borrow_mut();
                let res = view.try_as_slice().map(<[u8]>::to_vec);
                guard.clear();
                res
            };
            let after_clear = view.try_as_slice().map(<[u8]>::to_vec);
            (after_reset, while_borrowed, after_clear)
        };
        assert_eq!(
            parent_after_reset.as_deref(),
            Some(&[0x11, 0x22, 0x33, 0x44][..])
        );
        assert_eq!(while_mut_borrowed, None);
        assert_eq!(parent_after_clear, None);
        // Live mutable borrow on the shared buffer must return `VMError::Internal` from
        // `CallData::with_slice` rather than panicking on `RefCell::borrow()`.
        let _mut_guard = shared_buf.borrow_mut();
        assert!(matches!(
            view.with_slice(|s| s.len()),
            Err(VMError::Internal(_))
        ));
    }

    #[test]
    fn refresh_cached_base_restores_buffer_if_clone_cleared_it() {
        let mut frame_mem = Memory::new();
        frame_mem.store_data(0, &[0x42; 32]).unwrap();
        let retained_clone = frame_mem.clone();
        // Simulate internal truncation of the shared Vec (base == 0).
        retained_clone.buffer.borrow_mut().clear();
        assert_eq!(frame_mem.buffer.borrow().len(), 0);
        assert_eq!(frame_mem.len(), 32);

        frame_mem.refresh_cached_base().unwrap();
        assert!(frame_mem.buffer.borrow().len() >= 32);
        #[expect(
            unsafe_code,
            reason = "refresh_cached_base restored buffer length >= 32"
        )]
        let loaded = unsafe { frame_mem.load_word_cached(0) };
        assert_eq!(loaded, U256::zero());

        // Also test a child frame with nonzero current_base (ensures current_base + len is restored,
        // not merely self.len).
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11; 64]).unwrap();
        let mut child = parent.next_memory();
        let child_base = child.current_base;
        assert!(child_base >= 64);
        child.store_data(0, &[0x99; 32]).unwrap();
        let child_clone = child.clone();
        child_clone.buffer.borrow_mut().clear();
        assert_eq!(child.buffer.borrow().len(), 0);

        child.refresh_cached_base().unwrap();
        assert!(child.buffer.borrow().len() >= child_base.saturating_add(32));
        #[expect(
            unsafe_code,
            reason = "refresh_cached_base restored buffer length >= child_base + 32"
        )]
        let child_loaded = unsafe { child.load_word_cached(0) };
        assert_eq!(child_loaded, U256::zero());
    }

    #[test]
    fn reset_for_reuse_detaches_when_shared_and_reuses_when_unique() {
        // Unique owner: clears in place and preserves allocation address/capacity.
        let mut unique = Memory::new();
        unique.store_data(0, &[0x55; 64]).unwrap();
        let addr_before = unique.buffer_addr();
        unique.reset_for_reuse();
        assert_eq!(unique.len(), 0);
        assert_eq!(unique.buffer_addr(), addr_before);

        // Shared with a suspended parent and an empty child frame: calling `reset_for_reuse()`
        // on a retained clone detaches instead of clearing the shared buffer.
        let mut parent = Memory::new();
        parent.store_data(0, &[0xAB; 64]).unwrap();
        let mut empty_child = parent.next_memory();
        let mut retained = empty_child.clone();
        retained.reset_for_reuse();
        assert_eq!(retained.len(), 0);
        // Refreshing the empty child must not leave parent's buffer truncated.
        empty_child.refresh_cached_base().unwrap();
        let parent_bytes = parent.load_range(0, 64).unwrap();
        assert_eq!(parent_bytes.as_ref(), &[0xAB; 64]);
    }

    #[test]
    fn retained_child_memory_clone_stays_safe_after_truncate_to_base() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11; 64]).unwrap();
        let mut child = parent.next_memory();
        child.store_data(0, &[0x22; 64]).unwrap();
        let mut retained_child = child.clone();

        // Each accessor gets a freshly truncated backing buffer so recovery is tested
        // independently on `load_range`, `load_word`, `load_word_prerounded`, and
        // `load_range_const::<0>`.
        child.truncate_to_base();
        assert_eq!(retained_child.len(), 64);
        let backing_len_before = retained_child.buffer.borrow().len();
        assert_eq!(retained_child.load_range_const::<0>(0).unwrap(), [0u8; 0]);
        assert_eq!(
            retained_child.load_range_const::<0>(usize::MAX).unwrap(),
            [0u8; 0]
        );
        assert_eq!(retained_child.len(), 64);
        assert_eq!(retained_child.buffer.borrow().len(), backing_len_before);
        let range = retained_child.load_range(0, 32).unwrap();
        assert_eq!(range.as_ref(), &[0u8; 32]);
        assert_eq!(retained_child.len(), 64);
        // Full logical range (all 64 bytes past current_base) must be physically backed after
        // resizing a smaller prefix (32 bytes), so unchecked access to the tail [32..64] is valid.
        let tail_start = retained_child.current_base.saturating_add(32);
        let tail_end = retained_child.current_base.saturating_add(64);
        assert!(retained_child.buffer.borrow().len() >= tail_end);
        assert_eq!(
            retained_child.buffer.borrow().get(tail_start..tail_end),
            Some(&[0u8; 32][..])
        );

        // Partial backing prefix: store nonzero bytes into the first 32 bytes while logical len
        // is 64, then truncate the tail and verify `clean_from_base` still clears the prefix.
        retained_child.store_data(0, &[0x77; 32]).unwrap();
        let partial_end = retained_child.current_base.saturating_add(32);
        retained_child.buffer.borrow_mut().truncate(partial_end);
        retained_child.clean_from_base();
        assert_eq!(
            retained_child
                .buffer
                .borrow()
                .get(retained_child.current_base..partial_end),
            Some(&[0u8; 32][..])
        );

        child.truncate_to_base();
        assert_eq!(retained_child.load_word(32).unwrap(), U256::zero());

        child.truncate_to_base();
        assert_eq!(
            retained_child.load_word_prerounded(0, 32).unwrap(),
            U256::zero()
        );
        assert!(
            retained_child.buffer.borrow().len() >= retained_child.current_base.saturating_add(64)
        );

        // Direct `load_word_in_bounds` / `store_word_in_bounds` must also stay safe when the
        // backing buffer was externally truncated (full truncation and partial-word truncation).
        child.truncate_to_base();
        #[expect(
            unsafe_code,
            reason = "testing load_word_in_bounds and store_word_in_bounds truncation safety"
        )]
        unsafe {
            assert_eq!(retained_child.load_word_in_bounds(0), U256::zero());
            retained_child.store_word_in_bounds(0, U256::from(0xDEAD_BEEFu64));
            assert_eq!(
                retained_child.load_word_in_bounds(0),
                U256::from(0xDEAD_BEEFu64)
            );
            // Partial-word truncation: keep first 16 bytes of a stored word, truncate the tail.
            retained_child.store_data(0, &[0xAB; 32]).unwrap();
            retained_child
                .buffer
                .borrow_mut()
                .truncate(retained_child.current_base.saturating_add(16));
            let mut expected_partial = [0u8; 32];
            expected_partial[..16].fill(0xAB);
            assert_eq!(
                retained_child.load_word_in_bounds(0),
                u256_from_big_endian_const(expected_partial)
            );
        }

        // Parent's memory region below child's base stays completely intact.
        assert_eq!(parent.load_range(0, 64).unwrap().as_ref(), &[0x11; 64]);

        // Word-rounding overflow returns deterministic EVM `OutOfBounds`, while exceeding the
        // host `isize::MAX` address-space cap propagates as `VMError::Internal` (never a
        // consensus-divergent EVM revert), without mutating `self.len`.
        let mut fresh_overflow = Memory::new();
        assert!(matches!(
            fresh_overflow.resize(usize::MAX - 30),
            Err(VMError::ExceptionalHalt(OutOfBounds))
        ));
        assert_eq!(fresh_overflow.len(), 0);

        let over_isize = usize::try_from(isize::MAX).unwrap().saturating_add(1);
        for bad_size in [usize::MAX - 31, over_isize] {
            let mut fresh = Memory::new();
            assert!(matches!(fresh.resize(bad_size), Err(VMError::Internal(_))));
            assert_eq!(fresh.len(), 0);
            let mut fresh_pre = Memory::new();
            assert!(matches!(
                fresh_pre.resize_prerounded(bad_size),
                Err(VMError::Internal(_))
            ));
            assert_eq!(fresh_pre.len(), 0);
        }
    }

    #[test]
    fn store_data_fast_path_vs_growth_path() {
        let mut mem = Memory::new();
        mem.store_data(0, &[0xAA; 64]).unwrap();
        assert_eq!(mem.len(), 64);

        mem.store_data(0, &[0xBB; 32]).unwrap();
        assert_eq!(mem.len(), 64);
        let loaded = mem.load_range(0, 32).unwrap();
        assert_eq!(loaded.as_ref(), &[0xBB; 32]);
        let tail = mem.load_range(32, 32).unwrap();
        assert_eq!(tail.as_ref(), &[0xAA; 32]);

        mem.store_data(60, &[0xCC; 8]).unwrap();
        assert!(mem.len() >= 68);
        let loaded = mem.load_range(60, 8).unwrap();
        assert_eq!(loaded.as_ref(), &[0xCC; 8]);
    }

    #[test]
    fn resize_and_calldata_view_zero_len() {
        let mut mem = Memory::new();
        let cd = mem.resize_and_calldata_view(64, 0, 0).unwrap();
        assert!(mem.len() >= 64);
        assert_eq!(cd.len(), 0);
    }

    #[test]
    fn resize_and_calldata_view_builds_caller_range() {
        let mut mem = Memory::new();
        mem.store_data(0, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
            .unwrap();
        let cd = mem.resize_and_calldata_view(64, 2, 4).unwrap();
        assert!(mem.len() >= 64);
        assert_eq!(cd.len(), 4);
        cd.with_slice(|s| {
            assert_eq!(s, &[0x33, 0x44, 0x55, 0x66]);
        })
        .unwrap();
    }

    #[test]
    fn resize_and_calldata_view_enlarges_to_cover_args() {
        let mut mem = Memory::new();
        let cd = mem.resize_and_calldata_view(32, 60, 8).unwrap();
        assert!(mem.len() >= 68);
        assert_eq!(cd.len(), 8);
    }

    #[test]
    fn return_data_inline_stores_small_slices_without_heap() {
        let rd = ReturnData::from_slice(&[1, 2, 3]);
        assert!(matches!(rd.0, ReturnDataInner::Inline { len: 3, .. }));
        assert_eq!(rd.as_slice(), &[1, 2, 3]);
        assert_eq!(rd.len(), 3);
        assert!(!rd.is_empty());
    }

    #[test]
    fn return_data_inline_stores_exactly_64_bytes() {
        let data: Vec<u8> = (0..64).collect();
        let rd = ReturnData::from_slice(&data);
        assert!(matches!(rd.0, ReturnDataInner::Inline { len: 64, .. }));
        assert_eq!(rd.as_slice(), data.as_slice());
    }

    #[test]
    fn return_data_heap_stores_65_bytes() {
        let data: Vec<u8> = (0..65).collect();
        let rd = ReturnData::from_slice(&data);
        assert!(matches!(rd.0, ReturnDataInner::Heap(_)));
        assert_eq!(rd.as_slice(), data.as_slice());
        assert_eq!(rd.len(), 65);
    }

    #[test]
    fn return_data_empty_default_is_empty() {
        let rd = ReturnData::default();
        assert!(matches!(rd.0, ReturnDataInner::Empty));
        assert!(rd.is_empty());
        assert_eq!(rd.len(), 0);
        assert!(rd.as_slice().is_empty());
    }

    #[test]
    fn return_data_clear_resets_to_empty() {
        let mut rd = ReturnData::from_slice(&[1, 2, 3]);
        rd.clear();
        assert!(rd.is_empty());
        assert!(matches!(rd.0, ReturnDataInner::Empty));
    }

    #[test]
    fn return_data_into_bytes_empty_returns_empty_bytes() {
        let rd = ReturnData::default();
        let b = rd.into_bytes();
        assert!(b.is_empty());
    }

    #[test]
    fn return_data_into_bytes_canonical_zero_word_is_static() {
        let rd = ReturnData::from_slice(&[0u8; 32]);
        let b = rd.into_bytes();
        assert_eq!(b.len(), 32);
        assert_eq!(b.as_ref(), &[0u8; 32]);
    }

    #[test]
    fn return_data_into_bytes_canonical_one_word_is_static() {
        let mut one = [0u8; 32];
        one[31] = 1;
        let rd = ReturnData::from_slice(&one);
        let b = rd.into_bytes();
        assert_eq!(b.len(), 32);
        assert_eq!(b.as_ref(), &one);
    }

    #[test]
    fn return_data_into_bytes_non_canonical_32_bytes_copies() {
        let mut data = [0u8; 32];
        data[0] = 0xFF;
        let rd = ReturnData::from_slice(&data);
        let b = rd.into_bytes();
        assert_eq!(b.as_ref(), data.as_slice());
    }

    #[test]
    fn return_data_into_bytes_heap_passthrough() {
        let data: Vec<u8> = (0..100).collect();
        let original = Bytes::copy_from_slice(&data);
        let rd = ReturnData(ReturnDataInner::Heap(original.clone()));
        let b = rd.into_bytes();
        assert_eq!(b, original);
    }

    #[test]
    fn return_data_from_bytes_empty_preserves_bytes() {
        let rd = ReturnData::from_bytes(Bytes::new());
        assert!(rd.is_empty());
        assert!(rd.as_slice().is_empty());
        assert!(matches!(rd.0, ReturnDataInner::Heap(_)));

        let dropped = Arc::new(AtomicBool::new(false));
        let owner = OwnedDropFlag {
            dropped: dropped.clone(),
            data: vec![],
        };
        let bytes = Bytes::from_owner(owner);
        let rd = ReturnData::from_bytes(bytes);
        assert!(rd.is_empty());
        assert!(!dropped.load(Ordering::SeqCst));
        drop(rd);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn return_data_from_bytes_non_empty_is_heap() {
        let rd = ReturnData::from_bytes(Bytes::from_static(&[1, 2, 3]));
        assert!(matches!(rd.0, ReturnDataInner::Heap(_)));
        assert_eq!(rd.as_slice(), &[1, 2, 3]);
    }

    #[test]
    fn return_data_equality_across_variants() {
        let inline = ReturnData::from_slice(&[1, 2, 3]);
        let heap = ReturnData(ReturnDataInner::Heap(Bytes::from_static(&[1, 2, 3])));
        assert_eq!(inline, heap);
    }

    #[test]
    fn return_data_deref_enables_slice_ops() {
        let rd = ReturnData::from_slice(&[10, 20, 30, 40]);
        assert_eq!(rd.get(1..3), Some(&[20u8, 30][..]));
        assert_eq!(rd.first(), Some(&10u8));
    }

    #[test]
    fn return_data_clone_preserves_data() {
        let rd = ReturnData::from_slice(&[5, 6, 7]);
        let rd2 = rd.clone();
        assert_eq!(rd, rd2);
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_basic() {
        let mut parent = Memory::new();
        parent
            .store_data(0, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
            .unwrap();
        let view = parent.calldata_view(0, 8).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(64).unwrap();
        assert!(child.try_copy_caller_calldata_in_bounds(0, range, 0, 8));
        let result = child.load_range(0, 8).unwrap();
        assert_eq!(
            result.as_ref(),
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_zero_pad() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0xAA, 0xBB, 0xCC]).unwrap();
        let view = parent.calldata_view(0, 3).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(64).unwrap();
        assert!(child.try_copy_caller_calldata_in_bounds(0, range, 1, 8));
        let result = child.load_range(0, 8).unwrap();
        assert_eq!(result.as_ref(), &[0xBB, 0xCC, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_src_past_range() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11, 0x22]).unwrap();
        let view = parent.calldata_view(0, 2).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(64).unwrap();
        assert!(child.try_copy_caller_calldata_in_bounds(0, range, 10, 4));
        let result = child.load_range(0, 4).unwrap();
        assert_eq!(result.as_ref(), &[0, 0, 0, 0]);
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_dst_out_of_bounds() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11]).unwrap();
        let view = parent.calldata_view(0, 1).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(32).unwrap();
        assert!(!child.try_copy_caller_calldata_in_bounds(30, range, 0, 8));
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_active_borrow() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11]).unwrap();
        let view = parent.calldata_view(0, 1).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(32).unwrap();
        let buf_clone = Rc::clone(&child.buffer);
        let _guard = buf_clone.borrow_mut();
        assert!(!child.try_copy_caller_calldata_in_bounds(0, range, 0, 1));
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_different_rc() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11]).unwrap();
        let view = parent.calldata_view(0, 1).unwrap();
        let range = caller_range(&view).unwrap();
        let mut unrelated = Memory::new();
        unrelated.resize(32).unwrap();
        assert!(!unrelated.try_copy_caller_calldata_in_bounds(0, range, 0, 1));
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_zero_size() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0x11]).unwrap();
        let view = parent.calldata_view(0, 1).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        assert!(child.try_copy_caller_calldata_in_bounds(0, range, 0, 0));
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_overlapping() {
        let mut parent = Memory::new();
        parent.store_data(0, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let view = parent.calldata_view(0, 8).unwrap();
        let range = caller_range(&view).unwrap();
        assert!(parent.try_copy_caller_calldata_in_bounds(2, range, 0, 6));
        let result = parent.load_range(0, 8).unwrap();
        assert_eq!(result.as_ref(), &[1, 2, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn return_data_clear_heap_preserves_owner() {
        let dropped = Arc::new(AtomicBool::new(false));
        let owner = OwnedDropFlag {
            dropped: dropped.clone(),
            data: vec![1, 2, 3, 4],
        };
        let bytes = Bytes::from_owner(owner);
        let mut rd = ReturnData::from_bytes(bytes);
        assert_eq!(rd.len(), 4);
        rd.clear();
        assert!(rd.is_empty());
        assert!(rd.as_slice().is_empty());
        assert!(matches!(rd.0, ReturnDataInner::Heap(_)));
        assert!(!dropped.load(Ordering::SeqCst));
        drop(rd);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_rejects_truncated_frame_backing() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0xAA; 32]).unwrap();
        let view = parent.calldata_view(0, 32).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(64).unwrap();
        child.store_data(0, &[0xBB; 64]).unwrap();
        let snapshot: Vec<u8> = child.buffer.borrow().clone();
        child
            .buffer
            .borrow_mut()
            .truncate(child.current_base.saturating_add(32));
        assert!(!child.try_copy_caller_calldata_in_bounds(0, range, 0, 8));
        assert_eq!(
            *child.buffer.borrow(),
            *snapshot
                .get(..child.current_base.saturating_add(32))
                .unwrap()
        );
    }

    #[test]
    fn try_copy_caller_calldata_in_bounds_rejects_dst_past_frame_end() {
        let mut parent = Memory::new();
        parent.store_data(0, &[0xAA; 8]).unwrap();
        let view = parent.calldata_view(0, 8).unwrap();
        let range = caller_range(&view).unwrap();
        let mut child = parent.next_memory();
        child.resize(32).unwrap();
        child
            .buffer
            .borrow_mut()
            .resize(child.current_base.saturating_add(64), 0);
        assert!(!child.try_copy_caller_calldata_in_bounds(30, range, 0, 8));
    }

    #[test]
    fn restore_after_child_return_fuses_truncate_and_copy() {
        let mut parent = Memory::new();
        parent.resize(64).unwrap();
        parent.store_data(0, &[0x11; 32]).unwrap();

        let mut child = parent.next_memory();
        child.resize(128).unwrap();
        child.store_data(0, &[0xCC; 64]).unwrap();
        assert!(parent.buffer.borrow().len() >= 192);

        // Shared buffer, non-empty return slice: truncates child tail and copies into parent.
        parent
            .restore_after_child_return(&child, 32, &[0x22; 16])
            .unwrap();
        assert_eq!(parent.buffer.borrow().len(), 64);
        assert_eq!(parent.load_range(0, 32).unwrap().as_ref(), &[0x11; 32]);
        assert_eq!(parent.load_range(32, 16).unwrap().as_ref(), &[0x22; 16]);
        assert_eq!(parent.load_range(48, 16).unwrap().as_ref(), &[0x00; 16]);

        // Shared buffer, empty return slice: still truncates child tail.
        let mut child2 = parent.next_memory();
        child2.resize(64).unwrap();
        assert_eq!(parent.buffer.borrow().len(), 128);
        parent.restore_after_child_return(&child2, 0, &[]).unwrap();
        assert_eq!(parent.buffer.borrow().len(), 64);

        // Shared buffer, return-offset overflow: still truncates child tail before returning Err.
        let mut child3 = parent.next_memory();
        child3.resize(64).unwrap();
        child3.store_data(0, &[0xEE; 32]).unwrap();
        assert_eq!(parent.buffer.borrow().len(), 128);
        assert!(
            parent
                .restore_after_child_return(&child3, usize::MAX, &[0x44; 4])
                .is_err()
        );
        assert_eq!(parent.buffer.borrow().len(), 64);

        // Detached child buffer: truncates child's own buffer and writes parent's buffer.
        let mut detached = Memory::new();
        detached.resize(64).unwrap();
        detached.store_data(0, &[0xDD; 32]).unwrap();
        parent
            .restore_after_child_return(&detached, 48, &[0x33; 16])
            .unwrap();
        assert_eq!(detached.buffer.borrow().len(), 0);
        assert_eq!(parent.load_range(48, 16).unwrap().as_ref(), &[0x33; 16]);

        // Externally truncated shared backing buffer falls back cleanly to resize + store.
        let mut child3 = parent.next_memory();
        child3.resize(32).unwrap();
        parent.buffer.borrow_mut().truncate(16);
        parent
            .restore_after_child_return(&child3, 32, &[0x44; 16])
            .unwrap();
        assert_eq!(parent.buffer.borrow().len(), 64);
        assert_eq!(parent.load_range(32, 16).unwrap().as_ref(), &[0x44; 16]);
    }

    #[test]
    fn with_range_fast_path_and_truncated_backing_fallback() {
        let mut mem = Memory::new();
        mem.store_data(0, &[0xAA; 32]).unwrap();
        // Fast path: new_size <= self.len and backing intact.
        let got = mem.with_range(0, 16, |s| s.to_vec()).unwrap();
        assert_eq!(got, vec![0xAA; 16]);

        // Externally truncated backing buffer must restore zeros cleanly.
        mem.buffer.borrow_mut().truncate(8);
        let got_after_trunc = mem.with_range(0, 16, |s| s.to_vec()).unwrap();
        assert_eq!(got_after_trunc.get(..8), Some([0xAA; 8].as_slice()));
        assert_eq!(got_after_trunc.get(8..), Some([0x00; 8].as_slice()));
        assert_eq!(mem.buffer.borrow().len(), 32);
    }

    #[test]
    fn calldata_from_bytes_ref_empty_is_zero_clone() {
        let empty = Bytes::new();
        let cd = CallData::from_bytes_ref(&empty);
        assert!(cd.is_empty());

        let non_empty = Bytes::from_static(&[1, 2, 3, 4]);
        let cd2 = CallData::from_bytes_ref(&non_empty);
        assert_eq!(cd2.to_bytes().unwrap().as_ref(), &[1, 2, 3, 4]);
    }
}
