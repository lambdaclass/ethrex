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

/// Partition of logical CPUs on a Linux Intel hybrid (P-core + E-core) host so canonical
/// sequential block execution owns one physical P-core exclusively (excluding both SMT siblings
/// from worker pools), while workers use all remaining P-cores and E-cores and low-priority
/// background threads stay on E-cores.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct HybridCorePartition {
    /// Single logical CPU on the reserved physical P-core dedicated to canonical block execution.
    exec_cpu: usize,
    /// Full physical-core SMT sibling set for `exec_cpu` (unfiltered by any narrower thread mask)
    /// so every worker thread excludes every sibling of the reserved physical core.
    reserved_physical_core: Vec<usize>,
    /// Host E-core ranges (intersected per-thread with the caller's own affinity mask).
    e_ranges: Vec<(usize, usize)>,
}

/// Computes a dedicated-P-core partition from the process's startup allowed CPUs, host
/// P-core/E-core ranges, and a physical-core sibling lookup (Linux
/// `topology/thread_siblings_list`).
///
/// Returns `None` unless at least two distinct physical P-cores are allowed (so reserving one
/// physical P-core still leaves P-core capacity for parallel warmer and merkleizer workers) and
/// the reserved core's sibling list is readable and non-empty.
#[cfg(any(target_os = "linux", test))]
fn resolve_hybrid_core_partition<F>(
    allowed_cpus: &[usize],
    p_ranges: &[(usize, usize)],
    e_ranges: &[(usize, usize)],
    mut siblings_of: F,
) -> Option<HybridCorePartition>
where
    F: FnMut(usize) -> Option<Vec<usize>>,
{
    let allowed_p: Vec<usize> = allowed_cpus
        .iter()
        .copied()
        .filter(|&cpu| cpulist_contains(p_ranges, cpu))
        .collect();
    if allowed_p.len() < 2 {
        return None;
    }

    let exec_cpu = allowed_p[0];
    let mut reserved_physical_core = siblings_of(exec_cpu)?;
    if reserved_physical_core.is_empty() {
        return None;
    }
    if !reserved_physical_core.contains(&exec_cpu) {
        reserved_physical_core.push(exec_cpu);
    }
    reserved_physical_core.sort_unstable();
    reserved_physical_core.dedup();

    // Require at least one remaining allowed P-core CPU outside the reserved physical core so
    // parallel warming and merkleization never run solely on E-cores.
    let has_other_p_core = allowed_p
        .iter()
        .any(|cpu| !reserved_physical_core.contains(cpu));
    if !has_other_p_core {
        return None;
    }

    Some(HybridCorePartition {
        exec_cpu,
        reserved_physical_core,
        e_ranges: e_ranges.to_vec(),
    })
}

/// Expands sorted inclusive CPU ranges into individual CPU IDs, rejecting any ID >= `max_cpu`.
#[cfg(any(target_os = "linux", test))]
fn expand_cpulist_ranges(ranges: &[(usize, usize)], max_cpu: usize) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for &(start, end) in ranges {
        if end >= max_cpu {
            return None;
        }
        cpus.extend(start..=end);
    }
    (!cpus.is_empty()).then_some(cpus)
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

/// Cached Intel hybrid core partition computed once from the process's initial Linux affinity
/// mask, `/sys/devices/cpu_{core,atom}/cpus`, and `topology/thread_siblings_list`.
/// `None` on non-hybrid hosts (AMD Ryzen/EPYC, Xeon) or when fewer than two physical P-cores
/// are permitted.
#[cfg(target_os = "linux")]
fn hybrid_core_partition() -> Option<&'static HybridCorePartition> {
    static PARTITION: std::sync::OnceLock<Option<HybridCorePartition>> = std::sync::OnceLock::new();
    PARTITION
        .get_or_init(|| {
            let p_ranges = hybrid_p_core_ranges()?;
            let e_raw = std::fs::read_to_string("/sys/devices/cpu_atom/cpus").ok()?;
            let e_ranges = parse_linux_cpulist_ranges(&e_raw)?;
            let max_e = e_ranges.last().map(|&(_, end)| end)?;
            if max_e >= libc::CPU_SETSIZE as usize {
                return None;
            }
            // Query initial process affinity mask.
            // SAFETY: `cpu_set_t` is a plain bitmask POD struct; `sched_getaffinity(0, ...)`
            // populates it for the calling thread and returns `0` on success.
            #[allow(unsafe_code)]
            let allowed_cpus = unsafe {
                let mut set: libc::cpu_set_t = std::mem::zeroed();
                if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0
                {
                    return None;
                }
                let mut cpus = Vec::new();
                for cpu in 0..(libc::CPU_SETSIZE as usize) {
                    if libc::CPU_ISSET(cpu, &set) {
                        cpus.push(cpu);
                    }
                }
                cpus
            };
            resolve_hybrid_core_partition(&allowed_cpus, p_ranges, &e_ranges, |cpu| {
                let path =
                    format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
                let raw = std::fs::read_to_string(path).ok()?;
                let ranges = parse_linux_cpulist_ranges(&raw)?;
                expand_cpulist_ranges(&ranges, libc::CPU_SETSIZE as usize)
            })
        })
        .as_ref()
}

