//! ZisK profile tags: what each component of the guest costs under `ziskemu -X` (its per-tag
//! cost report), so a profile run attributes the run's cost component by component, and what
//! each precompile's glue costs beside its accelerator calls.
//!
//! The tags partition the run. One tag is open at a time: a scope opened inside another pauses
//! it until the scope closes, so a tag's cost is what its own code spent, and what the run
//! spends outside every tag is the residual no component claims. A precompile's accelerator tag
//! is the one exception: it nests inside its precompile's tag, which keeps counting, so the
//! precompile's glue is its tag's cost less its accelerator tag's.
//!
//! The tags exist only in a ZisK build with the `profiling` feature, whose ELF attributes cost
//! per tag and is never proved (`bin/zisk` with its `profiling` feature); `bin/zisk` defines
//! the markers there. Everywhere else [`profile_scope!`](crate::profile_scope) and
//! [`profile_outside!`](crate::profile_outside) expand to nothing around their code and the
//! functions only run their closures, so a release ELF does not change with the tags.

/// A component of the guest with code of its own to tag. Precompiles are tagged per precompile
/// instead ([`precompile`]). ziskemu's `-X` report is keyed by these names, so they stay
/// stable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    /// Platform, panic, build: reading the input and installing the panic hook.
    Platform,
    /// Schema id, sentinel, output: the output's encoding and its write.
    SchemaOutput,
    SszDecode,
    HashTreeRoot,
    WitnessHeaders,
    WitnessIndex,
    /// Witness decode and MPT reads.
    WitnessReads,
    BlockReconstruction,
    HeaderValidation,
    /// Transaction decode, sender recovery.
    TransactionDecode,
    /// Transaction admission and gas accounting: a transaction's processing outside its decode,
    /// its frames and its state accesses.
    TransactionAdmission,
    /// EVM interpreter loop: the dispatch loop and the frame stack around it.
    Interpreter,
    /// U256 arithmetic: the opcodes on ZisK's arithmetic syscalls.
    U256,
    /// JUMPDEST analysis and code preparation.
    CodePreparation,
    /// State overlay, journal, warm sets.
    State,
    /// BAL recording and comparison.
    Bal,
    KeccakOpcode,
    /// System calls and requests.
    SystemCalls,
    Withdrawals,
    /// Receipts, bloom, receipts root.
    Receipts,
    PostStateRoot,
    /// The keccak memo's own lookups and inserts. A hash it computes on a miss is the
    /// caller's cost, as it would be without the memo.
    KeccakMemo,
}

impl Tag {
    pub const ALL: [Tag; 22] = [
        Tag::Platform,
        Tag::SchemaOutput,
        Tag::SszDecode,
        Tag::HashTreeRoot,
        Tag::WitnessHeaders,
        Tag::WitnessIndex,
        Tag::WitnessReads,
        Tag::BlockReconstruction,
        Tag::HeaderValidation,
        Tag::TransactionDecode,
        Tag::TransactionAdmission,
        Tag::Interpreter,
        Tag::U256,
        Tag::CodePreparation,
        Tag::State,
        Tag::Bal,
        Tag::KeccakOpcode,
        Tag::SystemCalls,
        Tag::Withdrawals,
        Tag::Receipts,
        Tag::PostStateRoot,
        Tag::KeccakMemo,
    ];

    /// The name the emulator reports the tag's cost under.
    pub const fn name(self) -> &'static str {
        match self {
            Tag::Platform => "platform",
            Tag::SchemaOutput => "schema_output",
            Tag::SszDecode => "ssz_decode",
            Tag::HashTreeRoot => "hash_tree_root",
            Tag::WitnessHeaders => "witness_headers",
            Tag::WitnessIndex => "witness_index",
            Tag::WitnessReads => "witness_reads",
            Tag::BlockReconstruction => "block_reconstruction",
            Tag::HeaderValidation => "header_validation",
            Tag::TransactionDecode => "transaction_decode",
            Tag::TransactionAdmission => "transaction_admission",
            Tag::Interpreter => "interpreter",
            Tag::U256 => "u256",
            Tag::CodePreparation => "code_preparation",
            Tag::State => "state",
            Tag::Bal => "bal",
            Tag::KeccakOpcode => "keccak_opcode",
            Tag::SystemCalls => "system_calls",
            Tag::Withdrawals => "withdrawals",
            Tag::Receipts => "receipts",
            Tag::PostStateRoot => "post_state_root",
            Tag::KeccakMemo => "keccak_memo",
        }
    }
}

