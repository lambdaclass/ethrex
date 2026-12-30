/// `OnceCell` replacement for the ZisK zkVM guest (riscv64).
///
/// `once_cell::sync::OnceCell` atomics are pure overhead in zkVM guest.
/// This struct copies the methods from `once_cell::unsync::OnceCell` and uses unsafe
/// to get around the Sync requirement.
///
/// This code is only sound because the guest is guaranteed to be single-threaded.
pub struct OnceCell<T>(core::cell::UnsafeCell<Option<T>>);

// SAFETY: not actually thread-safe: two threads could race in `try_insert`. It is
// sound only because the ZisK guest runs on a single thread, so the type is never
// shared across threads in practice. The impl is therefore limited to the ZisK
// zkVM target itself (`riscv64ima-zisk-zkvm-elf`: `target_os = "zkvm"`,
// `target_vendor = "zisk"`), not to any riscv64 build with the `zisk` feature: a
// threaded riscv64 Linux build keeps `once_cell::sync::OnceCell`. Host builds (where
// this module is compiled only for tests) keep this type `!Sync`. If the ZisK guest
// ever runs more than one thread, this impl must go.
#[cfg(all(feature = "zisk", target_os = "zkvm", target_vendor = "zisk"))]
unsafe impl<T: Sync> Sync for OnceCell<T> {}

impl<T> OnceCell<T> {
    #[inline]
    pub fn new() -> Self {
        Self(core::cell::UnsafeCell::new(None))
    }

    #[inline]
    pub fn get(&self) -> Option<&T> {
        // SAFETY: only one thread uses the cell (see the `Sync` impl). On it, the only
        // `&mut` to the slot is the one in `try_insert`, which is created only when the
        // slot is `None` (so no `&T` from `get` exists yet) and is not held across any
        // call into user code.
        unsafe { &*self.0.get() }.as_ref()
    }

    #[inline]
    pub fn get_or_init(&self, f: impl FnOnce() -> T) -> &T {
        match self.get_or_try_init(|| Ok::<T, core::convert::Infallible>(f())) {
            Ok(val) => val,
            Err(e) => match e {},
        }
    }

    #[inline]
    pub fn get_or_try_init<E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
        if let Some(val) = self.get() {
            return Ok(val);
        }
        self.try_init(f)
    }

    #[inline]
    pub fn set(&self, value: T) -> Result<(), T> {
        match self.try_insert(value) {
            Ok(_) => Ok(()),
            Err((_, value)) => Err(value),
        }
    }

    /// Takes the value out, leaving the cell uninitialized.
    ///
    /// Mirrors `once_cell::sync::OnceCell::take`, which `BlockHeader::hash` is
    /// cleared through in `into_with_burned_fees`. This cell and that one are
    /// selected by a `cfg` no host build resolves to this side, so a method
    /// missing here surfaces only in a ZisK guest build.
    #[inline]
    pub fn take(&mut self) -> Option<T> {
        self.0.get_mut().take()
    }

    #[inline]
    pub fn try_insert(&self, value: T) -> Result<&T, (&T, T)> {
        if let Some(old) = self.get() {
            return Err((old, value));
        }
        // SAFETY: the slot is `None`, so no `&T` into it exists, and only one thread
        // uses the cell. The `&mut` lives only for the `insert`, which drops nothing
        // (the slot is empty) and so runs no user code.
        let slot = unsafe { &mut *self.0.get() };
        Ok(slot.insert(value))
    }

    #[inline]
    fn try_init<E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
        let val = f()?;
        // `f` may have initialized this same cell (reentrant init) and handed out a
        // `&T` to that value. Writing the slot unconditionally would drop that value
        // while the reference is live (use-after-free in release builds, where the old
        // `debug_assert!` is compiled out). `try_insert` only writes an empty slot;
        // panic on reentrancy as `once_cell::unsync::OnceCell` does.
        match self.try_insert(val) {
            Ok(val) => Ok(val),
            Err(_) => panic!("reentrant init"),
        }
    }
}

impl<T: PartialEq> PartialEq for OnceCell<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl<T> Default for OnceCell<T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Eq> Eq for OnceCell<T> {}

impl<T: Clone> Clone for OnceCell<T> {
    #[inline]
    fn clone(&self) -> OnceCell<T> {
        match self.get() {
            Some(value) => OnceCell::from(value.clone()),
            None => OnceCell::new(),
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for OnceCell<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_tuple("OnceCell");
        match self.get() {
            Some(v) => d.field(v),
            None => d.field(&format_args!("<uninit>")),
        };
        d.finish()
    }
}

impl<T> From<T> for OnceCell<T> {
    #[inline]
    fn from(value: T) -> Self {
        OnceCell(core::cell::UnsafeCell::new(Some(value)))
    }
}

#[cfg(test)]
mod tests {
    use super::OnceCell;

    #[test]
    fn get_set_take_and_clone() {
        let mut cell: OnceCell<String> = OnceCell::new();
        assert!(cell.get().is_none());
        assert_eq!(cell.get_or_init(|| String::from("a")), "a");
        assert_eq!(cell.set(String::from("b")), Err(String::from("b")));
        let clone = cell.clone();
        assert!(clone == cell);
        assert_eq!(cell.take().as_deref(), Some("a"));
        assert!(cell.get().is_none());
        assert_eq!(clone.get().map(String::as_str), Some("a"));
        assert_eq!(cell.get_or_try_init(|| Err::<String, ()>(())), Err(()));
        assert!(cell.try_insert(String::from("c")).is_ok());
        assert_eq!(cell.get().map(String::as_str), Some("c"));
    }

    /// Regression: `try_init` used to write the slot unconditionally after running
    /// `f`. If `f` initialized the same cell, the value it got a reference to was
    /// dropped while that reference was live. Without the fix, Miri reports the
    /// use-after-free under `--release` (in debug builds a `debug_assert!` fired first).
    #[test]
    #[should_panic(expected = "reentrant init")]
    fn reentrant_init_panics_instead_of_freeing_a_live_value() {
        let cell: OnceCell<String> = OnceCell::new();
        let mut inner: Option<&String> = None;
        cell.get_or_init(|| {
            inner = Some(cell.get_or_init(|| String::from("inner")));
            String::from("outer")
        });
        assert_eq!(inner.map(String::as_str), Some("inner"));
    }
}
