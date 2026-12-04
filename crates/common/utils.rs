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
#[cfg(test)]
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

/// Same-thread RAII guard that temporarily restricts the calling thread's Linux scheduler
/// affinity to the intersection of its current affinity mask and the host's Intel hybrid P-cores,
/// restoring the previous mask on [`Drop`].
///
/// No-op on non-Linux targets, non-hybrid CPUs (AMD Ryzen/EPYC, Xeon), threads already restricted
/// to P-cores, threads pinned exclusively to E-cores, oversized kernel CPU masks, or containers
/// denying `sched_setaffinity`. Marked `!Send` so drop always restores the same OS thread.
pub struct HybridPCorePinGuard {
    #[cfg(target_os = "linux")]
    saved: Option<libc::cpu_set_t>,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl HybridPCorePinGuard {
    /// Pins the current thread to its allowed hybrid P-cores if both P-cores and E-cores are
    /// currently permitted. Call only AFTER spawning any child worker threads so child threads
    /// do not inherit the narrower mask.
    pub fn enter() -> Self {
        #[cfg(target_os = "linux")]
        {
            let Some(p_ranges) = hybrid_p_core_ranges() else {
                return Self {
                    saved: None,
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
                        _not_send: std::marker::PhantomData,
                    };
                }
                set
            };
            // SAFETY: `CPU_ZERO`, `CPU_ISSET`, and `CPU_SET` operate on stack-local `cpu_set_t`
            // with `cpu < libc::CPU_SETSIZE as usize`.
            #[allow(unsafe_code)]
            let (narrowed, p_count, non_p_count) = unsafe {
                let mut narrowed: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_ZERO(&mut narrowed);
                let mut p_count = 0usize;
                let mut non_p_count = 0usize;
                for cpu in 0..(libc::CPU_SETSIZE as usize) {
                    if libc::CPU_ISSET(cpu, &saved) {
                        if cpulist_contains(p_ranges, cpu) {
                            libc::CPU_SET(cpu, &mut narrowed);
                            p_count += 1;
                        } else {
                            non_p_count += 1;
                        }
                    }
                }
                (narrowed, p_count, non_p_count)
            };
            if p_count == 0 || non_p_count == 0 {
                return Self {
                    saved: None,
                    _not_send: std::marker::PhantomData,
                };
            }
            // SAFETY: `narrowed` is a valid non-empty subset of `saved` for the calling thread.
            #[allow(unsafe_code)]
            let applied = unsafe {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &narrowed) == 0
            };
            Self {
                saved: applied.then_some(saved),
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
        if let Some(saved) = self.saved {
            // SAFETY: `saved` is the original mask queried on this same thread (`!Send`).
            #[allow(unsafe_code)]
            unsafe {
                let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &saved);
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
        HybridPCorePinGuard, parse_linux_cpulist, parse_proc_cpus_allowed_list,
        resolve_hybrid_fast_cpus, select_p_core_cpus,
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
        // Smoke-test entering and dropping the RAII guard on the host OS.
        let _guard = HybridPCorePinGuard::enter();
    }
}