/// The tag [`calibrate`] runs its empty scopes in, and the tag of those scopes: the markers'
/// own bookkeeping in a resumed interval and in a scope's own interval, which a report's
/// reader takes off every tag's cost.
pub const CALIBRATION: &str = "profile_calibration";
pub const INTERVAL: &str = "profile_interval";

/// The prefix of the tags [`report_resumes`] names after each tag's count of resumed intervals.
pub const RESUMES: &str = "profile_resumes";

/// Attributes what the rest of the enclosing block costs to `Tag::$tag`, pausing the tag that
/// was open until the block ends.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
#[macro_export]
macro_rules! profile_scope {
    ($tag:ident) => {
        let _profile_scope = $crate::profile::Scope::enter(
            &$crate::profile::ENTRIES[$crate::profile::Tag::$tag as usize],
        );
    };
}

/// Expands to nothing outside a ZisK profiling build.
#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")))]
#[macro_export]
macro_rules! profile_scope {
    ($tag:ident) => {};
}

/// `$work`, attributed to the tag that was open before the innermost scope: work a scope does
/// on its caller's behalf.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
#[macro_export]
macro_rules! profile_outside {
    ($work:expr) => {{
        let _profile_scope = $crate::profile::Scope::outside();
        $work
    }};
}

/// Exactly `$work` outside a ZisK profiling build.
#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")))]
#[macro_export]
macro_rules! profile_outside {
    ($work:expr) => {
        $work
    };
}

/// Runs `run` inside the tag `name`, each accelerator call it makes inside the tag
/// `accelerators`.
#[inline(always)]
pub fn precompile<T>(name: &'static str, accelerators: &'static str, run: impl FnOnce() -> T) -> T {
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
    {
        glue::enter_precompile(name, accelerators);
        let _scope = Scope(());
        run()
    }
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")))]
    {
        let _ = (name, accelerators);
        run()
    }
}

/// Runs `run`, one `zkvm_*` call, inside the accelerator tag of the precompile running now.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
#[inline(always)]
pub(crate) fn accelerator<T>(run: impl FnOnce() -> T) -> T {
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
    {
        glue::accelerator(run)
    }
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")))]
    {
        run()
    }
}

/// A tag's name as the emulator reads it at a marker's address: a pointer to its bytes, then
/// its length. A null pointer is no tag.
#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
#[repr(C)]
pub struct Name {
    bytes: *const u8,
    len: usize,
}

// SAFETY: a name only points to the bytes of a `&'static str`, which nothing writes.
#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
unsafe impl Sync for Name {}

#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
impl Name {
    const NONE: Name = Name {
        bytes: core::ptr::null(),
        len: 0,
    };

    const fn of(name: &'static str) -> Self {
        if name.is_empty() {
            return Self::NONE;
        }
        Self {
            bytes: name.as_ptr(),
            len: name.len(),
        }
    }

    fn is_none(&self) -> bool {
        self.bytes.is_null()
    }

    #[cfg(test)]
    fn text(&self) -> &'static str {
        if self.is_none() {
            return "";
        }
        // SAFETY: a name that is not none was made from a `&'static str`.
        unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(self.bytes, self.len)) }
    }
}

/// A tag, and the tag its accelerator calls nest in (none for every tag but a precompile's).
#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
pub struct Entry {
    name: Name,
    accelerators: Name,
}

#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
impl Entry {
    const fn of(name: &'static str, accelerators: &'static str) -> Self {
        Self {
            name: Name::of(name),
            accelerators: Name::of(accelerators),
        }
    }

