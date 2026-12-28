use crate::H256;
use ethereum_types::U256;
use ethrex_crypto::keccak::keccak_hash;
use hex::FromHexError;

pub const ZERO_U256: U256 = U256([0, 0, 0, 0]);

/// Converts a big endian slice to a u256, faster than `u256::from_big_endian`.
pub fn u256_from_big_endian(slice: &[u8]) -> U256 {
    let mut padded = [0u8; 32];
    padded[32 - slice.len()..32].copy_from_slice(slice);

    let mut ret = [0; 4];

    let mut u64_bytes = [0u8; 8];
    for i in 0..4 {
        u64_bytes.copy_from_slice(&padded[8 * i..(8 * i + 8)]);
        ret[4 - i - 1] = u64::from_be_bytes(u64_bytes);
    }

    U256(ret)
}

/// Converts a constant big endian slice to a u256, faster than `u256::from_big_endian` and `u256_from_big_endian`.
///
/// Note: N should not exceed 32.
#[inline(always)]
pub fn u256_from_big_endian_const<const N: usize>(slice: [u8; N]) -> U256 {
    const { assert!(N <= 32, "N must be less or equal to 32") };

    if N == 32 {
        let mut ret = [0u64; 4];
        let mut u64_bytes = [0u8; 8];
        for i in 0..4 {
            u64_bytes.copy_from_slice(&slice[8 * i..(8 * i + 8)]);
            ret[3 - i] = u64::from_be_bytes(u64_bytes);
        }
        return U256(ret);
    }

    let mut padded = [0u8; 32];
    padded[32 - N..32].copy_from_slice(&slice);

    let mut ret = [0u64; 4];

    let mut u64_bytes = [0u8; 8];
    for i in 0..4 {
        u64_bytes.copy_from_slice(&padded[8 * i..(8 * i + 8)]);
        ret[4 - i - 1] = u64::from_be_bytes(u64_bytes);
    }

    U256(ret)
}

/// Converts a U256 to a big endian slice.
#[inline(always)]
pub fn u256_to_big_endian(value: U256) -> [u8; 32] {
    let mut bytes = [0u8; 32];

    for i in 0..4 {
        let u64_be = value.0[4 - i - 1].to_be_bytes();
        bytes[8 * i..(8 * i + 8)].copy_from_slice(&u64_be);
    }

    bytes
}

#[inline(always)]
pub fn u256_to_h256(value: U256) -> H256 {
    H256(u256_to_big_endian(value))
}

pub fn decode_hex(hex: &str) -> Result<Vec<u8>, FromHexError> {
    let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
    hex::decode(trimmed)
}

pub fn keccak(data: impl AsRef<[u8]>) -> H256 {
    H256(keccak_hash(data))
}

// Allocation-free operations on arrays.
///
/// Truncates an array of size N to size M.
/// Fails compilation if N < M.
pub fn truncate_array<const N: usize, const M: usize>(data: [u8; N]) -> [u8; M] {
    const { assert!(M <= N) };
    let mut res = [0u8; M];
    res.copy_from_slice(&data[..M]);
    res
}

/// Parses a Linux sysfs/procfs cpulist (e.g. `"0-11\n"` or `"0,2,4-7"`) into sorted,
/// non-overlapping inclusive CPU ranges.
#[cfg(any(target_os = "linux", test))]
fn parse_linux_cpulist_ranges(raw: &str) -> Option<Vec<(usize, usize)>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        let (start, end) = if let Some((s, e)) = part.split_once('-') {
            let start: usize = s.parse().ok()?;
            let end: usize = e.parse().ok()?;
            if end < start {
                return None;
            }
            (start, end)
        } else {
            let cpu: usize = part.parse().ok()?;
            (cpu, cpu)
        };
        ranges.push((start, end));
    }
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some((_, last_end)) = merged.last_mut()
            && start <= last_end.saturating_add(1)
        {
            *last_end = (*last_end).max(end);
        } else {
            merged.push((start, end));
        }
    }
    Some(merged)
}

/// Counts the number of CPUs present in a parsed Linux cpulist.
#[cfg(any(target_os = "linux", test))]
fn parse_linux_cpulist(raw: &str) -> Option<usize> {
    let ranges = parse_linux_cpulist_ranges(raw)?;
    let mut total = 0usize;
    for (start, end) in ranges {
        let span = end.checked_sub(start)?.checked_add(1)?;
        total = total.checked_add(span)?;
    }
    (total > 0).then_some(total)
}

/// Counts CPUs present in both `a` and `b` (sorted, non-overlapping inclusive ranges).
#[cfg(any(target_os = "linux", test))]
fn count_cpulist_intersection(a: &[(usize, usize)], b: &[(usize, usize)]) -> usize {
    let (mut i, mut j, mut total) = (0, 0, 0usize);
    while i < a.len() && j < b.len() {
        let (a_start, a_end) = a[i];
        let (b_start, b_end) = b[j];
        let start = a_start.max(b_start);
        let end = a_end.min(b_end);
        if start <= end {
            total = total.saturating_add(end - start + 1);
        }
        if a_end <= b_end {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

/// Extracts `Cpus_allowed_list` from Linux `/proc/self/status`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_cpus_allowed_list(status: &str) -> Option<&str> {
    status.lines().find_map(|line| {
        line.strip_prefix("Cpus_allowed_list:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

/// Returns whether `cpu` falls inside any sorted inclusive `(start, end)` range.
#[cfg(any(target_os = "linux", test))]
fn cpulist_contains(ranges: &[(usize, usize)], cpu: usize) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| cpu >= start && cpu <= end)
}

/// Resolves whether a thread's current CPU mask should be narrowed to the host's P-cores.
///
/// Returns `Some(narrowed)` only when the current mask contains BOTH at least one P-core AND at
/// least one non-P-core; returns `None` when the thread is already restricted to P-cores or
/// pinned exclusively to E-cores.
#[cfg(any(target_os = "linux", test))]
fn select_p_core_cpus(current: &[usize], p_ranges: &[(usize, usize)]) -> Option<Vec<usize>> {
    let mut narrowed = Vec::new();
    let mut has_non_p = false;
    for &cpu in current {
        if cpulist_contains(p_ranges, cpu) {
            narrowed.push(cpu);
        } else {
            has_non_p = true;
        }
    }
    if narrowed.is_empty() || !has_non_p {
        None
    } else {
        Some(narrowed)
    }
}

/// Cached Intel hybrid P-core CPU ranges on Linux (`/sys/devices/cpu_core/cpus` when
/// `/sys/devices/cpu_atom/cpus` also exists). `None` on non-hybrid hosts or if any CPU ID
/// exceeds `libc::CPU_SETSIZE`.
#[cfg(target_os = "linux")]
fn hybrid_p_core_ranges() -> Option<&'static [(usize, usize)]> {
    static P_CORE_RANGES: std::sync::OnceLock<Option<Vec<(usize, usize)>>> =
        std::sync::OnceLock::new();
    P_CORE_RANGES
        .get_or_init(|| {
            if !std::path::Path::new("/sys/devices/cpu_atom/cpus").exists() {
                return None;
            }
            let raw = std::fs::read_to_string("/sys/devices/cpu_core/cpus").ok()?;
            let ranges = parse_linux_cpulist_ranges(&raw)?;
            let max_cpu = ranges.last().map(|&(_, end)| end)?;
            if max_cpu >= libc::CPU_SETSIZE as usize {
                return None;
            }
            Some(ranges)
        })
        .as_deref()
}

/// Minimum allowed fast physical cores for single-CPU warmer isolation (`3` physical cores,
/// e.g. 6-thread hosts): keeps warmer threads off Core 0's logical CPU while leaving all CPUs
/// open for concurrent merkleization so 3-core hosts do not starve merkle overlap.
#[cfg(any(target_os = "linux", test))]
const MIN_PHYSICAL_CORES_FOR_WARMER_ISOLATION: usize = 3;

/// Minimum allowed fast physical cores for full physical-core + SMT sibling isolation (`>= 4`
/// physical cores, leaving `>= 75%` of physical cores for concurrent warming and merkleization).
#[cfg(any(target_os = "linux", test))]
const MIN_PHYSICAL_CORES_FOR_FULL_ISOLATION: usize = 4;

/// Number of `u64` words needed to represent a Linux `libc::CPU_SETSIZE` (1024-bit) CPU mask.
#[cfg(any(target_os = "linux", test))]
const CPU_MASK_WORDS: usize = 1024usize.div_ceil(64);

/// Parses `ETHREX_DISABLE_CPU_AFFINITY`: returns `true` for `"1"`, `"true"`, or `"yes"`
/// (case-insensitive, trimmed), letting deployments under hard-deny (`KILL_PROCESS`/`KILL_THREAD`)
/// seccomp profiles skip all `sched_setaffinity` syscalls cleanly.
#[cfg(any(target_os = "linux", test))]
fn parse_disable_cpu_affinity(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Cached process-wide check for `ETHREX_DISABLE_CPU_AFFINITY`.
#[cfg(target_os = "linux")]
fn cpu_affinity_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        parse_disable_cpu_affinity(std::env::var("ETHREX_DISABLE_CPU_AFFINITY").ok().as_deref())
    })
}

#[cfg(target_os = "linux")]
type CpuSetBytes = [u8; std::mem::size_of::<libc::cpu_set_t>()];

#[cfg(target_os = "linux")]
fn current_thread_affinity_with_bytes() -> Option<(libc::cpu_set_t, CpuSetBytes)> {
    // SAFETY: `cpu_set_t` is a plain bitmask POD struct of `c_ulong` words with no
    // uninitialized padding once zero-initialized via `std::mem::zeroed()` and populated by
    // `sched_getaffinity(0, ...)`.
    #[allow(unsafe_code)]
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) == 0 {
            let bytes: CpuSetBytes = std::mem::transmute_copy(&set);
            Some((set, bytes))
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn current_thread_affinity() -> Option<libc::cpu_set_t> {
    current_thread_affinity_with_bytes().map(|(set, _)| set)
}

#[cfg(target_os = "linux")]
fn set_thread_affinity(set: &libc::cpu_set_t) -> bool {
    // SAFETY: `set` is a valid non-empty `cpu_set_t` targeting the calling thread (`pid = 0`).
    #[allow(unsafe_code)]
    unsafe {
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), set) == 0
    }
}

#[cfg(target_os = "linux")]
fn affinity_cpus(set: &libc::cpu_set_t) -> Vec<usize> {
    // SAFETY: `CPU_ISSET` reads `set` with `cpu < libc::CPU_SETSIZE as usize`.
    #[allow(unsafe_code)]
    unsafe {
        let mut cpus = Vec::new();
        for cpu in 0..(libc::CPU_SETSIZE as usize) {
            if libc::CPU_ISSET(cpu, set) {
                cpus.push(cpu);
            }
        }
        cpus
    }
}

#[cfg(target_os = "linux")]
fn build_cpu_set_with_bytes(cpus: &[usize]) -> (libc::cpu_set_t, CpuSetBytes) {
    // SAFETY: `CPU_ZERO` and `CPU_SET` operate on a stack-local `cpu_set_t` with bounds-checked
    // `cpu < libc::CPU_SETSIZE as usize`, and `cpu_set_t` is a zero-initialized POD bitmask with
    // no uninitialized padding bytes.
    #[allow(unsafe_code)]
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &cpu in cpus {
            if cpu < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(cpu, &mut set);
            }
        }
        let bytes: CpuSetBytes = std::mem::transmute_copy(&set);
        (set, bytes)
    }
}