/// Excludes the reserved canonical-execution physical P-core (both SMT siblings) from the
/// calling worker thread's Linux scheduler affinity on Intel hybrid hosts.
///
/// No-op on non-Linux targets, non-hybrid CPUs, hosts with fewer than two allowed physical
/// P-cores, or threads whose current mask has no CPUs outside the reserved core.
pub fn pin_current_thread_to_hybrid_workers() {
    #[cfg(target_os = "linux")]
    {
        let Some(part) = hybrid_core_partition() else {
            return;
        };
        // SAFETY: `cpu_set_t` is a plain bitmask POD struct; `sched_getaffinity(0, ...)`
        // populates it for the calling thread and returns `0` on success.
        #[allow(unsafe_code)]
        let saved = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return;
            }
            set
        };
        let current = cpu_set_to_vec(&saved);
        let Some(target) = select_hybrid_worker_cpus(&current, part) else {
            return;
        };
        let narrowed = vec_to_cpu_set(&target);
        // SAFETY: `narrowed` is a valid non-empty subset of `saved` for the calling thread.
        #[allow(unsafe_code)]
        unsafe {
            let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &narrowed);
        }
    }
}

/// Explicitly initializes the cached Linux Intel hybrid core partition from the calling
/// startup thread's affinity mask before thread pools narrow their own masks.
///
/// Call once during process startup before spawning Rayon/Tokio pools. No-op on non-Linux or
/// non-hybrid hosts.
pub fn init_hybrid_core_partition() {
    #[cfg(target_os = "linux")]
    {
        let _ = hybrid_core_partition();
    }
}

/// Coordinates exclusive ownership of the reserved canonical-execution physical P-core so two
/// concurrent sequential executors never pin onto the same single logical CPU; the second falls
/// back to the remaining allowed P-cores.
#[cfg(target_os = "linux")]
static RESERVED_EXEC_CORE_CLAIMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Selects the narrowed worker CPU mask excluding `part.reserved_physical_core`, returning
/// `None` if no CPUs would remain or none were excluded.
#[cfg(any(target_os = "linux", test))]
fn select_hybrid_worker_cpus(current: &[usize], part: &HybridCorePartition) -> Option<Vec<usize>> {
    let mut kept = Vec::new();
    let mut excluded = 0usize;
    for &cpu in current {
        if part.reserved_physical_core.contains(&cpu) {
            excluded += 1;
        } else {
            kept.push(cpu);
        }
    }
    if kept.is_empty() || excluded == 0 {
        None
    } else {
        Some(kept)
    }
}

/// Selects the narrowed E-core mask for background threads, falling back to
/// [`select_hybrid_worker_cpus`] when the caller has no eligible E-cores so background threads
/// still exclude the reserved canonical-execution physical core.
#[cfg(any(target_os = "linux", test))]
fn select_hybrid_e_core_or_worker_cpus(
    current: &[usize],
    part: &HybridCorePartition,
) -> Option<Vec<usize>> {
    let mut e_cpus = Vec::new();
    let mut non_e = 0usize;
    for &cpu in current {
        if cpulist_contains(&part.e_ranges, cpu) && !part.reserved_physical_core.contains(&cpu) {
            e_cpus.push(cpu);
        } else {
            non_e += 1;
        }
    }
    if !e_cpus.is_empty() {
        (non_e > 0).then_some(e_cpus)
    } else {
        select_hybrid_worker_cpus(current, part)
    }
}