    /// A precompile's: everything it runs but its accelerator calls is its glue, so no scope
    /// opened inside it pauses it, and its CALLS stay its invocations.
    fn is_leaf(&self) -> bool {
        !self.accelerators.is_none()
    }
}

/// Each [`Tag`]'s entry, at its index, so a scope's entry is a constant address, then
/// [`calibrate`]'s two. They sit together because what the bookkeeping costs ZisK depends on the
/// values it computes with: an entry's offset in this table is one of them.
#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
pub static ENTRIES: [Entry; Tag::ALL.len() + 2] = {
    let mut entries = [const { Entry::of("", "") }; Tag::ALL.len() + 2];
    let mut index = 0;
    while index < Tag::ALL.len() {
        entries[index] = Entry::of(Tag::ALL[index].name(), "");
        index += 1;
    }
    entries[CALIBRATION_ENTRY] = Entry::of(CALIBRATION, "");
    entries[INTERVAL_ENTRY] = Entry::of(INTERVAL, "");
    entries
};

#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
const CALIBRATION_ENTRY: usize = Tag::ALL.len();
#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
const INTERVAL_ENTRY: usize = Tag::ALL.len() + 1;

/// Runs 64 empty scopes of the tag [`INTERVAL`] back to back inside the tag [`CALIBRATION`].
/// A scope's own interval carries the end of its entering marker and the start of its exiting
/// one: an `INTERVAL` interval holds nothing else. Each scope nested in another adds the start
/// of its entering marker and the end of its exiting one to the enclosing tag, which resumes
/// after it: `CALIBRATION` holds one own interval and those. The scopes are unrolled, since a
/// loop counter would add its steps to the resumed intervals.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
#[inline(never)]
pub fn calibrate() {
    macro_rules! twice {
        ($($body:tt)*) => {
            $($body)*
            $($body)*
        };
    }
    let _calibration = Scope::enter(&ENTRIES[CALIBRATION_ENTRY]);
    twice! { twice! { twice! { twice! { twice! { twice! {
        {
            let _interval = Scope::enter(&ENTRIES[INTERVAL_ENTRY]);
        }
    } } } } } }
}

/// Opens and closes, once per tag that resumed after a nested scope, a tag named
/// `profile_resumes:<tag>:<count>`, so the `-X` report can tell each tag's own intervals from
/// its resumed ones, which carry different bookkeeping. Runs after the output is written.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
pub fn report_resumes() {
    glue::report_resumes();
}

/// An open scope, closed when dropped.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
pub struct Scope(());

#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
impl Scope {
    #[inline(always)]
    pub fn enter(entry: &'static Entry) -> Self {
        glue::enter(entry);
        Self(())
    }

    #[inline(always)]
    pub fn outside() -> Self {
        glue::enter_outside();
        Self(())
    }
}

#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
impl Drop for Scope {
    #[inline(always)]
    fn drop(&mut self) {
        glue::exit();
    }
}

/// The open scopes and the markers that tell the emulator which tag is open. It runs on the
/// host in tests against a model of the emulator's tag stack.
#[cfg(any(
    test,
    all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling")
))]
mod stack {
    use super::{ENTRIES, Entry, Name, Tag};