#[cfg(target_os = "linux")]
fn build_cpu_set(cpus: &[usize]) -> libc::cpu_set_t {
    build_cpu_set_with_bytes(cpus).0
}

/// Reads SMT sibling CPU IDs for a single Linux CPU from sysfs topology.
#[cfg(target_os = "linux")]
fn read_cpu_smt_siblings(cpu: usize) -> Option<Vec<usize>> {
    if cpu >= libc::CPU_SETSIZE as usize {
        return None;
    }
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    let raw = std::fs::read_to_string(&path).ok()?;
    let ranges = parse_linux_cpulist_ranges(&raw)?;
    let mut sibs = Vec::new();
    for (s, e) in ranges {
        if e >= libc::CPU_SETSIZE as usize {
            return None;
        }
        for id in s..=e {
            sibs.push(id);
        }
    }
    if sibs.is_empty() || !sibs.contains(&cpu) {
        return None;
    }
    Some(sibs)
}

/// Lazily caches SMT sibling lists ONLY for queried CPUs (avoiding reading unrelated CPUs outside
/// the caller's cpuset and never permanently poisoning the cache on a transient hotplug miss).
#[cfg(target_os = "linux")]
fn cached_smt_siblings_for_cpus(cpus: &[usize]) -> Option<Vec<Option<Vec<usize>>>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<Option<Vec<usize>>>>> =
        std::sync::OnceLock::new();
    let max_cpu = cpus.iter().copied().max()?;
    if max_cpu >= libc::CPU_SETSIZE as usize {
        return None;
    }
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() <= max_cpu {
        guard.resize(max_cpu + 1, None);
    }
    let mut result = vec![None; max_cpu + 1];
    for &cpu in cpus {
        let sibs = match &guard[cpu] {
            Some(existing) => existing.clone(),
            None => {
                let fresh = read_cpu_smt_siblings(cpu)?;
                guard[cpu] = Some(fresh.clone());
                fresh
            }
        };
        result[cpu] = Some(sibs);
    }
    Some(result)
}

/// Core-0 isolation plan selected from the calling thread's allowed CPUs and Linux physical-core
/// topology.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct Core0IsolationPlan {
    /// Dedicated logical CPU to pin `block_executor` onto during sequential execution.
    core0_cpu: usize,
    /// CPUs excluded from warming/rayon/read-ahead/receipts workers during sequential execution.
    warmer_excluded: Vec<usize>,
    /// CPUs excluded from pre-drain merkle workers during sequential execution (`core0_cpu` on
    /// 3-physical-core hosts so `merkle-coord` cannot preempt Core 0 on `futex` wakeups while
    /// leaving all remaining logical CPUs available; full physical-core sibling group on
    /// `>= 4`-physical-core hosts).
    merkle_excluded: Vec<usize>,
}

/// Given the calling thread's allowed CPUs, optional hybrid P-core ranges, and host SMT sibling
/// map, computes a [`Core0IsolationPlan`].
///
/// Selects the highest-numbered allowed fast physical core (avoiding Linux CPU 0 IRQ housekeeping):
/// - `>= 4` allowed fast physical cores: reserves the full physical core (including SMT siblings)
///   from both warming and pre-drain merkle workers.
/// - `3` allowed fast physical cores: reserves only Core 0's single logical CPU from warming
///   and pre-drain merkle workers while leaving all remaining logical CPUs available.
/// - `< 3` allowed fast physical cores (or missing topology): returns `None`.
#[cfg(any(target_os = "linux", test))]
fn select_core0_isolation_plan(
    allowed_cpus: &[usize],
    p_ranges: Option<&[(usize, usize)]>,
    siblings_map: &[Option<Vec<usize>>],
) -> Option<Core0IsolationPlan> {
    if allowed_cpus.is_empty() {
        return None;
    }
    let mut sorted_allowed = allowed_cpus.to_vec();
    sorted_allowed.sort_unstable();
    sorted_allowed.dedup();
    if *sorted_allowed.last()? >= CPU_MASK_WORDS * 64 {
        return None;
    }

    let fast_cpus: Vec<usize> = match p_ranges.and_then(|r| select_p_core_cpus(&sorted_allowed, r))
    {
        Some(p_only) => p_only,
        None => sorted_allowed.clone(),
    };
    if fast_cpus.is_empty() {
        return None;
    }

    let mut visited = [0u64; CPU_MASK_WORDS];
    let mut phys_core_count = 0usize;
    let mut last_core_primary = None;
    for &cpu in &fast_cpus {
        let word = cpu / 64;
        let bit = 1u64 << (cpu % 64);
        if (visited[word] & bit) != 0 {
            continue;
        }
        let sibs = siblings_map.get(cpu)?.as_ref()?;
        let mut group_min = usize::MAX;
        for &s in sibs {
            if fast_cpus.binary_search(&s).is_ok() {
                visited[s / 64] |= 1u64 << (s % 64);
                group_min = group_min.min(s);
            }
        }
        if group_min == usize::MAX {
            return None;
        }
        phys_core_count += 1;
        last_core_primary = Some(group_min);
    }

    if phys_core_count < MIN_PHYSICAL_CORES_FOR_WARMER_ISOLATION {
        return None;
    }

    let core0_cpu = last_core_primary?;

    if phys_core_count < MIN_PHYSICAL_CORES_FOR_FULL_ISOLATION {
        if sorted_allowed.len() <= 1 {
            return None;
        }
        return Some(Core0IsolationPlan {
            core0_cpu,
            warmer_excluded: vec![core0_cpu],
            merkle_excluded: vec![core0_cpu],
        });
    }

    // Also exclude any SMT siblings of `core0_cpu` present in `sorted_allowed` (even if non-P).
    let full_siblings = siblings_map.get(core0_cpu)?.as_ref()?;
    let mut excluded: Vec<usize> = full_siblings
        .iter()
        .copied()
        .filter(|s| sorted_allowed.binary_search(s).is_ok())
        .collect();
    excluded.sort_unstable();
    excluded.dedup();
    if excluded.is_empty() || excluded.len() >= sorted_allowed.len() {
        return None;
    }
    Some(Core0IsolationPlan {
        core0_cpu,
        warmer_excluded: excluded.clone(),
        merkle_excluded: excluded,
    })
}

#[cfg(target_os = "linux")]
struct Core0IsolationGlobal {
    /// Exclusive single-owner lease so concurrent sequential pipelines (e.g. `ethrex l2 --dev`)
    /// never pin two executors onto the same logical CPU or double-shrink worker pools.
    active: bool,
    /// Number of active [`HybridPCorePinGuard::enter`] fallback pins. While non-zero, new
    /// [`Core0IsolationSession`] leases are deferred so a core reserved by a new session cannot
    /// overlap a running hybrid P-core fallback executor.
    hybrid_fallback_pins: usize,
    warmer_bits: [u64; CPU_MASK_WORDS],
    merkle_bits: [u64; CPU_MASK_WORDS],
    next_gen: u64,
}

#[cfg(target_os = "linux")]
impl Core0IsolationGlobal {
    fn new() -> Self {
        Self {
            active: false,
            hybrid_fallback_pins: 0,
            warmer_bits: [0u64; CPU_MASK_WORDS],
            merkle_bits: [0u64; CPU_MASK_WORDS],
            next_gen: 1,
        }
    }

    fn set_bits(dst: &mut [u64; CPU_MASK_WORDS], cpus: &[usize]) {
        dst.fill(0);
        for &cpu in cpus {
            if cpu < CPU_MASK_WORDS * 64 {
                dst[cpu / 64] |= 1u64 << (cpu % 64);
            }
        }
    }
}

/// Keeps this process's threads whose name starts with `prefix` off the physical core that
/// [`Core0IsolationSession`] reserves for the block executor, and returns how many it moved.
///
/// The threads this crate starts step aside for the time of a block ([`WorkerCore0YieldGuard`]).
/// Threads that a dependency starts cannot, and the scheduler favors the executor's SMT sibling
/// for them because everything else leaves it idle. They lose one physical core for good. Best
/// effort: hosts without a reserved core and refused system calls change nothing.
pub fn keep_threads_off_executor_core(prefix: &str) -> usize {
    #[cfg(target_os = "linux")]
    {
        if cpu_affinity_disabled() {
            return 0;
        }
        let Some(allowed) = THREAD_BASELINE_AFFINITY
            .get()
            .or_else(current_thread_affinity)
            .map(|set| affinity_cpus(&set))
        else {
            return 0;
        };
        let Some(plan) = cached_smt_siblings_for_cpus(&allowed).and_then(|siblings| {
            select_core0_isolation_plan(&allowed, hybrid_p_core_ranges(), &siblings)
        }) else {
            return 0;
        };
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        let mut moved = 0;
        for task in tasks.flatten() {
            let Some(tid) = task.file_name().to_str().and_then(|t| t.parse().ok()) else {
                continue;
            };
            let named = std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.starts_with(prefix));
            if named && exclude_cpus_from_thread(tid, &plan.merkle_excluded) {
                moved += 1;
            }
        }
        moved
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = prefix;
        0
    }
}

/// Removes `excluded` from the CPUs thread `tid` may use. Returns whether that changed anything;
/// a thread allowed on no other CPU is left alone.
#[cfg(target_os = "linux")]
fn exclude_cpus_from_thread(tid: libc::pid_t, excluded: &[usize]) -> bool {
    const SIZE: usize = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: `cpu_set_t` is a plain bitmask, valid when zeroed, and `set` is `SIZE` bytes long.
    #[allow(unsafe_code)]
    let set = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        (libc::sched_getaffinity(tid, SIZE, &mut set) == 0).then_some(set)
    };
    let Some(before) = set.map(|set| affinity_cpus(&set)) else {
        return false;
    };
    let after: Vec<usize> = before
        .iter()
        .copied()
        .filter(|cpu| !excluded.contains(cpu))
        .collect();
    if after.is_empty() || after.len() == before.len() {
        return false;
    }
    let set = build_cpu_set(&after);
    // SAFETY: `set` is an initialized, non-empty `cpu_set_t` of `SIZE` bytes.
    #[allow(unsafe_code)]
    unsafe {
        libc::sched_setaffinity(tid, SIZE, &set) == 0
    }
}

/// Fast-path atomic generation (`0` when no sequential Core-0 isolation is active).
#[cfg(target_os = "linux")]
static CORE0_ISOLATION_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(target_os = "linux")]
fn core0_isolation_global() -> &'static std::sync::Mutex<Core0IsolationGlobal> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<Core0IsolationGlobal>> =
        std::sync::OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new(Core0IsolationGlobal::new()))
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct CachedCore0PlanData {
    core0_cpu: usize,
    single_cpu_set: libc::cpu_set_t,
    warmer_bits: [u64; CPU_MASK_WORDS],
    merkle_bits: [u64; CPU_MASK_WORDS],
}

#[cfg(target_os = "linux")]
struct CachedCore0Plan {
    affinity_bytes: CpuSetBytes,
    plan: Option<CachedCore0PlanData>,
}