/// Selects the fallback CPU mask for a secondary sequential executor that did not claim the
/// reserved physical P-core: prefers non-reserved P-cores, and if none are allowed falls back to
/// any non-reserved CPU (e.g. an E-core) so the reserved physical core is still excluded whenever
/// another CPU is available.
#[cfg(any(target_os = "linux", test))]
fn select_hybrid_exec_fallback_p_cpus(
    current: &[usize],
    p_ranges: &[(usize, usize)],
    part: &HybridCorePartition,
) -> Option<Vec<usize>> {
    let mut p_cpus = Vec::new();
    let mut non_reserved = Vec::new();
    let mut reserved_count = 0usize;
    let mut non_p_count = 0usize;
    for &cpu in current {
        let is_reserved = part.reserved_physical_core.contains(&cpu);
        if is_reserved {
            reserved_count += 1;
            non_p_count += 1;
        } else {
            non_reserved.push(cpu);
            if cpulist_contains(p_ranges, cpu) {
                p_cpus.push(cpu);
            } else {
                non_p_count += 1;
            }
        }
    }
    if !p_cpus.is_empty() {
        (non_p_count > 0).then_some(p_cpus)
    } else if reserved_count > 0 && !non_reserved.is_empty() {
        Some(non_reserved)
    } else {
        None
    }
}

/// Collects the CPU IDs currently set in `set`.
#[cfg(target_os = "linux")]
fn cpu_set_to_vec(set: &libc::cpu_set_t) -> Vec<usize> {
    let mut cpus = Vec::new();
    // SAFETY: `cpu < libc::CPU_SETSIZE as usize` for every iteration.
    #[allow(unsafe_code)]
    unsafe {
        for cpu in 0..(libc::CPU_SETSIZE as usize) {
            if libc::CPU_ISSET(cpu, set) {
                cpus.push(cpu);
            }
        }
    }
    cpus
}

/// Builds a Linux `cpu_set_t` from `cpus` (caller ensures every ID `< libc::CPU_SETSIZE`).
#[cfg(target_os = "linux")]
fn vec_to_cpu_set(cpus: &[usize]) -> libc::cpu_set_t {
    // SAFETY: `cpu_set_t` is a plain bitmask POD struct; `CPU_ZERO`/`CPU_SET` operate on
    // stack-local storage with bounded `cpu < libc::CPU_SETSIZE as usize`.
    #[allow(unsafe_code)]
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &cpu in cpus {
            if cpu < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(cpu, &mut set);
            }
        }
        set
    }
}

/// Restricts a non-critical background thread (e.g. deferred drops, inter-slot prewarmer) to
/// allowed E-cores on Intel hybrid Linux hosts so P-cores remain idle and cool for
/// `engine_newPayload`. If the calling thread has no allowed E-cores (e.g. a P-core-only
/// container mask), falls back to [`pin_current_thread_to_hybrid_workers`] so the reserved
/// physical execution core is still excluded.
///
/// No-op on non-Linux targets or non-hybrid CPUs.
pub fn pin_current_thread_to_hybrid_e_cores() {
    #[cfg(target_os = "linux")]
    {
        let Some(part) = hybrid_core_partition() else {
            return;
        };
        // SAFETY: `cpu_set_t` is a plain bitmask POD struct; `sched_getaffinity(0, ...)`
        // populates it for the calling thread and returns `0` on success.
        #[allow(unsafe_code)]
        let saved = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return;
            }
            set
        };
        let current = cpu_set_to_vec(&saved);
        let Some(target) = select_hybrid_e_core_or_worker_cpus(&current, part) else {
            return;
        };
        let narrowed = vec_to_cpu_set(&target);
        // SAFETY: `narrowed` is a valid non-empty subset of `saved` for the calling thread.
        #[allow(unsafe_code)]
        unsafe {
            let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &narrowed);
        }
    }
}