    /// What the emulator must be told: each pointer is the address of a name in an entry,
    /// which the emulator reads when the marker runs.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Marker {
        None,
        Start(*const Name),
        End(*const Name),
        /// An end and a start with nothing between them, so no step falls outside both tags.
        Switch {
            end: *const Name,
            start: *const Name,
        },
    }

    /// Scopes deeper than this are not recorded: their cost stays with the deepest recorded
    /// scope, and their markers are never emitted, so the emulator's stack stays balanced.
    pub const DEPTH: usize = 64;

    /// The entries of the open scopes, innermost last; null for a scope of no tag. Every
    /// entry outlives its scope.
    pub struct Stack {
        entries: [*const Entry; DEPTH],
        /// Scopes open, recorded or not.
        len: usize,
        /// Per entry of [`ENTRIES`], the intervals it was opened for when a scope nested in it
        /// closed. `calibrate`'s count too, so that every resume runs the bookkeeping it
        /// prices. Words, since a narrower access costs ZisK several times an aligned 8-byte
        /// one; the last slot catches an entry outside the table, which no resume reaches.
        resumes: [u64; ENTRIES.len() + 1],
    }

    /// The slot of `resumes` that counts `entry`.
    fn resume_slot(entry: *const Entry) -> usize {
        let offset = (entry as usize).wrapping_sub(ENTRIES.as_ptr() as usize);
        (offset / core::mem::size_of::<Entry>()).min(ENTRIES.len())
    }

    /// Writes `profile_resumes:<tag>:<count>` into `out` and returns its length; a name that
    /// does not fit is cut at `out`'s end.
    pub fn resumes_name(out: &mut [u8], tag: &str, count: u64) -> usize {
        let mut digits = [0u8; 20];
        let mut first = digits.len();
        let mut rest = count;
        loop {
            first -= 1;
            digits[first] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        let parts: [&[u8]; 5] = [
            super::RESUMES.as_bytes(),
            b":",
            tag.as_bytes(),
            b":",
            &digits[first..],
        ];
        let mut len = 0;
        for byte in parts.into_iter().flatten() {
            let Some(slot) = out.get_mut(len) else {
                break;
            };
            *slot = *byte;
            len += 1;
        }
        len
    }

    impl Stack {
        pub const fn new() -> Self {
            Self {
                entries: [core::ptr::null(); DEPTH],
                len: 0,
                resumes: [0; ENTRIES.len() + 1],
            }
        }

        /// Each [`Tag`]'s resumed intervals.
        pub fn resumes(&self) -> [u64; Tag::ALL.len()] {
            let mut resumes = [0; Tag::ALL.len()];
            resumes.copy_from_slice(&self.resumes[..Tag::ALL.len()]);
            resumes
        }

        /// The entry open while `len` scopes are; null for none.
        #[inline(always)]
        fn open(&self, len: usize) -> *const Entry {
            len.min(DEPTH)
                .checked_sub(1)
                .and_then(|at| self.entries.get(at))
                .copied()
                .unwrap_or(core::ptr::null())
        }

        #[inline(always)]
        fn transition(from: *const Entry, to: *const Entry) -> Marker {
            if from == to {
                return Marker::None;
            }
            // SAFETY: a non-null entry in the stack outlives its scope (`Stack`).
            let name = |entry: *const Entry| unsafe { entry.as_ref() }.map(|entry| &entry.name);
            match (name(from), name(to)) {
                (Some(end), Some(start)) => Marker::Switch {
                    end: end as *const Name,
                    start: start as *const Name,
                },
                (Some(end), None) => Marker::End(end as *const Name),
                (None, Some(start)) => Marker::Start(start as *const Name),
                (None, None) => Marker::None,
            }
        }

        #[inline(always)]
        pub fn enter(&mut self, entry: *const Entry) -> Marker {
            let len = self.len;
            let open = self.open(len);
            // SAFETY: as in `transition`.
            let entry = if unsafe { open.as_ref() }.is_some_and(Entry::is_leaf) {
                open
            } else {
                entry
            };
            self.len = len.saturating_add(1);
            if let Some(slot) = self.entries.get_mut(len) {
                *slot = entry;
            }
            Self::transition(open, self.open(self.len))
        }

        /// Enters a scope of the tag open before the innermost one.
        #[inline(always)]
        pub fn enter_outside(&mut self) -> Marker {
            self.enter(self.open(self.len.saturating_sub(1)))
        }

        #[inline(always)]
        pub fn exit(&mut self) -> Marker {
            let Some(len) = self.len.checked_sub(1) else {
                return Marker::None;
            };
            let closing = self.open(self.len);
            self.len = len;
            let back = self.open(len);
            if closing != back
                && !back.is_null()
                && let Some(count) = self.resumes.get_mut(resume_slot(back))
            {
                *count = count.saturating_add(1);
            }
            Self::transition(closing, back)
        }

        /// The accelerator tag of the open scope, if it has one.
        pub fn accelerators(&self) -> Option<*const Name> {
            // SAFETY: as in `transition`.
            unsafe { self.open(self.len).as_ref() }
                .map(|entry| &entry.accelerators)
                .filter(|name| !name.is_none())
                .map(|name| name as *const Name)
        }
    }
}