#[cfg(target_os = "linux")]
thread_local! {
    /// Original un-narrowed affinity mask of this OS thread while narrowed by
    /// [`WorkerCore0YieldGuard`] or [`HybridPCorePinGuard`]. Preserved across failed restore
    /// attempts so persistent worker threads never adopt a narrowed mask as their baseline,
    /// propagated to scoped child threads via [`pending_thread_baseline_affinity`] /
    /// [`seed_inherited_baseline_affinity`], and temporarily restored by
    /// [`try_with_unpinned_thread_affinity`] before spawning lazy persistent thread pools.
    static THREAD_BASELINE_AFFINITY: std::cell::Cell<Option<libc::cpu_set_t>> =
        const { std::cell::Cell::new(None) };

    /// Thread-local cache of `(Core0IsolationPlan, single_cpu_set_t)` keyed by exact raw
    /// `cpu_set_t` byte-equality so steady-state `block_executor` iterations skip repeated
    /// 1024-bit scans, `Vec` allocations, and SMT sibling mutex+clone lookups.
    static TLS_CORE0_ISOLATION_PLAN: std::cell::RefCell<Option<CachedCore0Plan>> =
        const { std::cell::RefCell::new(None) };

    #[cfg(test)]
    static TLS_CORE0_PLAN_COMPUTE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "linux")]
fn resolve_cached_core0_plan(
    saved: &libc::cpu_set_t,
    affinity_bytes: CpuSetBytes,
) -> Option<CachedCore0PlanData> {
    if let Some(cached) = TLS_CORE0_ISOLATION_PLAN.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|entry| entry.affinity_bytes == affinity_bytes)
            .map(|entry| entry.plan)
    }) {
        return cached;
    }
    #[cfg(test)]
    TLS_CORE0_PLAN_COMPUTE_COUNT.with(|c| c.set(c.get().saturating_add(1)));
    let allowed = affinity_cpus(saved);
    // Do not cache `None` when sysfs topology read fails transiently (e.g. CPU hotplug).
    let siblings = cached_smt_siblings_for_cpus(&allowed)?;
    let plan =
        select_core0_isolation_plan(&allowed, hybrid_p_core_ranges(), &siblings).map(|plan| {
            let mut warmer_bits = [0u64; CPU_MASK_WORDS];
            let mut merkle_bits = [0u64; CPU_MASK_WORDS];
            Core0IsolationGlobal::set_bits(&mut warmer_bits, &plan.warmer_excluded);
            Core0IsolationGlobal::set_bits(&mut merkle_bits, &plan.merkle_excluded);
            CachedCore0PlanData {
                core0_cpu: plan.core0_cpu,
                single_cpu_set: build_cpu_set(&[plan.core0_cpu]),
                warmer_bits,
                merkle_bits,
            }
        });
    TLS_CORE0_ISOLATION_PLAN.with(|cell| {
        *cell.borrow_mut() = Some(CachedCore0Plan {
            affinity_bytes,
            plan,
        });
    });
    plan
}

/// Opaque snapshot of an unrestored baseline CPU affinity mask carried from a parent thread to a
/// newly spawned scoped child thread when the parent's pre-spawn restore failed.
#[derive(Clone, Copy)]
pub struct InheritedBaselineAffinity {
    #[cfg(target_os = "linux")]
    mask: Option<libc::cpu_set_t>,
}

/// Captures any unrestored baseline affinity mask on the calling thread so a scoped child thread
/// spawned while restore is failing can record it via [`seed_inherited_baseline_affinity`] instead
/// of starting with empty TLS and adopting the inherited narrowed mask as its baseline.
pub fn pending_thread_baseline_affinity() -> InheritedBaselineAffinity {
    InheritedBaselineAffinity {
        #[cfg(target_os = "linux")]
        mask: THREAD_BASELINE_AFFINITY.get(),
    }
}

