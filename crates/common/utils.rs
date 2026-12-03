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

#[cfg(test)]
mod tests {
    use super::{parse_linux_cpulist, parse_proc_cpus_allowed_list, resolve_hybrid_fast_cpus};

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
}