/// The stack of the running guest and `bin/zisk`'s markers.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk", feature = "profiling"))]
mod glue {
    use core::cell::UnsafeCell;

    use super::stack::{self, Marker, Stack};
    use super::{Entry, Name, Tag};

    struct Shared<T>(UnsafeCell<T>);

    // SAFETY: ZisK runs the guest on one thread.
    unsafe impl<T> Sync for Shared<T> {}

    static STACK: Shared<Stack> = Shared(UnsafeCell::new(Stack::new()));

    /// The running precompile's entry. Precompiles never nest, so one entry serves them all.
    static PRECOMPILE: Shared<Entry> = Shared(UnsafeCell::new(Entry::of("", "")));

    /// The name `report_resumes` marks: the bytes it writes, and a name that points to them.
    struct Report {
        name: Name,
        bytes: [u8; 64],
    }

    static REPORT: Shared<Report> = Shared(UnsafeCell::new(Report {
        name: Name::NONE,
        bytes: [0; 64],
    }));

    unsafe extern "C" {
        /// `bin/zisk`'s wrappers of ziskos's report-tag markers, which the emulator aggregates
        /// per tag name in its `-X` report; each reads the name at the address it is given.
        fn guest_zisk_profile_start(name: *const Name);
        fn guest_zisk_profile_end(name: *const Name);
        fn guest_zisk_profile_switch(end: *const Name, start: *const Name);
    }

    #[inline(always)]
    fn emit(marker: Marker) {
        // SAFETY: every name is in a static entry, which no scope has changed since the
        // marker was made.
        unsafe {
            match marker {
                Marker::None => {}
                Marker::Start(name) => guest_zisk_profile_start(name),
                Marker::End(name) => guest_zisk_profile_end(name),
                Marker::Switch { end, start } => guest_zisk_profile_switch(end, start),
            }
        }
    }

    // Out of line, these three: every site then runs the one copy of the bookkeeping that
    // `calibrate` prices, where an inlined copy took a different shape at each site and cost
    // up to a third more than calibrate's.
    #[inline(never)]
    pub(super) fn enter(entry: *const Entry) {
        // SAFETY: one thread, and no reference into `STACK` outlives a call.
        emit(unsafe { (*STACK.0.get()).enter(entry) });
    }

    pub(super) fn enter_precompile(name: &'static str, accelerators: &'static str) {
        // SAFETY: as in `enter`; no precompile is open, so no scope holds `PRECOMPILE`.
        unsafe { *PRECOMPILE.0.get() = Entry::of(name, accelerators) };
        enter(PRECOMPILE.0.get());
    }

    #[inline(never)]
    pub(super) fn enter_outside() {
        // SAFETY: as in `enter`.
        emit(unsafe { (*STACK.0.get()).enter_outside() });
    }

    #[inline(never)]
    pub(super) fn exit() {
        // SAFETY: as in `enter`.
        emit(unsafe { (*STACK.0.get()).exit() });
    }

    pub(super) fn report_resumes() {
        // SAFETY: one thread; the copy leaves no reference into `STACK`.
        let resumes = unsafe { (*STACK.0.get()).resumes() };
        for (tag, count) in Tag::ALL.iter().zip(resumes) {
            if count == 0 {
                continue;
            }
            // SAFETY: one thread, and the markers below only read the report.
            let report = unsafe { &mut *REPORT.0.get() };
            let len = stack::resumes_name(&mut report.bytes, tag.name(), count);
            report.name = Name {
                bytes: report.bytes.as_ptr(),
                len,
            };
            // SAFETY: the name is in a static and stays put across both markers.
            unsafe {
                guest_zisk_profile_start(&report.name);
                guest_zisk_profile_end(&report.name);
            }
        }
    }