/// Seeds a newly spawned child thread's baseline affinity TLS from a snapshot captured on its
/// parent via [`pending_thread_baseline_affinity`] (no-op when the parent was unpinned).
pub fn seed_inherited_baseline_affinity(inherited: InheritedBaselineAffinity) {
    #[cfg(target_os = "linux")]
    if let Some(mask) = inherited.mask {
        THREAD_BASELINE_AFFINITY.set(Some(mask));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = inherited;
}

/// If a previous guard restore failed on this thread, retries restoring its saved baseline
/// affinity mask. Returns `true` when the thread is at its un-narrowed baseline (or no restore was
/// pending), and `false` if restoration still failed.
pub fn restore_pending_thread_affinity() -> bool {
    #[cfg(target_os = "linux")]
    {
        let Some(baseline) = THREAD_BASELINE_AFFINITY.get() else {
            return true;
        };
        if set_thread_affinity(&baseline) {
            THREAD_BASELINE_AFFINITY.set(None);
            true
        } else {
            false
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Runs `f` with the calling thread temporarily restored to its un-narrowed baseline affinity mask
/// (if currently narrowed by [`WorkerCore0YieldGuard`], [`HybridPCorePinGuard`], or an inherited
/// failed-restore baseline), re-applying the previous mask on exit or unwind.
///
/// Returns `None` without running `f` if the thread has a pending baseline mask and restoring it
/// fails, guaranteeing newly spawned persistent thread pools (`warm-bg`, `shard-read`,
/// `rocksdb-read`, `bal-warmer`, `read-ahead`, `warm-rewarm`, `receipts-hasher`) can never inherit
/// a temporary narrowed mask or cache a transient refusal in a `OnceLock`.
/// Costs a single TLS read when unpinned.
pub fn try_with_unpinned_thread_affinity<R>(f: impl FnOnce() -> R) -> Option<R> {
    #[cfg(target_os = "linux")]
    {
        let Some(baseline) = THREAD_BASELINE_AFFINITY.get() else {
            return Some(f());
        };
        let previous = current_thread_affinity();
        if !set_thread_affinity(&baseline) {
            return None;
        }
        struct ReapplyOnDrop(Option<libc::cpu_set_t>);
        impl Drop for ReapplyOnDrop {
            fn drop(&mut self) {
                if let Some(prev) = self.0 {
                    let _ = set_thread_affinity(&prev);
                }
            }
        }
        let _reapply = ReapplyOnDrop(previous);
        Some(f())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(f())
    }
}

/// Process-wide sequential Core-0 physical-core reservation.
///
/// Created on `block_executor` **before** spawning `block_executor_warmer` and
/// `block_executor_merkleizer` so workers see the excluded CPU(s) immediately while child threads
/// still inherit the full parent affinity mask. Call [`Self::pin_executor`] after child threads
/// are spawned to pin Core 0 to its reserved logical CPU, and drop the session immediately after
/// sequential execution finishes so post-execution merkle drain uses 100% of host cores.
///
/// Only one session owns the reservation at a time so concurrent sequential pipelines (such as
/// `ethrex l2 --dev`) never pin two executors onto the same logical CPU. Set
/// `ETHREX_DISABLE_CPU_AFFINITY=1` to skip all `sched_setaffinity` syscalls cleanly.
pub struct Core0IsolationSession {
    #[cfg(target_os = "linux")]
    core0_cpu: Option<usize>,
    #[cfg(target_os = "linux")]
    single_cpu_set: Option<libc::cpu_set_t>,
    #[cfg(target_os = "linux")]
    cached_affinity_bytes: Option<CpuSetBytes>,
    #[cfg(target_os = "linux")]
    owns_lease: bool,
    #[cfg(target_os = "linux")]
    lease_contended: bool,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Core0IsolationSession {
    /// Reserves Core 0's execution core on Linux when `>= 3` allowed fast physical cores exist,
    /// `ETHREX_DISABLE_CPU_AFFINITY` is not set, and no other sequential session already holds
    /// the lease. Does not modify the calling thread's affinity yet.
    pub fn start() -> Self {
        #[cfg(target_os = "linux")]
        {
            if cpu_affinity_disabled() {
                return Self {
                    core0_cpu: None,
                    single_cpu_set: None,
                    cached_affinity_bytes: None,
                    owns_lease: false,
                    lease_contended: false,
                    _not_send: std::marker::PhantomData,
                };
            }
            // If a prior block's final restore failed on this thread, restore the baseline mask
            // NOW before `std::thread::scope` spawns child warmer/merkleizer threads (which would
            // otherwise inherit the stale narrowed mask with empty TLS). If restoration still
            // fails, do not start a new isolation session.
            if !restore_pending_thread_affinity() {
                return Self {
                    core0_cpu: None,
                    single_cpu_set: None,
                    cached_affinity_bytes: None,
                    owns_lease: false,
                    lease_contended: false,
                    _not_send: std::marker::PhantomData,
                };
            }
            if CORE0_ISOLATION_GEN.load(std::sync::atomic::Ordering::Acquire) != 0 {
                return Self {
                    core0_cpu: None,
                    single_cpu_set: None,
                    cached_affinity_bytes: None,
                    owns_lease: false,
                    lease_contended: true,
                    _not_send: std::marker::PhantomData,
                };
            }
            let saved_and_plan =
                current_thread_affinity_with_bytes().and_then(|(saved, saved_bytes)| {
                    resolve_cached_core0_plan(&saved, saved_bytes).map(|plan| (saved_bytes, plan))
                });
            if let Some((saved_bytes, plan)) = saved_and_plan {
                let mut state = core0_isolation_global()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.active && state.hybrid_fallback_pins == 0 {
                    state.active = true;
                    state.warmer_bits = plan.warmer_bits;
                    state.merkle_bits = plan.merkle_bits;
                    let epoch = state.next_gen;
                    state.next_gen = state.next_gen.wrapping_add(1).max(1);
                    CORE0_ISOLATION_GEN.store(epoch, std::sync::atomic::Ordering::Release);
                    return Self {
                        core0_cpu: Some(plan.core0_cpu),
                        single_cpu_set: Some(plan.single_cpu_set),
                        cached_affinity_bytes: Some(saved_bytes),
                        owns_lease: true,
                        lease_contended: false,
                        _not_send: std::marker::PhantomData,
                    };
                }
                return Self {
                    core0_cpu: None,
                    single_cpu_set: None,
                    cached_affinity_bytes: None,
                    owns_lease: false,
                    lease_contended: true,
                    _not_send: std::marker::PhantomData,
                };
            }
            Self {
                core0_cpu: None,
                single_cpu_set: None,
                cached_affinity_bytes: None,
                owns_lease: false,
                lease_contended: false,
                _not_send: std::marker::PhantomData,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                _not_send: std::marker::PhantomData,
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn release_lease(&mut self) {
        if self.owns_lease {
            self.owns_lease = false;
            self.core0_cpu = None;
            self.single_cpu_set = None;
            self.cached_affinity_bytes = None;
            let mut state = core0_isolation_global()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active = false;
            state.warmer_bits.fill(0);
            state.merkle_bits.fill(0);
            CORE0_ISOLATION_GEN.store(0, std::sync::atomic::Ordering::Release);
        }
    }

    /// Pins the calling thread (`block_executor`) to its reserved physical core's primary logical
    /// CPU if that CPU is still in the thread's current affinity mask. If the thread's affinity
    /// mask changed externally to exclude `core0_cpu` or `sched_setaffinity` fails, releases the
    /// worker exclusions immediately and falls back to [`HybridPCorePinGuard::enter`]. When
    /// another concurrent session already owns the isolation lease, returns a no-op guard so the
    /// hybrid fallback cannot pin a second executor onto the owner's reserved P-core.
    /// Call only AFTER spawning child worker threads.
    pub fn pin_executor(&mut self) -> HybridPCorePinGuard {
        #[cfg(target_os = "linux")]
        {
            if self.lease_contended {
                return HybridPCorePinGuard {
                    saved: None,
                    hybrid_fallback: false,
                    _not_send: std::marker::PhantomData,
                };
            }
            if let Some(core0_cpu) = self.core0_cpu {
                if let Some((current, current_bytes)) = current_thread_affinity_with_bytes() {
                    let baseline = THREAD_BASELINE_AFFINITY.get().unwrap_or(current);
                    let contains_core0 = self.cached_affinity_bytes == Some(current_bytes)
                        || affinity_cpus(&current).contains(&core0_cpu);
                    if contains_core0 {
                        let single = self
                            .single_cpu_set
                            .unwrap_or_else(|| build_cpu_set(&[core0_cpu]));
                        if set_thread_affinity(&single) {
                            THREAD_BASELINE_AFFINITY.set(Some(baseline));
                            return HybridPCorePinGuard {
                                saved: Some(baseline),
                                hybrid_fallback: false,
                                _not_send: std::marker::PhantomData,
                            };
                        }
                    }
                }
                // Executor pinning could not be applied (external affinity change or denied
                // syscall): release worker exclusions so background pools are not narrowed
                // without an isolated Core 0.
                self.release_lease();
            }
        }
        HybridPCorePinGuard::enter()
    }
}

impl Drop for Core0IsolationSession {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        self.release_lease();
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerIsolationRole {
    Warmer,
    Merkle,
}

/// Same-thread RAII guard used by background worker threads (warmer, Wave-2 rewarm, read-ahead,
/// receipts hasher, and streaming merkle workers) to stay off Core 0's reserved CPU(s) while a
/// [`Core0IsolationSession`] is active, restoring the thread's full affinity mask immediately on
/// [`Self::sync(false)`], session completion, or [`Drop`].
///
/// Costs a single acquire atomic load on the steady-state path when the isolation generation has
/// not changed.
pub struct WorkerCore0YieldGuard {
    #[cfg(target_os = "linux")]
    role: WorkerIsolationRole,
    #[cfg(target_os = "linux")]
    saved: Option<libc::cpu_set_t>,
    #[cfg(target_os = "linux")]
    applied_gen: u64,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl WorkerCore0YieldGuard {
    /// Creates an inactive guard for a merkle worker; call [`Self::sync`] on each scheduler step.
    pub fn new_merkle() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            role: WorkerIsolationRole::Merkle,
            #[cfg(target_os = "linux")]
            saved: THREAD_BASELINE_AFFINITY.get(),
            #[cfg(target_os = "linux")]
            applied_gen: 0,
            _not_send: std::marker::PhantomData,
        }
    }

    /// Creates a guard for a warming/helper worker and immediately narrows it off Core 0's
    /// reserved CPU(s) if a [`Core0IsolationSession`] is currently active.
    pub fn enter_warmer() -> Self {
        let mut guard = Self {
            #[cfg(target_os = "linux")]
            role: WorkerIsolationRole::Warmer,
            #[cfg(target_os = "linux")]
            saved: THREAD_BASELINE_AFFINITY.get(),
            #[cfg(target_os = "linux")]
            applied_gen: 0,
            _not_send: std::marker::PhantomData,
        };
        guard.sync(true);
        guard
    }

    /// Synchronizes this thread's affinity with the active [`Core0IsolationSession`].
    /// When `want_yield` is `false` or no session is active, restores the saved full mask.
    #[inline]
    pub fn sync(&mut self, want_yield: bool) {
        #[cfg(target_os = "linux")]
        {
            if !want_yield {
                self.restore();
                return;
            }
            let epoch = CORE0_ISOLATION_GEN.load(std::sync::atomic::Ordering::Acquire);
            if epoch == 0 {
                self.restore();
                return;
            }
            if epoch == self.applied_gen {
                return;
            }
            if cpu_affinity_disabled() {
                self.applied_gen = epoch;
                return;
            }
            self.apply_current_mask();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = want_yield;
    }

    #[cfg(target_os = "linux")]
    #[cold]
    fn restore(&mut self) {
        let pending = self.saved.or_else(|| THREAD_BASELINE_AFFINITY.get());
        if let Some(saved) = pending {
            if set_thread_affinity(&saved) {
                self.saved = None;
                THREAD_BASELINE_AFFINITY.set(None);
                self.applied_gen = 0;
            } else {
                // Keep `saved` in both the guard and TLS so a subsequent `sync()`, `Drop`, or
                // future guard on this persistent thread retries restoring the true baseline mask.
                self.saved = Some(saved);
                THREAD_BASELINE_AFFINITY.set(Some(saved));
                self.applied_gen = u64::MAX;
            }
        } else {
            self.applied_gen = 0;
        }
    }

    #[cfg(target_os = "linux")]
    #[cold]
    fn apply_current_mask(&mut self) {
        let (mask, observed_gen) = {
            let state = core0_isolation_global()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current_gen = CORE0_ISOLATION_GEN.load(std::sync::atomic::Ordering::Acquire);
            if current_gen == 0 || !state.active {
                drop(state);
                self.restore();
                return;
            }
            let bits = match self.role {
                WorkerIsolationRole::Warmer => state.warmer_bits,
                WorkerIsolationRole::Merkle => state.merkle_bits,
            };
            (bits, current_gen)
        };

        if mask.iter().all(|&w| w == 0) {
            let pending = self.saved.or_else(|| THREAD_BASELINE_AFFINITY.get());
            if let Some(saved) = pending {
                if set_thread_affinity(&saved) {
                    self.saved = None;
                    THREAD_BASELINE_AFFINITY.set(None);
                    self.applied_gen = observed_gen;
                } else {
                    self.saved = Some(saved);
                    THREAD_BASELINE_AFFINITY.set(Some(saved));
                    self.applied_gen = u64::MAX;
                }
            } else {
                self.applied_gen = observed_gen;
            }
            return;
        }

        let base_set = match self.saved.or_else(|| THREAD_BASELINE_AFFINITY.get()) {
            Some(saved) => saved,
            None => {
                let Some(current) = current_thread_affinity() else {
                    self.applied_gen = observed_gen;
                    return;
                };
                current
            }
        };
        let allowed = affinity_cpus(&base_set);
        let mut filtered = Vec::with_capacity(allowed.len());
        let mut excluded_any = false;
        for cpu in allowed {
            if (mask[cpu / 64] & (1u64 << (cpu % 64))) != 0 {
                excluded_any = true;
            } else {
                filtered.push(cpu);
            }
        }
        if !excluded_any || filtered.is_empty() {
            let pending = self.saved.or_else(|| THREAD_BASELINE_AFFINITY.get());
            if let Some(saved) = pending {
                if set_thread_affinity(&saved) {
                    self.saved = None;
                    THREAD_BASELINE_AFFINITY.set(None);
                    self.applied_gen = observed_gen;
                } else {
                    self.saved = Some(saved);
                    THREAD_BASELINE_AFFINITY.set(Some(saved));
                    self.applied_gen = u64::MAX;
                }
            } else {
                self.applied_gen = observed_gen;
            }
            return;
        }
        let narrowed = build_cpu_set(&filtered);
        if set_thread_affinity(&narrowed) {
            self.saved = Some(base_set);
            THREAD_BASELINE_AFFINITY.set(Some(base_set));
        }
        // Record `observed_gen` even if `sched_setaffinity` was denied by seccomp so we never
        // retry a failing syscall on every shard step until the isolation generation changes.
        self.applied_gen = observed_gen;
    }
}

impl Drop for WorkerCore0YieldGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        self.restore();
    }
}

/// Same-thread RAII guard that temporarily restricts the calling thread's Linux scheduler
/// affinity to the intersection of its current affinity mask and the host's Intel hybrid P-cores,
/// restoring the previous mask on [`Drop`].
///
/// No-op on non-Linux targets, non-hybrid CPUs (AMD Ryzen/EPYC, Xeon), threads already restricted
/// to P-cores, threads pinned exclusively to E-cores, oversized kernel CPU masks,
/// `ETHREX_DISABLE_CPU_AFFINITY=1`, or containers denying `sched_setaffinity`. Marked `!Send` so
/// drop always restores the same OS thread.
pub struct HybridPCorePinGuard {
    #[cfg(target_os = "linux")]
    saved: Option<libc::cpu_set_t>,
    #[cfg(target_os = "linux")]
    hybrid_fallback: bool,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl HybridPCorePinGuard {
    /// Pins the current thread to its allowed hybrid P-cores if both P-cores and E-cores are
    /// currently permitted. Call only AFTER spawning any child worker threads so child threads
    /// do not inherit the narrower mask.
    pub fn enter() -> Self {
        #[cfg(target_os = "linux")]
        {
            if cpu_affinity_disabled()
                || CORE0_ISOLATION_GEN.load(std::sync::atomic::Ordering::Acquire) != 0
            {
                return Self {
                    saved: None,
                    hybrid_fallback: false,
                    _not_send: std::marker::PhantomData,
                };
            }
            let Some(p_ranges) = hybrid_p_core_ranges() else {
                return Self {
                    saved: None,
                    hybrid_fallback: false,
                    _not_send: std::marker::PhantomData,
                };
            };
            let Some(saved) = THREAD_BASELINE_AFFINITY
                .get()
                .or_else(current_thread_affinity)
            else {
                return Self {
                    saved: None,
                    hybrid_fallback: false,
                    _not_send: std::marker::PhantomData,
                };
            };
            let allowed = affinity_cpus(&saved);
            let Some(p_cpus) = select_p_core_cpus(&allowed, p_ranges) else {
                return Self {
                    saved: None,
                    hybrid_fallback: false,
                    _not_send: std::marker::PhantomData,
                };
            };
            let narrowed = build_cpu_set(&p_cpus);
            // Hold the isolation mutex while checking `!state.active`, applying the fallback pin,
            // and registering `hybrid_fallback_pins` so a concurrent Core-0 session cannot reserve
            // a P-core overlapping this active fallback pin.
            let mut state = core0_isolation_global()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active {
                return Self {
                    saved: None,
                    hybrid_fallback: false,
                    _not_send: std::marker::PhantomData,
                };
            }
            let applied = set_thread_affinity(&narrowed);
            if applied {
                state.hybrid_fallback_pins = state.hybrid_fallback_pins.saturating_add(1);
                THREAD_BASELINE_AFFINITY.set(Some(saved));
            }
            drop(state);
            Self {
                saved: applied.then_some(saved),
                hybrid_fallback: applied,
                _not_send: std::marker::PhantomData,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                _not_send: std::marker::PhantomData,
            }
        }
    }
}

impl Drop for HybridPCorePinGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if let Some(saved) = self.saved {
                if set_thread_affinity(&saved) {
                    THREAD_BASELINE_AFFINITY.set(None);
                } else {
                    THREAD_BASELINE_AFFINITY.set(Some(saved));
                }
            }
            if self.hybrid_fallback {
                let mut state = core0_isolation_global()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.hybrid_fallback_pins = state.hybrid_fallback_pins.saturating_sub(1);
            }
        }
    }
}

/// Resolves effective fast CPUs on a hybrid Linux host given `available` (from
/// `available_parallelism`), host P-core `p_core_raw`, and optional process affinity `allowed_raw`.
///
/// If the process is pinned exclusively to E-cores (intersection with P-cores is 0), returns
/// `available` so none of the assigned E-core capacity is wasted.
#[cfg(any(target_os = "linux", test))]
fn resolve_hybrid_fast_cpus(
    available: usize,
    p_core_raw: &str,
    allowed_raw: Option<&str>,
) -> usize {
    let Some(p_cores) = parse_linux_cpulist_ranges(p_core_raw) else {
        return available;
    };
    if let Some(allowed) = allowed_raw.and_then(parse_linux_cpulist_ranges) {
        let allowed_p_cores = count_cpulist_intersection(&p_cores, &allowed);
        if allowed_p_cores == 0 {
            return available;
        }
        return available.min(allowed_p_cores).max(1);
    }
    parse_linux_cpulist(p_core_raw).map_or(available, |p| available.min(p).max(1))
}

/// Returns the number of high-performance logical CPUs available to this process.
///
/// On Linux Intel hybrid P-core/E-core CPUs (e.g. 14-core / 20-thread i7 NUCs with 6 P-cores +
/// 8 E-cores), `/sys/devices/cpu_core/cpus` and `/sys/devices/cpu_atom/cpus` both exist. Capping
/// concurrency to the allowed P-core thread count keeps latency-critical block execution on
/// P-cores and avoids TDP thermal throttling caused by saturating all E-cores simultaneously; if
/// the process is pinned exclusively to E-cores, all `available` CPUs are retained.
///
/// On non-hybrid hosts (AMD Ryzen/EPYC, Xeon, macOS, Windows) this returns
/// `std::thread::available_parallelism()` (which respects `taskset` and cgroup quotas).
pub fn effective_fast_cpus() -> usize {
    static FAST_CPUS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *FAST_CPUS.get_or_init(|| {
        let available = std::thread::available_parallelism().map_or(8, usize::from);
        #[cfg(target_os = "linux")]
        {
            if std::path::Path::new("/sys/devices/cpu_atom/cpus").exists()
                && let Ok(p_core_raw) = std::fs::read_to_string("/sys/devices/cpu_core/cpus")
            {
                let status = std::fs::read_to_string("/proc/thread-self/status")
                    .or_else(|_| std::fs::read_to_string("/proc/self/status"))
                    .ok();
                let allowed_raw = status.as_deref().and_then(parse_proc_cpus_allowed_list);
                return resolve_hybrid_fast_cpus(available, &p_core_raw, allowed_raw);
            }
        }
        available
    })
}

/// Returns whether `dir` supports `O_DIRECT` (Linux) / `F_NOCACHE` (macOS) for RocksDB
/// flush and compaction I/O without failing on filesystems such as `tmpfs` or `ext4 data=journal`.
pub fn supports_direct_io(dir: &std::path::Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        #[repr(align(4096))]
        struct AlignedPage([u8; 4096]);

        static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        for _ in 0..8 {
            let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
            let probe = dir.join(format!(
                ".ethrex_direct_io_probe_{}_{}",
                std::process::id(),
                seq
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_DIRECT)
                .open(&probe)
            {
                Ok(mut file) => {
                    // Actually perform a 4 KiB aligned write: some filesystems (e.g. `ext4 data=journal`
                    // or FUSE/overlayfs mounts) accept `open(O_DIRECT)` but fail on the first write.
                    let page = AlignedPage([0u8; 4096]);
                    let ok = file.write_all(&page.0).is_ok();
                    drop(file);
                    let _ = std::fs::remove_file(&probe);
                    return ok;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return false,
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        let _ = dir;
        true
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = dir;
        false
    }
}

/// Thread-local counters for timing actual backing-store point reads on watched execution /
/// Wave-1 threads (excluding in-memory `CachingDatabase`, `StoreVmDatabase`, `trie_cache`,
/// `account_code_cache`, and empty-trie shortcuts).
pub mod backend_read_metrics {
    use std::cell::Cell;

    const DISK_READ_NANOS: u128 = 120_000;

    /// Returns whether a single batched backing-store `multi_get` of `count` keys crossed
    /// the disk-latency threshold (>120 us for 1 key, scaling by 25 us/key for larger batches).
    #[inline]
    pub fn is_batch_disk_read(elapsed: std::time::Duration, count: usize) -> bool {
        if count == 0 {
            return false;
        }
        let threshold_nanos = (DISK_READ_NANOS
            + (count.saturating_sub(1).min(4) as u128).saturating_mul(25_000))
        .max((count as u128).saturating_mul(25_000));
        elapsed.as_nanos() > threshold_nanos
    }

    /// Classified backing-store read counts from a batched lookup, scored per shard or per
    /// point lookup so parallel workers never dilute cold latency against summed key counts.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BatchReadCounts {
        pub disk: usize,
        pub warm: usize,
    }

    impl BatchReadCounts {
        pub const ZERO: Self = Self { disk: 0, warm: 0 };

        #[inline]
        pub fn from_batch(elapsed: std::time::Duration, count: usize) -> Self {
            if count == 0 {
                return Self::ZERO;
            }
            if is_batch_disk_read(elapsed, count) {
                Self {
                    disk: count,
                    warm: 0,
                }
            } else {
                Self {
                    disk: 0,
                    warm: count,
                }
            }
        }

        #[inline]
        pub fn from_point_reads(disk: u64, total: u64) -> Self {
            let disk = disk.min(total);
            Self {
                disk: usize::try_from(disk).unwrap_or(usize::MAX),
                warm: usize::try_from(total.saturating_sub(disk)).unwrap_or(usize::MAX),
            }
        }

        #[inline]
        pub fn merge(self, other: Self) -> Self {
            Self {
                disk: self.disk.saturating_add(other.disk),
                warm: self.warm.saturating_add(other.warm),
            }
        }

        #[inline]
        pub fn total(self) -> usize {
            self.disk.saturating_add(self.warm)
        }
    }

    thread_local! {
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
        static TOTAL: Cell<u64> = const { Cell::new(0) };
        static DISK: Cell<u64> = const { Cell::new(0) };
    }

    pub struct Scope {
        prev_active: bool,
        prev_total: u64,
        prev_disk: u64,
        _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
    }

    impl Scope {
        pub fn enter() -> Self {
            Self {
                prev_active: ACTIVE.replace(true),
                prev_total: TOTAL.replace(0),
                prev_disk: DISK.replace(0),
                _not_send: std::marker::PhantomData,
            }
        }

        pub fn take(&self) -> (u64, u64) {
            (DISK.replace(0), TOTAL.replace(0))
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            ACTIVE.set(self.prev_active);
            TOTAL.set(self.prev_total);
            DISK.set(self.prev_disk);
        }
    }

    /// Returns whether the current thread is inside an active [`Scope`].
    #[inline(always)]
    pub fn is_active() -> bool {
        ACTIVE.get()
    }

    /// Records the measured duration of a single backing-store lookup when inside an active [`Scope`].
    #[inline(always)]
    pub fn record_duration(elapsed: std::time::Duration) {
        if !ACTIVE.get() {
            return;
        }
        TOTAL.set(TOTAL.get().saturating_add(1));
        if elapsed.as_nanos() > DISK_READ_NANOS {
            DISK.set(DISK.get().saturating_add(1));
        }
    }

    /// Runs a backing-store point lookup, recording its elapsed time if the current thread
    /// is inside an active [`Scope`]. Costs a single TLS read when inactive.
    #[inline(always)]
    pub fn timed<T>(read: impl FnOnce() -> T) -> T {
        if !ACTIVE.get() {
            return read();
        }
        let start = std::time::Instant::now();
        let value = read();
        record_duration(start.elapsed());
        value
    }
}

/// Default bounded anti-starvation safety cap for [`NewPayloadPriorityFence`].
///
/// Normal `engine_newPayload` execution completes in `~15 ms` (`0.12%` of a 12s slot);
/// capping background yield waits at `200 ms` guarantees background maintenance tasks
/// (`AutoSfltCoordinator`, single-flight FCU mempool pruning, datadir/RocksDB metrics
/// samplers) can never starve even under pathological block stalls or back-to-back payload
/// bursts.
pub const NEW_PAYLOAD_PRIORITY_FENCE_MAX_WAIT: std::time::Duration =
    std::time::Duration::from_millis(200);

/// Sleep quantum used by background maintenance threads while yielding to an active
/// `engine_newPayload` window. Because `NewPayloadPriorityGuard::drop` is strictly wait-free
/// (a single atomic decrement with zero mutexes, zero condvars, and zero syscalls), background
/// threads poll `active == 0` at a ~`1 ms` target sleep interval — incurring ~0% CPU while
/// parked, zero lost-wakeup hazard, prompt cancellation checks, and zero possibility of a
/// descheduled background thread blocking or priority-inverting `engine_newPayload`.
const NEW_PAYLOAD_FENCE_POLL_STEP: std::time::Duration = std::time::Duration::from_millis(1);

/// RAII guard marking an active latency-critical `engine_newPayload` execution window on a
/// [`NewPayloadPriorityFence`].
///
/// Strictly wait-free and unwind-safe: acquiring and dropping (including during panic unwind
/// or task cancellation) execute only a single atomic increment/decrement with **zero
/// mutexes, zero condvars, zero syscalls, zero allocations, and zero actors**.
pub struct NewPayloadPriorityGuard<'a> {
    fence: &'a NewPayloadPriorityFence,
}

impl Drop for NewPayloadPriorityGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.fence
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

/// Wait-free-on-hot-path cooperative priority fence (`R1`) allowing latency-critical
/// `engine_newPayload` windows to pre-empt the *start* of dedicated/single-flight background
/// heavy CPU/IO maintenance work across crates (`ethrex-storage`, `ethrex-blockchain`,
/// `ethrex-metrics`, `ethrex`) without ever acquiring a mutex or blocking on `newPayload`.
pub struct NewPayloadPriorityFence {
    active: std::sync::atomic::AtomicUsize,
    max_wait: std::time::Duration,
}

impl NewPayloadPriorityFence {
    /// Creates a new priority fence with the given bounded anti-starvation cap `max_wait`.
    pub const fn new(max_wait: std::time::Duration) -> Self {
        Self {
            active: std::sync::atomic::AtomicUsize::new(0),
            max_wait,
        }
    }

    /// Marks an active `engine_newPayload` window. Wait-free (`fetch_add(1)`). Dropping the
    /// returned RAII guard releases the fence wait-freely (`fetch_sub(1)`).
    #[inline]
    pub fn enter(&self) -> NewPayloadPriorityGuard<'_> {
        self.active
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        NewPayloadPriorityGuard { fence: self }
    }

    /// Returns `true` if at least one `engine_newPayload` window is currently active.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    /// Returns the number of active nested `engine_newPayload` guards.
    #[inline]
    pub fn active_count(&self) -> usize {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns the bounded anti-starvation safety cap for this fence.
    #[inline]
    pub const fn max_wait(&self) -> std::time::Duration {
        self.max_wait
    }

    /// Computes a single shared absolute deadline (`Instant::now() + self.max_wait`) for
    /// multi-phase background operations so successive yield points share one bounded budget
    /// instead of resetting `max_wait` at each phase.
    #[inline]
    pub fn deadline_from_now(&self) -> std::time::Instant {
        std::time::Instant::now() + self.max_wait
    }

    /// Yields the current synchronous background thread while an `engine_newPayload` window
    /// is active, up to `self.max_wait`.
    ///
    /// Fast path (no active payload): a single `Acquire` atomic load (~1 ns).
    /// Returns `true` if the fence is idle upon return, or `false` if the bounded
    /// anti-starvation safety cap elapsed while a payload remained active.
    #[inline]
    pub fn wait_until_idle(&self) -> bool {
        if self.active.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return true;
        }
        self.wait_until_idle_slow(self.deadline_from_now(), || false)
    }

    /// Yields the current synchronous background thread while an `engine_newPayload` window
    /// is active, up to a caller-supplied shared `deadline`.
    #[inline]
    pub fn wait_until_idle_before(&self, deadline: std::time::Instant) -> bool {
        if self.active.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return true;
        }
        self.wait_until_idle_slow(deadline, || false)
    }

    /// Yields the current synchronous background thread while an `engine_newPayload` window
    /// is active, breaking out early (within `<= 1 ms`) if `cancel` becomes `true` or
    /// `self.max_wait` elapses.
    ///
    /// Returns `true` if the fence is idle upon return, or `false` if `cancel` fired or the
    /// bounded safety cap elapsed while a payload remained active.
    #[inline]
    pub fn wait_until_idle_or_cancel(&self, cancel: &std::sync::atomic::AtomicBool) -> bool {
        self.wait_until_idle_or_cancelled(|| cancel.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Yields the current synchronous background thread while an `engine_newPayload` window
    /// is active, breaking out early (within `<= 1 ms`) if `is_cancelled()` returns `true` or
    /// `self.max_wait` elapses.
    #[inline]
    pub fn wait_until_idle_or_cancelled(&self, is_cancelled: impl Fn() -> bool) -> bool {
        if self.active.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return true;
        }
        if is_cancelled() {
            return false;
        }
        self.wait_until_idle_slow(self.deadline_from_now(), is_cancelled)
    }

    #[cold]
    #[inline(never)]
    fn wait_until_idle_slow(
        &self,
        deadline: std::time::Instant,
        is_cancelled: impl Fn() -> bool,
    ) -> bool {
        loop {
            if self.active.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return true;
            }
            if is_cancelled() {
                return false;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(NEW_PAYLOAD_FENCE_POLL_STEP));
        }
    }
}

/// Process-wide [`NewPayloadPriorityFence`] singleton coordinating dedicated/single-flight
/// background maintenance work (`AutoSfltCoordinator`, FCU mempool pruning, datadir/RocksDB
/// metrics samplers) with active `engine_newPayload` windows.
///
/// Directly `const`-initialized as a `static` (zero `OnceLock` initialization path), making
/// even the very first `engine_newPayload` call strictly wait-free.
#[inline]
pub fn new_payload_priority_fence() -> &'static NewPayloadPriorityFence {
    static FENCE: NewPayloadPriorityFence =
        NewPayloadPriorityFence::new(NEW_PAYLOAD_PRIORITY_FENCE_MAX_WAIT);
    &FENCE
}

#[cfg(test)]
mod tests {
    use super::{
        Core0IsolationPlan, Core0IsolationSession, HybridPCorePinGuard, WorkerCore0YieldGuard,
        parse_linux_cpulist, parse_proc_cpus_allowed_list, resolve_hybrid_fast_cpus,
        select_core0_isolation_plan, select_p_core_cpus,
    };

    #[test]
    fn parse_linux_cpulist_handles_ranges_lists_and_invalid() {
        assert_eq!(parse_linux_cpulist("0-11\n"), Some(12));
        assert_eq!(parse_linux_cpulist("0,2,4-7"), Some(6));
        assert_eq!(parse_linux_cpulist("0"), Some(1));
        assert_eq!(parse_linux_cpulist(""), None);
        assert_eq!(parse_linux_cpulist("5-3"), None);
        assert_eq!(parse_linux_cpulist("abc"), None);
    }

    #[test]
    fn resolve_hybrid_fast_cpus_respects_affinity_mask() {
        // Unpinned 8P/16t + 16E host (32 total): caps to 16 P-core threads.
        assert_eq!(resolve_hybrid_fast_cpus(32, "0-15\n", Some("0-31")), 16);
        // Pinned exclusively to 16 E-cores (16-31): keeps all 16 E-cores.
        assert_eq!(resolve_hybrid_fast_cpus(16, "0-15\n", Some("16-31")), 16);
        // Pinned to 4 P-cores + 8 E-cores (0-3,16-23): caps to the 4 allowed P-cores.
        assert_eq!(resolve_hybrid_fast_cpus(12, "0-15\n", Some("0-3,16-23")), 4);
        // Cgroup quota (6) tighter than allowed P-cores (12): respects cgroup quota.
        assert_eq!(resolve_hybrid_fast_cpus(6, "0-11\n", Some("0-19")), 6);

        let status = "Name:\tethrex\nCpus_allowed:\tffff\nCpus_allowed_list:\t16-31\n";
        assert_eq!(parse_proc_cpus_allowed_list(status), Some("16-31"));
    }

    /// Serializes unit tests that mutate process/thread Linux CPU affinity or acquire the
    /// process-global Core-0 isolation lease so parallel test execution cannot race on hybrid
    /// hosts.
    static AFFINITY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn select_p_core_cpus_handles_mixed_p_only_and_e_only() {
        let _lock = AFFINITY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let p_ranges = [(0, 11)];
        // Mixed P + E mask narrows to allowed P-cores only.
        assert_eq!(
            select_p_core_cpus(&[0, 1, 2, 3, 12, 13], &p_ranges),
            Some(vec![0, 1, 2, 3])
        );
        // Already restricted to a subset of P-cores: no-op.
        assert_eq!(select_p_core_cpus(&[0, 2, 4], &p_ranges), None);
        // Pinned exclusively to E-cores: no-op.
        assert_eq!(select_p_core_cpus(&[12, 13, 14, 15], &p_ranges), None);
        // Smoke-test entering and dropping the RAII guard on the host OS.
        let _guard = HybridPCorePinGuard::enter();
    }

    #[test]
    fn select_core0_isolation_plan_tiers_by_physical_core_count() {
        // 16-core / 32-thread symmetric SMT topology: core c has siblings [c, c+16].
        let mut smt32: Vec<Option<Vec<usize>>> = vec![None; 32];
        for c in 0..16 {
            smt32[c] = Some(vec![c, c + 16]);
            smt32[c + 16] = Some(vec![c, c + 16]);
        }

        // 2 physical cores (4 threads): too few cores -> no-op.
        assert_eq!(
            select_core0_isolation_plan(&[0, 1, 16, 17], None, &smt32),
            None
        );

        // 3 physical cores (6 threads, e.g. nuc6t 0-2,16-18): picks highest core (2, away from
        // CPU 0) and excludes only logical CPU 2 from warmer and pre-drain merkle workers while
        // leaving all remaining 5 logical CPUs available.
        assert_eq!(
            select_core0_isolation_plan(&[18, 0, 2, 16, 1, 17], None, &smt32),
            Some(Core0IsolationPlan {
                core0_cpu: 2,
                warmer_excluded: vec![2],
                merkle_excluded: vec![2],
            })
        );

        // 6 physical cores (12 threads, e.g. s6 0-5,16-21): full physical-core + SMT sibling
        // exclusion for both warmer and pre-drain merkle workers.
        assert_eq!(
            select_core0_isolation_plan(&[0, 1, 2, 3, 4, 5, 16, 17, 18, 19, 20, 21], None, &smt32),
            Some(Core0IsolationPlan {
                core0_cpu: 5,
                warmer_excluded: vec![5, 21],
                merkle_excluded: vec![5, 21],
            })
        );

        // 8 physical cores (16 threads, e.g. ccd16 8-15,24-31): reserves (15, 31).
        assert_eq!(
            select_core0_isolation_plan(
                &[8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 29, 30, 31],
                None,
                &smt32
            ),
            Some(Core0IsolationPlan {
                core0_cpu: 15,
                warmer_excluded: vec![15, 31],
                merkle_excluded: vec![15, 31],
            })
        );

        // Intel hybrid 6P (0..11, 2-way SMT pairs) + 8E (12..19, no SMT): picks P-core pair (10,11).
        let mut hybrid20: Vec<Option<Vec<usize>>> = vec![None; 20];
        for p in 0..6 {
            hybrid20[2 * p] = Some(vec![2 * p, 2 * p + 1]);
            hybrid20[2 * p + 1] = Some(vec![2 * p, 2 * p + 1]);
        }
        for (e, slot) in hybrid20.iter_mut().enumerate().skip(12) {
            *slot = Some(vec![e]);
        }
        let all20: Vec<usize> = (0..20).collect();
        assert_eq!(
            select_core0_isolation_plan(&all20, Some(&[(0, 11)]), &hybrid20),
            Some(Core0IsolationPlan {
                core0_cpu: 10,
                warmer_excluded: vec![10, 11],
                merkle_excluded: vec![10, 11],
            })
        );

        // Non-SMT 4-core host: reserves physical core 3.
        let nosmt4: Vec<Option<Vec<usize>>> = (0..4).map(|c| Some(vec![c])).collect();
        assert_eq!(
            select_core0_isolation_plan(&[0, 1, 2, 3], None, &nosmt4),
            Some(Core0IsolationPlan {
                core0_cpu: 3,
                warmer_excluded: vec![3],
                merkle_excluded: vec![3],
            })
        );

        // Missing sibling topology entry fails closed to None.
        let mut incomplete = nosmt4;
        incomplete[2] = None;
        assert_eq!(
            select_core0_isolation_plan(&[0, 1, 2, 3], None, &incomplete),
            None
        );
    }

    #[test]
    fn parse_disable_cpu_affinity_handles_truthy_and_falsy_values() {
        assert!(!super::parse_disable_cpu_affinity(None));
        assert!(!super::parse_disable_cpu_affinity(Some("")));
        assert!(!super::parse_disable_cpu_affinity(Some("0")));
        assert!(!super::parse_disable_cpu_affinity(Some("false")));
        assert!(super::parse_disable_cpu_affinity(Some("1")));
        assert!(super::parse_disable_cpu_affinity(Some("true")));
        assert!(super::parse_disable_cpu_affinity(Some(" YES ")));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn named_threads_leave_the_executor_core() {
        let _lock = AFFINITY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cpus = || super::affinity_cpus(&super::current_thread_affinity().expect("affinity"));
        let own = cpus();
        let reserved = super::cached_smt_siblings_for_cpus(&own).and_then(|siblings| {
            super::select_core0_isolation_plan(&own, super::hybrid_p_core_ranges(), &siblings)
        });
        let (ready_tx, ready) = std::sync::mpsc::channel();
        let threads: Vec<_> = ["offcore-a", "offcore-b", "other"]
            .into_iter()
            .map(|name| {
                let (go, wait) = std::sync::mpsc::channel::<()>();
                let ready_tx = ready_tx.clone();
                let thread = std::thread::Builder::new()
                    .name(name.to_string())
                    .spawn(move || {
                        ready_tx.send(()).expect("ready");
                        let _ = wait.recv();
                        super::affinity_cpus(&super::current_thread_affinity().expect("affinity"))
                    })
                    .expect("spawn");
                (name, go, thread)
            })
            .collect();
        for _ in &threads {
            ready.recv().expect("thread started");
        }
        let moved = super::keep_threads_off_executor_core("offcore-");
        // A second call finds them moved already.
        assert_eq!(super::keep_threads_off_executor_core("offcore-"), 0);
        let expected = match &reserved {
            Some(plan) if !super::cpu_affinity_disabled() => {
                assert_eq!(moved, 2);
                own.iter()
                    .copied()
                    .filter(|cpu| !plan.merkle_excluded.contains(cpu))
                    .collect()
            }
            _ => {
                assert_eq!(moved, 0);
                own.clone()
            }
        };
        for (name, go, thread) in threads {
            drop(go);
            let seen = thread.join().expect("thread finished");
            assert_eq!(
                seen,
                if name == "other" {
                    own.clone()
                } else {
                    expected.clone()
                }
            );
        }
        assert_eq!(cpus(), own);
    }

    #[test]
    fn core0_isolation_session_and_worker_guards_restore_affinity() {
        let _lock = AFFINITY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(target_os = "linux")]
        let before_main = super::current_thread_affinity().map(|s| super::affinity_cpus(&s));

        let mut s1 = Core0IsolationSession::start();
        #[cfg(target_os = "linux")]
        let reserved_cpu = s1.core0_cpu;
        #[cfg(target_os = "linux")]
        let merkle_excluded_active = {
            let state = super::core0_isolation_global()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.merkle_bits.iter().any(|&w| w != 0)
        };

        // Contending second session on a separate OS thread must NOT acquire the exclusive lease
        // or modify its affinity via `pin_executor()`.
        let contender = std::thread::spawn(|| {
            #[cfg(target_os = "linux")]
            let contender_before =
                super::current_thread_affinity().map(|s| super::affinity_cpus(&s));
            let mut s2 = Core0IsolationSession::start();
            #[cfg(target_os = "linux")]
            {
                assert!(!s2.owns_lease);
                if super::CORE0_ISOLATION_GEN.load(std::sync::atomic::Ordering::Acquire) != 0 {
                    assert!(s2.lease_contended);
                }
            }
            let _pin2 = s2.pin_executor();
            #[cfg(target_os = "linux")]
            if let Some(ref before) = contender_before {
                let during = super::current_thread_affinity()
                    .map(|s| super::affinity_cpus(&s))
                    .expect("sched_getaffinity");
                assert_eq!(
                    &during, before,
                    "contender pin_executor must not narrow affinity while lease is held"
                );
            }
        });
        contender.join().expect("contender thread completed");

        {
            let _exec_pin = s1.pin_executor();
            #[cfg(target_os = "linux")]
            if let Some(cpu) = reserved_cpu
                && let Some(during) =
                    super::current_thread_affinity().map(|s| super::affinity_cpus(&s))
            {
                assert_eq!(during, vec![cpu]);
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(ref before) = before_main {
            let after_exec = super::current_thread_affinity()
                .map(|s| super::affinity_cpus(&s))
                .expect("sched_getaffinity");
            assert_eq!(&after_exec, before);
        }

        // Verify warmer narrowing, baseline-preserving child spawn + caller re-narrowing via
        // `try_with_unpinned_thread_affinity`, restoration on unwind (without swallowing assertions
        // inside `catch_unwind`), and merkle worker narrowing + restoration across phases.
        let handle = std::thread::spawn(move || {
            #[cfg(target_os = "linux")]
            let worker_before = super::current_thread_affinity().map(|s| super::affinity_cpus(&s));

            #[cfg(target_os = "linux")]
            let observed_warmer_during = std::sync::Mutex::new(None::<Vec<usize>>);
            #[cfg(target_os = "linux")]
            let observed_child_mask = std::sync::Mutex::new(None::<Vec<usize>>);
            #[cfg(target_os = "linux")]
            let observed_warmer_after_spawn = std::sync::Mutex::new(None::<Vec<usize>>);

            let unwind_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _w = WorkerCore0YieldGuard::enter_warmer();
                #[cfg(target_os = "linux")]
                {
                    *observed_warmer_during.lock().unwrap() =
                        super::current_thread_affinity().map(|s| super::affinity_cpus(&s));
                    let child = super::try_with_unpinned_thread_affinity(|| {
                        std::thread::spawn(|| {
                            super::current_thread_affinity().map(|s| super::affinity_cpus(&s))
                        })
                    })
                    .expect("baseline restore succeeded");
                    *observed_child_mask.lock().unwrap() = child.join().unwrap();
                    *observed_warmer_after_spawn.lock().unwrap() =
                        super::current_thread_affinity().map(|s| super::affinity_cpus(&s));
                }
                panic!("verify affinity restore on unwind");
            }));
            assert!(unwind_res.is_err());

            #[cfg(target_os = "linux")]
            if let (Some(cpu), Some(before)) = (reserved_cpu, worker_before.as_ref()) {
                let during = observed_warmer_during
                    .into_inner()
                    .unwrap()
                    .expect("warmer mask recorded");
                assert!(
                    !during.contains(&cpu),
                    "warmer mask {during:?} must exclude reserved cpu {cpu}"
                );
                let child_mask = observed_child_mask
                    .into_inner()
                    .unwrap()
                    .expect("child mask recorded");
                assert_eq!(
                    &child_mask, before,
                    "child spawned inside try_with_unpinned_thread_affinity must inherit baseline"
                );
                let after_spawn = observed_warmer_after_spawn
                    .into_inner()
                    .unwrap()
                    .expect("post-spawn warmer mask recorded");
                assert_eq!(
                    after_spawn, during,
                    "caller must be re-narrowed after try_with_unpinned_thread_affinity returns"
                );
                let after_unwind = super::current_thread_affinity()
                    .map(|s| super::affinity_cpus(&s))
                    .expect("sched_getaffinity");
                assert_eq!(&after_unwind, before);
            }

            let mut m = WorkerCore0YieldGuard::new_merkle();
            m.sync(true);
            #[cfg(target_os = "linux")]
            if let (Some(cpu), true) = (reserved_cpu, merkle_excluded_active) {
                let merkle_during = super::current_thread_affinity()
                    .map(|s| super::affinity_cpus(&s))
                    .expect("sched_getaffinity");
                assert!(
                    !merkle_during.contains(&cpu),
                    "merkle mask {merkle_during:?} must exclude reserved cpu {cpu} on >=4-core host"
                );
            }
            m.sync(false);
            #[cfg(target_os = "linux")]
            if let Some(ref before) = worker_before {
                let after_sync_false = super::current_thread_affinity()
                    .map(|s| super::affinity_cpus(&s))
                    .expect("sched_getaffinity");
                assert_eq!(&after_sync_false, before);
            }
        });
        handle.join().expect("worker thread completed");
        drop(s1);
        #[cfg(target_os = "linux")]
        assert_eq!(
            super::CORE0_ISOLATION_GEN.load(std::sync::atomic::Ordering::Acquire),
            0
        );

        // Simulate a failed final restore leaving a stale narrowed mask on a persistent thread
        // (with true baseline preserved in `THREAD_BASELINE_AFFINITY`) and verify a fresh
        // `WorkerCore0YieldGuard` restores the original baseline mask cleanly.
        #[cfg(target_os = "linux")]
        {
            let recover = std::thread::spawn(|| {
                let Some(baseline_set) = super::current_thread_affinity() else {
                    return;
                };
                let baseline_cpus = super::affinity_cpus(&baseline_set);
                if baseline_cpus.len() < 2 {
                    return;
                }
                let narrowed_set = super::build_cpu_set(&baseline_cpus[..1]);
                if !super::set_thread_affinity(&narrowed_set) {
                    return;
                }
                super::THREAD_BASELINE_AFFINITY.set(Some(baseline_set));
                // Fresh guard observes `CORE0_ISOLATION_GEN == 0` and restores the preserved baseline.
                let _fresh = WorkerCore0YieldGuard::enter_warmer();
                let recovered = super::current_thread_affinity()
                    .map(|s| super::affinity_cpus(&s))
                    .expect("sched_getaffinity");
                assert_eq!(recovered, baseline_cpus);
                assert!(super::THREAD_BASELINE_AFFINITY.get().is_none());

                // Verify propagating an unrestored baseline to a scoped child thread via
                // `pending_thread_baseline_affinity` / `seed_inherited_baseline_affinity` keeps
                // the child able to restore the true baseline inside
                // `try_with_unpinned_thread_affinity` even AFTER the parent recovers.
                assert!(super::set_thread_affinity(&narrowed_set));
                super::THREAD_BASELINE_AFFINITY.set(Some(baseline_set));
                let inherited = super::pending_thread_baseline_affinity();
                let (ready_tx, ready_rx) = std::sync::mpsc::channel();
                let (go_tx, go_rx) = std::sync::mpsc::channel();
                let child = std::thread::spawn(move || {
                    super::seed_inherited_baseline_affinity(inherited);
                    let _ = ready_tx.send(());
                    let _ = go_rx.recv();
                    super::try_with_unpinned_thread_affinity(|| {
                        super::current_thread_affinity().map(|s| super::affinity_cpus(&s))
                    })
                });
                ready_rx.recv().unwrap();
                // Parent recovers while child is still alive with the inherited narrowed mask.
                assert!(super::restore_pending_thread_affinity());
                let recovered_exec = super::current_thread_affinity()
                    .map(|s| super::affinity_cpus(&s))
                    .expect("sched_getaffinity");
                assert_eq!(recovered_exec, baseline_cpus);
                assert!(super::THREAD_BASELINE_AFFINITY.get().is_none());
                go_tx.send(()).unwrap();
                let child_pool_mask = child
                    .join()
                    .unwrap()
                    .expect("child restored inherited baseline before spawning pool")
                    .expect("sched_getaffinity");
                assert_eq!(child_pool_mask, baseline_cpus);
            });
            recover.join().expect("recovery thread completed");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tls_core0_isolation_plan_caches_by_cpu_set_bytes() {
        let handle = std::thread::spawn(|| {
            let Some((orig, orig_bytes)) = super::current_thread_affinity_with_bytes() else {
                return;
            };
            let orig_cpus = super::affinity_cpus(&orig);
            // Production intentionally skips caching on sysfs topology discovery failures; only
            // assert TLS hit behavior when sysfs topology is accessible in this environment.
            if super::cached_smt_siblings_for_cpus(&orig_cpus).is_none() {
                return;
            }
            super::TLS_CORE0_PLAN_COMPUTE_COUNT.with(|c| c.set(0));
            super::TLS_CORE0_ISOLATION_PLAN.with(|cell| *cell.borrow_mut() = None);

            let first = super::resolve_cached_core0_plan(&orig, orig_bytes);
            let after_first = super::TLS_CORE0_PLAN_COMPUTE_COUNT.with(|c| c.get());
            assert_eq!(after_first, 1, "first call must compute the plan once");

            // Second call with identical raw `cpu_set_t` bytes must hit TLS without recomputing.
            let second = super::resolve_cached_core0_plan(&orig, orig_bytes);
            let after_second = super::TLS_CORE0_PLAN_COMPUTE_COUNT.with(|c| c.get());
            assert_eq!(
                after_second, 1,
                "second call with identical cpu_set_t must hit TLS cache"
            );
            assert_eq!(first.map(|p| p.core0_cpu), second.map(|p| p.core0_cpu));

            // Changing the `cpu_set_t` bytes (e.g. restricting to 1 CPU) must miss and recompute.
            if orig_cpus.len() >= 2 {
                let (single, single_bytes) = super::build_cpu_set_with_bytes(&[orig_cpus[0]]);
                let narrowed = super::resolve_cached_core0_plan(&single, single_bytes);
                assert!(
                    narrowed.is_none(),
                    "single-CPU mask must yield no Core-0 isolation plan"
                );
                let after_third = super::TLS_CORE0_PLAN_COMPUTE_COUNT.with(|c| c.get());
                assert_eq!(
                    after_third, 2,
                    "different cpu_set_t bytes must invalidate TLS entry and recompute"
                );
                // Repeated lookup on the same narrowed mask hits TLS too (caching `None`).
                let narrowed_again = super::resolve_cached_core0_plan(&single, single_bytes);
                assert!(narrowed_again.is_none());
                assert_eq!(
                    super::TLS_CORE0_PLAN_COMPUTE_COUNT.with(|c| c.get()),
                    2,
                    "cached None plan for same cpu_set_t must hit TLS"
                );
            }
        });
        handle
            .join()
            .expect("tls core0 cache test thread completed");
    }

    #[test]
    fn new_payload_priority_fence_nested_guards_yield_and_wake_on_last_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let fence = Arc::new(super::NewPayloadPriorityFence::new(Duration::from_secs(2)));
        // Uncontended fast path returns immediately.
        assert!(!fence.is_active());
        assert!(fence.wait_until_idle());

        let g1 = fence.enter();
        let g2 = fence.enter();
        assert_eq!(fence.active_count(), 2);

        let started = Arc::new(AtomicBool::new(false));
        let resumed = Arc::new(AtomicBool::new(false));
        let w_fence = Arc::clone(&fence);
        let w_started = Arc::clone(&started);
        let w_resumed = Arc::clone(&resumed);
        let waiter = std::thread::spawn(move || {
            w_started.store(true, Ordering::Release);
            let cleared = w_fence.wait_until_idle();
            w_resumed.store(true, Ordering::Release);
            cleared
        });

        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(15));
        assert!(
            !resumed.load(Ordering::Acquire),
            "waiter must stay parked while two guards are active"
        );

        // Dropping the outer guard alone must NOT wake the waiter.
        drop(g1);
        assert_eq!(fence.active_count(), 1);
        std::thread::sleep(Duration::from_millis(15));
        assert!(
            !resumed.load(Ordering::Acquire),
            "waiter must stay parked while inner guard is still active"
        );

        // Dropping the last guard must wake the waiter promptly (well below 2s max_wait).
        let drop_t0 = Instant::now();
        drop(g2);
        assert_eq!(fence.active_count(), 0);
        let cleared = waiter.join().expect("waiter thread joined");
        assert!(cleared, "waiter should observe fence cleared");
        assert!(
            drop_t0.elapsed() < Duration::from_millis(500),
            "waiter must wake promptly on last guard drop, took {:?}",
            drop_t0.elapsed()
        );
    }

    #[test]
    fn new_payload_priority_fence_releases_and_wakes_waiter_on_panic_unwind() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let fence = Arc::new(super::NewPayloadPriorityFence::new(Duration::from_secs(2)));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (panic_tx, panic_rx) = std::sync::mpsc::channel();

        let holder_fence = Arc::clone(&fence);
        let holder = std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = holder_fence.enter();
                let _ = entered_tx.send(());
                let _ = panic_rx.recv();
                panic!("simulated newPayload panic");
            }));
            assert!(res.is_err());
        });

        entered_rx.recv().expect("holder entered guard");
        assert_eq!(fence.active_count(), 1);

        let waiter_started = Arc::new(AtomicBool::new(false));
        let waiter_done = Arc::new(AtomicBool::new(false));
        let w_fence = Arc::clone(&fence);
        let w_started = Arc::clone(&waiter_started);
        let w_done = Arc::clone(&waiter_done);
        let waiter = std::thread::spawn(move || {
            w_started.store(true, Ordering::Release);
            let cleared = w_fence.wait_until_idle();
            w_done.store(true, Ordering::Release);
            cleared
        });

        while !waiter_started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(15));
        assert!(
            !waiter_done.load(Ordering::Acquire),
            "waiter must remain parked while holder still holds guard before panic"
        );
        // Trigger panic unwind; RAII Drop must clear active count and wake the waiter.
        let _ = panic_tx.send(());
        holder.join().expect("holder joined");
        let cleared = waiter.join().expect("waiter joined");
        assert!(cleared, "panic unwind must release fence and wake waiter");
        assert_eq!(fence.active_count(), 0);
    }

    #[test]
    fn new_payload_priority_fence_anti_starvation_cap_breaks_stalled_and_turnover_guards() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        // Case 1: single stalled guard held longer than `max_wait`.
        let fence = Arc::new(super::NewPayloadPriorityFence::new(Duration::from_millis(
            25,
        )));
        let _stalled = fence.enter();
        let t0 = Instant::now();
        let cleared = fence.wait_until_idle();
        assert!(!cleared, "stalled guard must trip bounded safety timeout");
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "bounded safety timeout must not block indefinitely"
        );
        drop(_stalled);

        // Case 2: continuous overlapping guard turnover (`active >= 1` at all times, zero idle
        // gaps) must strictly trip the bounded `max_wait` safety cap and return `false`.
        let stop = Arc::new(AtomicBool::new(false));
        let s_fence = Arc::clone(&fence);
        let s_stop = Arc::clone(&stop);
        let (tx, rx) = std::sync::mpsc::channel();
        let spinner = std::thread::spawn(move || {
            let mut g1 = Some(s_fence.enter());
            let mut g2 = Some(s_fence.enter());
            let _ = tx.send(());
            while !s_stop.load(Ordering::Relaxed) {
                drop(g1.take());
                g1 = Some(s_fence.enter());
                drop(g2.take());
                g2 = Some(s_fence.enter());
                std::thread::yield_now();
            }
            drop(g1);
            drop(g2);
        });
        rx.recv().expect("spinner started");
        let t1 = Instant::now();
        let cleared = fence.wait_until_idle();
        let elapsed = t1.elapsed();
        assert!(
            !cleared,
            "overlapping continuous guard turnover must return false on anti-starvation timeout"
        );
        assert!(
            elapsed >= fence.max_wait(),
            "waiter must not return before max_wait while overlapping guards stay active ({elapsed:?})"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "waiter must exit promptly after max_wait under continuous guard turnover, took {elapsed:?}"
        );
        stop.store(true, Ordering::Relaxed);
        spinner.join().expect("spinner joined");
        assert_eq!(fence.active_count(), 0);

        // Case 3: shared deadline across multi-phase `wait_until_idle_before` calls never
        // resets the bounded budget (`10 * 25 ms = 250 ms` if reset vs `~25 ms` when shared).
        let _held = fence.enter();
        let shared_deadline = fence.deadline_from_now();
        let t2 = Instant::now();
        for _ in 0..10 {
            assert!(!fence.wait_until_idle_before(shared_deadline));
        }
        assert!(
            t2.elapsed() < Duration::from_millis(120),
            "multi-phase shared deadline must not reset max_wait across phases, took {:?}",
            t2.elapsed()
        );
    }

    #[test]
    fn new_payload_priority_fence_cancel_token_unblocks_promptly() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let fence = Arc::new(super::NewPayloadPriorityFence::new(Duration::from_secs(5)));
        let _held = fence.enter();
        let cancel = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let w_fence = Arc::clone(&fence);
        let w_cancel = Arc::clone(&cancel);
        let w_started = Arc::clone(&started);
        let w_done = Arc::clone(&done);
        let waiter = std::thread::spawn(move || {
            w_started.store(true, Ordering::Release);
            let cleared = w_fence.wait_until_idle_or_cancel(&w_cancel);
            w_done.store(true, Ordering::Release);
            cleared
        });
        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(15));
        assert!(
            !done.load(Ordering::Acquire),
            "waiter must remain parked in slow path before cancel fires"
        );
        let cancel_at = Instant::now();
        cancel.store(true, Ordering::Release);
        let cleared = waiter.join().expect("waiter joined");
        let after_cancel = cancel_at.elapsed();
        assert!(!cleared, "cancelled wait while active must return false");
        assert!(
            after_cancel < Duration::from_millis(100),
            "cancel token must unblock promptly well before 5s max_wait, took {after_cancel:?}"
        );
    }

    #[test]
    fn new_payload_priority_fence_concurrent_burst_zero_lost_wakeups() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        let fence = Arc::new(super::NewPayloadPriorityFence::new(Duration::from_secs(5)));
        let done = Arc::new(AtomicBool::new(false));
        // Synchronize all 4 drivers + 8 waiters so they genuinely overlap on the fence.
        let start_barrier = Arc::new(Barrier::new(12));

        // 4 concurrent payload enter/drop threads hammering rapid short windows.
        let mut drivers = Vec::new();
        for _ in 0..4 {
            let f = Arc::clone(&fence);
            let b = Arc::clone(&start_barrier);
            drivers.push(std::thread::spawn(move || {
                b.wait();
                for _ in 0..100 {
                    let _g = f.enter();
                    std::thread::yield_now();
                }
            }));
        }

        // 8 concurrent background waiter threads waiting repeatedly until drivers finish.
        // Assert BOTH `cleared == true`, per-wait elapsed `< 500 ms` (well below 5s safety cap),
        // and that EVERY waiter individually completes at least one wait.
        let mut waiters = Vec::new();
        for _ in 0..8 {
            let f = Arc::clone(&fence);
            let d = Arc::clone(&done);
            let b = Arc::clone(&start_barrier);
            waiters.push(std::thread::spawn(move || {
                b.wait();
                let mut my_waits = 0usize;
                loop {
                    let t0 = Instant::now();
                    let cleared = f.wait_until_idle();
                    let elapsed = t0.elapsed();
                    assert!(
                        cleared,
                        "short burst windows must never hit 5s timeout (elapsed={elapsed:?})"
                    );
                    assert!(
                        elapsed < Duration::from_millis(500),
                        "waiter must wake promptly after short burst window (elapsed={elapsed:?})"
                    );
                    my_waits += 1;
                    if d.load(Ordering::Acquire) {
                        break;
                    }
                }
                my_waits
            }));
        }

        for h in drivers {
            h.join().expect("driver joined");
        }
        done.store(true, Ordering::Release);
        for h in waiters {
            let my_waits = h.join().expect("waiter joined");
            assert!(
                my_waits >= 1,
                "every waiter must complete at least one wait"
            );
        }
        assert_eq!(fence.active_count(), 0);
    }
}