/// Same-thread RAII guard that temporarily restricts the calling thread's Linux scheduler
/// affinity to the dedicated canonical-execution P-core (when a hybrid core partition is active
/// and unclaimed) or to the intersection of its current affinity mask and the host's Intel hybrid
/// P-cores, restoring the previous mask on [`Drop`].
///
/// No-op on non-Linux targets, non-hybrid CPUs (AMD Ryzen/EPYC, Xeon), threads already restricted
/// to the target mask, threads pinned exclusively to E-cores, oversized kernel CPU masks, or
/// containers denying `sched_setaffinity`. Marked `!Send` so drop always restores the same OS
/// thread.
pub struct HybridPCorePinGuard {
    #[cfg(target_os = "linux")]
    saved: Option<libc::cpu_set_t>,
    #[cfg(target_os = "linux")]
    owns_exec_core: bool,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl HybridPCorePinGuard {
    /// Pins the current thread to its dedicated hybrid P-core (or remaining allowed hybrid P-cores
    /// if sibling topology is unavailable or another sequential executor currently holds the
    /// reserved core). Call only AFTER spawning any child worker threads so child threads do not
    /// inherit the narrower mask.
    pub fn enter() -> Self {
        #[cfg(target_os = "linux")]
        {
            let Some(p_ranges) = hybrid_p_core_ranges() else {
                return Self {
                    saved: None,
                    owns_exec_core: false,
                    _not_send: std::marker::PhantomData,
                };
            };
            // SAFETY: `cpu_set_t` is a plain bitmask POD struct; `sched_getaffinity(0, ...)`
            // populates it for the calling thread and returns `0` on success.
            #[allow(unsafe_code)]
            let saved = unsafe {
                let mut set: libc::cpu_set_t = std::mem::zeroed();
                if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0
                {
                    return Self {
                        saved: None,
                        owns_exec_core: false,
                        _not_send: std::marker::PhantomData,
                    };
                }
                set
            };
            // Prefer exclusive ownership of the dedicated logical CPU on the reserved physical
            // P-core (whose SMT siblings are excluded from all worker pools via
            // `pin_current_thread_to_hybrid_workers`). Any fallback path (whether because another
            // sequential executor holds the lease or because `exec_cpu` is outside `saved`)
            // excludes every sibling in `part.reserved_physical_core` so it never collides with
            // the reserved physical core.
            let partition = hybrid_core_partition();
            if let Some(part) = partition {
                // SAFETY: `part.exec_cpu < libc::CPU_SETSIZE as usize` is enforced when building
                // `HybridCorePartition`.
                #[allow(unsafe_code)]
                let exec_allowed = unsafe { libc::CPU_ISSET(part.exec_cpu, &saved) };
                if exec_allowed
                    && RESERVED_EXEC_CORE_CLAIMED
                        .compare_exchange(
                            false,
                            true,
                            std::sync::atomic::Ordering::AcqRel,
                            std::sync::atomic::Ordering::Acquire,
                        )
                        .is_ok()
                {
                    // SAFETY: `narrowed` holds a single allowed CPU from `saved`.
                    #[allow(unsafe_code)]
                    let applied = unsafe {
                        let mut narrowed: libc::cpu_set_t = std::mem::zeroed();
                        libc::CPU_ZERO(&mut narrowed);
                        libc::CPU_SET(part.exec_cpu, &mut narrowed);
                        libc::sched_setaffinity(
                            0,
                            std::mem::size_of::<libc::cpu_set_t>(),
                            &narrowed,
                        ) == 0
                    };
                    if applied {
                        return Self {
                            saved: Some(saved),
                            owns_exec_core: true,
                            _not_send: std::marker::PhantomData,
                        };
                    }
                    RESERVED_EXEC_CORE_CLAIMED.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            let current = cpu_set_to_vec(&saved);
            let target = if let Some(part) = partition {
                select_hybrid_exec_fallback_p_cpus(&current, p_ranges, part)
            } else {
                select_p_core_cpus(&current, p_ranges)
            };
            let Some(target) = target else {
                return Self {
                    saved: None,
                    owns_exec_core: false,
                    _not_send: std::marker::PhantomData,
                };
            };
            let narrowed = vec_to_cpu_set(&target);
            // SAFETY: `narrowed` is a valid non-empty subset of `saved` for the calling thread.
            #[allow(unsafe_code)]
            let applied = unsafe {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &narrowed) == 0
            };
            Self {
                saved: applied.then_some(saved),
                owns_exec_core: false,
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
                // SAFETY: `saved` is the original mask queried on this same thread (`!Send`).
                #[allow(unsafe_code)]
                unsafe {
                    let _ =
                        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &saved);
                }
            }
            if self.owns_exec_core {
                RESERVED_EXEC_CORE_CLAIMED.store(false, std::sync::atomic::Ordering::Release);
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

#[cfg(test)]
mod tests {
    use super::{
        HybridCorePartition, HybridPCorePinGuard, parse_linux_cpulist,
        parse_proc_cpus_allowed_list, pin_current_thread_to_hybrid_e_cores,
        pin_current_thread_to_hybrid_workers, resolve_hybrid_core_partition,
        resolve_hybrid_fast_cpus, select_hybrid_e_core_or_worker_cpus,
        select_hybrid_exec_fallback_p_cpus, select_hybrid_worker_cpus, select_p_core_cpus,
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

    #[test]
    fn select_p_core_cpus_handles_mixed_p_only_and_e_only() {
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
        // Smoke-test entering and dropping the RAII guard, and exercise worker/E-core helpers on
        // dedicated threads outside the guard so they observe the full process affinity mask.
        {
            let _guard = HybridPCorePinGuard::enter();
        }
        std::thread::spawn(pin_current_thread_to_hybrid_workers)
            .join()
            .unwrap();
        std::thread::spawn(pin_current_thread_to_hybrid_e_cores)
            .join()
            .unwrap();
    }

    #[test]
    fn resolve_hybrid_core_partition_reserves_one_physical_p_core_and_both_siblings() {
        // Intel 6P(0-11, SMT pairs (0,1),(2,3),...) + 8E(12-19) host.
        let all: Vec<usize> = (0..20).collect();
        let p_ranges = [(0, 11)];
        let e_ranges = [(12, 19)];
        let part = resolve_hybrid_core_partition(&all, &p_ranges, &e_ranges, |cpu| {
            let base = cpu & !1;
            Some(vec![base, base + 1])
        })
        .expect("6P+8E host must produce a partition");
        assert_eq!(
            part,
            HybridCorePartition {
                exec_cpu: 0,
                reserved_physical_core: vec![0, 1],
                e_ranges: vec![(12, 19)],
            }
        );

        // Narrower startup mask omitting sibling 1 still retains full SMT sibling list [0, 1]
        // so wider worker threads cannot land on the reserved physical core's sibling.
        let subset: Vec<usize> = vec![0, 2, 3, 12, 13];
        let sub_part = resolve_hybrid_core_partition(&subset, &p_ranges, &e_ranges, |cpu| {
            let base = cpu & !1;
            Some(vec![base, base + 1])
        })
        .expect("2+ physical P-core subset must produce a partition");
        assert_eq!(sub_part.exec_cpu, 0);
        assert_eq!(sub_part.reserved_physical_core, vec![0, 1]);

        // Worker mask excludes both SMT siblings [0, 1].
        assert_eq!(
            select_hybrid_worker_cpus(&all, &part),
            Some((2..20).collect())
        );
        // E-core mask selects E-cores when present, and falls back to worker mask (excluding
        // [0, 1]) when a container mask allows only P-cores (zero E-cores).
        assert_eq!(
            select_hybrid_e_core_or_worker_cpus(&all, &part),
            Some((12..20).collect())
        );
        assert_eq!(
            select_hybrid_e_core_or_worker_cpus(&[0, 1, 2, 3, 4, 5], &part),
            Some(vec![2, 3, 4, 5])
        );
        // Secondary sequential executor fallback excludes reserved SMT sibling 1 even when
        // exec_cpu 0 was not in the contender's mask ({1, 2, 12} -> {2}), and when no non-reserved
        // P-core is available falls back to remaining non-reserved CPUs ({1, 12} -> {12}).
        assert_eq!(
            select_hybrid_exec_fallback_p_cpus(&[1, 2, 12], &p_ranges, &part),
            Some(vec![2])
        );
        assert_eq!(
            select_hybrid_exec_fallback_p_cpus(&[1, 12], &p_ranges, &part),
            Some(vec![12])
        );

        // Single physical P-core (only siblings 0 and 1 allowed + E-cores): refuses to starve
        // workers of P-cores.
        let single_p: Vec<usize> = [0, 1, 12, 13, 14, 15].into();
        assert_eq!(
            resolve_hybrid_core_partition(&single_p, &p_ranges, &e_ranges, |_| Some(vec![0, 1])),
            None
        );

        // E-cores only: returns None.
        let e_only: Vec<usize> = (12..20).collect();
        assert_eq!(
            resolve_hybrid_core_partition(&e_only, &p_ranges, &e_ranges, |c| Some(vec![c])),
            None
        );

        // Unreadable topology: returns None (falls back to all allowed P-cores).
        assert_eq!(
            resolve_hybrid_core_partition(&all, &p_ranges, &e_ranges, |_| None),
            None
        );
    }
}