    pub(super) fn accelerator<T>(run: impl FnOnce() -> T) -> T {
        // SAFETY: as in `enter`; an accelerator call opens no scope, so the name stays put.
        let Some(name) = (unsafe { (*STACK.0.get()).accelerators() }) else {
            return run();
        };
        // SAFETY: `name` is in a static entry.
        unsafe { guest_zisk_profile_start(name) };
        let result = run();
        // SAFETY: as above.
        unsafe { guest_zisk_profile_end(name) };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::stack::{DEPTH, Marker, Stack, resumes_name};
    use super::*;
    use std::collections::BTreeMap;

    /// The emulator's side of the markers: its stack of open tags, where an end must close the
    /// innermost tag, the cost each tag counted while it was open, nested or not, and how often
    /// each was started (the report's CALLS).
    #[derive(Default)]
    struct Emulator {
        open: Vec<String>,
        cost: BTreeMap<String, u64>,
        starts: BTreeMap<String, u64>,
        untagged: u64,
    }

    fn read(name: *const Name) -> String {
        // SAFETY: a marker's name is in a static entry.
        unsafe { (*name).text() }.to_string()
    }

    impl Emulator {
        fn apply(&mut self, marker: Marker) {
            match marker {
                Marker::None => {}
                Marker::Start(name) => self.start(read(name)),
                Marker::End(name) => assert_eq!(self.open.pop(), Some(read(name))),
                Marker::Switch { end, start } => {
                    assert_eq!(self.open.pop(), Some(read(end)));
                    self.start(read(start));
                }
            }
        }

        fn start(&mut self, tag: String) {
            *self.starts.entry(tag.clone()).or_default() += 1;
            self.open.push(tag);
        }

        fn spend(&mut self, cost: u64) {
            if self.open.is_empty() {
                self.untagged += cost;
            }
            for tag in &self.open {
                *self.cost.entry(tag.clone()).or_default() += cost;
            }
        }

        fn cost(&self, tag: &str) -> u64 {
            self.cost.get(tag).copied().unwrap_or(0)
        }
    }

    fn tag(tag: Tag) -> *const Entry {
        &ENTRIES[tag as usize]
    }

    #[test]
    fn each_tag_has_its_entry_at_its_index() {
        for (index, tag) in Tag::ALL.iter().enumerate() {
            assert_eq!(*tag as usize, index);
            assert_eq!(ENTRIES[index].name.text(), tag.name());
            assert!(ENTRIES[index].accelerators.is_none());
        }
        assert_eq!(ENTRIES[CALIBRATION_ENTRY].name.text(), CALIBRATION);
        assert_eq!(ENTRIES[INTERVAL_ENTRY].name.text(), INTERVAL);
        assert_eq!(ENTRIES.len(), INTERVAL_ENTRY + 1);
    }

    #[test]
    fn a_scope_pauses_the_tag_it_opens_in() {
        let (mut stack, mut emulator) = (Stack::new(), Emulator::default());
        emulator.spend(1);
        emulator.apply(stack.enter(tag(Tag::Interpreter)));
        emulator.spend(10);
        emulator.apply(stack.enter(tag(Tag::State)));
        emulator.spend(100);
        emulator.apply(stack.enter(tag(Tag::WitnessReads)));
        emulator.spend(1000);
        emulator.apply(stack.exit());
        emulator.spend(100);
        emulator.apply(stack.exit());
        emulator.spend(10);
        emulator.apply(stack.exit());
        emulator.spend(1);
        assert_eq!(emulator.cost("interpreter"), 20);
        assert_eq!(emulator.cost("state"), 200);
        assert_eq!(emulator.cost("witness_reads"), 1000);
        assert_eq!(emulator.untagged, 2);
        assert!(emulator.open.is_empty());
    }

    #[test]
    fn a_scope_of_the_open_tag_marks_nothing() {
        let mut stack = Stack::new();
        assert!(matches!(stack.enter(tag(Tag::State)), Marker::Start(_)));
        assert_eq!(stack.enter(tag(Tag::State)), Marker::None);
        assert_eq!(stack.exit(), Marker::None);
        assert!(matches!(stack.exit(), Marker::End(_)));
        assert_eq!(stack.exit(), Marker::None);
    }

    #[test]
    fn work_outside_a_scope_counts_for_its_caller_or_for_no_tag() {
        let (mut stack, mut emulator) = (Stack::new(), Emulator::default());
        emulator.apply(stack.enter(tag(Tag::KeccakOpcode)));
        emulator.apply(stack.enter(tag(Tag::KeccakMemo)));
        emulator.spend(3);
        emulator.apply(stack.enter_outside());
        emulator.spend(50);
        emulator.apply(stack.exit());
        emulator.spend(4);
        emulator.apply(stack.exit());
        emulator.apply(stack.exit());
        assert_eq!(emulator.cost("keccak_opcode"), 50);
        assert_eq!(emulator.cost("keccak_memo"), 7);

        emulator.apply(stack.enter(tag(Tag::KeccakMemo)));
        emulator.apply(stack.enter_outside());
        emulator.spend(60);
        emulator.apply(stack.exit());
        emulator.apply(stack.exit());
        assert_eq!(emulator.untagged, 60);
        assert_eq!(emulator.cost("keccak_memo"), 7);
        assert!(emulator.open.is_empty());
    }

    #[test]
    fn a_precompile_is_a_leaf_its_accelerator_calls_nest_in() {
        static ECRECOVER: Entry = Entry::of("precompile_ecrecover", "precompile_ecrecover_zkvm");
        let (mut stack, mut emulator) = (Stack::new(), Emulator::default());
        let accelerate =
            |stack: &Stack, emulator: &mut Emulator, cost: u64| match stack.accelerators() {
                Some(name) => {
                    emulator.apply(Marker::Start(name));
                    emulator.spend(cost);
                    emulator.apply(Marker::End(name));
                }
                None => emulator.spend(cost),
            };
        emulator.apply(stack.enter(tag(Tag::TransactionDecode)));
        accelerate(&stack, &mut emulator, 1000);
        emulator.apply(stack.enter(tag(Tag::Interpreter)));
        emulator.apply(stack.enter(&ECRECOVER));
        emulator.spend(5);
        accelerate(&stack, &mut emulator, 700);
        // The public key's hash, a memo miss: the memo's lookup is the precompile's glue, and
        // the hashing it hands back is the precompile's accelerator call.
        emulator.apply(stack.enter(tag(Tag::KeccakMemo)));
        emulator.spend(2);
        emulator.apply(stack.enter_outside());
        accelerate(&stack, &mut emulator, 40);
        emulator.apply(stack.exit());
        emulator.spend(3);
        emulator.apply(stack.exit());
        emulator.apply(stack.exit());
        emulator.spend(9);
        emulator.apply(stack.exit());
        emulator.apply(stack.exit());
        assert_eq!(emulator.cost("transaction_decode"), 1000);
        assert_eq!(emulator.cost("precompile_ecrecover"), 750);
        assert_eq!(emulator.cost("precompile_ecrecover_zkvm"), 740);
        assert_eq!(emulator.cost("keccak_memo"), 0);
        assert_eq!(emulator.cost("interpreter"), 9);
        assert_eq!(emulator.starts["precompile_ecrecover"], 1);
        assert_eq!(emulator.starts["precompile_ecrecover_zkvm"], 2);
        assert_eq!(emulator.starts["interpreter"], 2);
        assert!(emulator.open.is_empty());
        let resumes = stack.resumes();
        assert_eq!(resumes[Tag::Interpreter as usize], 1);
        assert_eq!(resumes[Tag::TransactionDecode as usize], 1);
        assert_eq!(resumes[Tag::KeccakMemo as usize], 0);
    }

    #[test]
    fn resumes_count_the_intervals_a_tag_gets_back_from_a_nested_scope() {
        let (mut stack, mut emulator) = (Stack::new(), Emulator::default());
        emulator.apply(stack.enter(tag(Tag::Interpreter)));
        for _ in 0..3 {
            emulator.apply(stack.enter(tag(Tag::State)));
            emulator.apply(stack.enter(tag(Tag::WitnessReads)));
            emulator.apply(stack.exit());
            // A scope of the open tag is no interval of its own, and none to resume.
            emulator.apply(stack.enter(tag(Tag::State)));
            emulator.apply(stack.exit());
            emulator.apply(stack.exit());
        }
        // Work handed back to the caller is an interval of the caller's, which the memo resumes
        // after.
        emulator.apply(stack.enter(tag(Tag::KeccakMemo)));
        emulator.apply(stack.enter_outside());
        emulator.apply(stack.exit());
        emulator.apply(stack.exit());
        emulator.apply(stack.exit());
        let resumes = stack.resumes();
        assert_eq!(resumes[Tag::Interpreter as usize], 4);
        assert_eq!(resumes[Tag::State as usize], 3);
        assert_eq!(resumes[Tag::KeccakMemo as usize], 1);
        assert_eq!(resumes[Tag::WitnessReads as usize], 0);
        // Every start is an own interval or a resume.
        let own = |name: &str, index: usize| emulator.starts[name] - resumes[index];
        assert_eq!(own("interpreter", Tag::Interpreter as usize), 2);
        assert_eq!(own("state", Tag::State as usize), 3);
        assert_eq!(own("keccak_memo", Tag::KeccakMemo as usize), 1);
        assert_eq!(own("witness_reads", Tag::WitnessReads as usize), 3);
    }

    #[test]
    fn a_resume_count_is_named_after_its_tag() {
        let mut out = [0u8; 64];
        let len = resumes_name(&mut out, "state", 96_471);
        assert_eq!(&out[..len], b"profile_resumes:state:96471");
        let len = resumes_name(&mut out, "u256", 0);
        assert_eq!(&out[..len], b"profile_resumes:u256:0");
        let len = resumes_name(&mut out, "transaction_admission", u64::MAX);
        assert_eq!(
            &out[..len],
            b"profile_resumes:transaction_admission:18446744073709551615"
        );
        let mut short = [0u8; 8];
        assert_eq!(resumes_name(&mut short, "state", 1), 8);
        assert_eq!(&short, b"profile_");
    }

    #[test]
    fn scopes_past_the_depth_stay_with_the_deepest_recorded_one() {
        static NAMES: [Entry; 4] = [
            Entry::of("a", ""),
            Entry::of("b", ""),
            Entry::of("c", ""),
            Entry::of("d", ""),
        ];
        let (mut stack, mut emulator) = (Stack::new(), Emulator::default());
        for depth in 0..DEPTH + 10 {
            emulator.apply(stack.enter(&NAMES[depth % NAMES.len()]));
            emulator.spend(1);
        }
        emulator.apply(stack.enter_outside());
        emulator.spend(1);
        for _ in 0..DEPTH + 11 {
            emulator.apply(stack.exit());
        }
        assert!(emulator.open.is_empty());
        assert_eq!(emulator.untagged, 0);
        let deepest = NAMES[(DEPTH - 1) % NAMES.len()].name.text();
        assert_eq!(emulator.cost(deepest), (DEPTH / NAMES.len()) as u64 + 11);
        assert_eq!(stack.exit(), Marker::None);
    }

    #[test]
    fn tag_names_are_distinct() {
        let mut names: Vec<&str> = Tag::ALL.iter().map(|tag| tag.name()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), Tag::ALL.len());
    }

    #[test]
    fn off_zisk_a_precompile_tag_only_runs_its_closure() {
        assert_eq!(precompile("outer", "inner", || 7), 7);
    }
}
