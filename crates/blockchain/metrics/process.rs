use prometheus::{Encoder, IntGauge, Registry, TextEncoder};
use std::{
    fs, io,
    path::Path,
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::MetricsError;

pub static METRICS_PROCESS: LazyLock<MetricsProcess> = LazyLock::new(MetricsProcess::default);

/// Default interval between background datadir size scans.
pub const DATADIR_SIZE_SAMPLE_INTERVAL: Duration = Duration::from_secs(300);

/// Sentinel indicating that no datadir size sample has succeeded yet.
/// Valid samples are clamped to `i64::MAX as u64`, which is strictly less than `u64::MAX`.
const DATADIR_SIZE_UNSET: u64 = u64::MAX;

#[derive(Debug)]
pub struct MetricsProcess {
    datadir_size_bytes: AtomicU64,
}

impl Default for MetricsProcess {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsProcess {
    pub fn new() -> Self {
        Self {
            datadir_size_bytes: AtomicU64::new(DATADIR_SIZE_UNSET),
        }
    }

    /// Publishes the latest successfully sampled datadir size in bytes.
    pub fn set_datadir_size_bytes(&self, size: u64) {
        let clamped = size.min(i64::MAX as u64);
        self.datadir_size_bytes.store(clamped, Ordering::Release);
    }

    /// Returns the last successfully sampled datadir size, or `None` until the first scan succeeds.
    pub fn datadir_size_bytes(&self) -> Option<u64> {
        let raw = self.datadir_size_bytes.load(Ordering::Acquire);
        (raw != DATADIR_SIZE_UNSET).then_some(raw)
    }

    pub fn gather_metrics(&self) -> Result<String, MetricsError> {
        let r = Registry::new();

        if let Some(size) = self.datadir_size_bytes() {
            let gauge = IntGauge::new(
                "datadir_size_bytes",
                "Total size in bytes consumed by the configured datadir.",
            )
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            gauge.set(size as i64);
            r.register(Box::new(gauge))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        }

        let encoder = TextEncoder::new();
        let metric_families = r.gather();

        let mut buffer = Vec::new();
        encoder
            .encode(&metric_families, &mut buffer)
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;

        let res = String::from_utf8(buffer)?;
        Ok(res)
    }
}

/// Runs a single non-overlapping background loop that samples `datadir` via `spawn_blocking`
/// immediately at startup and then every `interval` until `shutdown` resolves.
///
/// The gauge remains omitted until the first scan succeeds, and transient scan errors or panics
/// retain the last good value. On shutdown during an active scan, cooperatively signals
/// `cancelled` and waits for the blocking walk to exit so the tracked task never detaches a
/// lingering filesystem traversal.
#[cfg(feature = "api")]
pub async fn run_datadir_size_sampler<S, Fut>(
    metrics: &MetricsProcess,
    datadir: std::path::PathBuf,
    interval: Duration,
    shutdown: Fut,
    scanner: S,
) where
    S: Fn(&Path, &AtomicBool) -> io::Result<u64> + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let scanner = std::sync::Arc::new(scanner);
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => return,
            _ = std::future::ready(()) => {}
        }

        let path = datadir.clone();
        let scan = std::sync::Arc::clone(&scanner);
        let scan_cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let scan_cancelled_blocking = std::sync::Arc::clone(&scan_cancelled);
        let mut scan_handle = tokio::task::spawn_blocking(move || {
            ethrex_common::utils::new_payload_priority_fence()
                .wait_until_idle_or_cancel(&scan_cancelled_blocking);
            if scan_cancelled_blocking.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            scan(&path, &scan_cancelled_blocking)
        });

        let result = tokio::select! {
            biased;
            _ = &mut shutdown => {
                // Signal cooperative cancellation and drain the active walk before returning
                // so the TaskTracker accurately reflects completion of the blocking job.
                scan_cancelled.store(true, Ordering::Release);
                let _ = scan_handle.await;
                return;
            }
            res = &mut scan_handle => res,
        };

        match result {
            Ok(Ok(size)) => metrics.set_datadir_size_bytes(size),
            Ok(Err(err))
                if err.kind() == io::ErrorKind::Interrupted
                    && scan_cancelled.load(Ordering::Acquire) =>
            {
                return;
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    path = %datadir.display(),
                    %err,
                    "Failed to sample datadir size; retaining previous value"
                );
            }
            Err(err) => {
                tracing::warn!(
                    path = %datadir.display(),
                    %err,
                    "Datadir size sampler task panicked; retaining previous value"
                );
            }
        }

        tokio::select! {
            biased;
            _ = &mut shutdown => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(unix)]
fn same_dir_identity(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.is_dir() && b.is_dir() && a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_dir_identity(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    if !a.is_dir() || !b.is_dir() {
        return false;
    }
    match (a.created(), b.created()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        // When root identity cannot be verified on a non-Unix filesystem, fail closed
        // so an unverified replacement never overwrites the cached last-good gauge.
        _ => false,
    }
}

/// Computes the total size in bytes of all files under `root`.
///
/// Follows a symlink at `root` itself (in case `--datadir` points through a symlink),
/// does not follow internal symlinks (`DirEntry::metadata` uses `lstat`), and ignores
/// `NotFound` races on subdirectories or files deleted concurrently during RocksDB
/// compaction or WAL rotation. A non-directory `root` returns `Err(NotADirectory)` and
/// a missing or replaced `root` returns `Err(NotFound)`.
pub fn directory_size(root: &Path) -> io::Result<u64> {
    let never = AtomicBool::new(false);
    directory_size_cancellable(root, &never)
}

/// Like [`directory_size`], checking `cancelled` cooperatively during traversal and
/// verifying before returning that `root` still exists as a directory with the same
/// identity (so a vanished, replaced, or non-directory datadir never overwrites the
/// last-good gauge with a partial or bogus sum).
pub fn directory_size_cancellable(root: &Path, cancelled: &AtomicBool) -> io::Result<u64> {
    directory_size_cancellable_inner(root, cancelled, |_| {})
}

fn directory_size_cancellable_inner<F>(
    root: &Path,
    cancelled: &AtomicBool,
    mut on_dir_visited: F,
) -> io::Result<u64>
where
    F: FnMut(&Path),
{
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "datadir size scan cancelled",
        ));
    }

    let root_meta = fs::metadata(root)?;
    if !root_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "datadir root is not a directory",
        ));
    }

    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(path) = stack.pop() {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "datadir size scan cancelled",
            ));
        }

        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound && path != root => continue,
            Err(err) => return Err(err),
        };

        for (idx, entry) in entries.enumerate() {
            if idx.is_multiple_of(64) && cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "datadir size scan cancelled",
                ));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };

            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(metadata.len());
            }
        }
        on_dir_visited(&path);
    }

    // Re-verify root still exists as a directory with the same identity before publishing so a root
    // deleted or replaced mid-scan does not publish a partial total.
    let post_meta = fs::metadata(root)?;
    if !post_meta.is_dir() || !same_dir_identity(&root_meta, &post_meta) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "datadir root disappeared or changed during scan",
        ));
    }

    Ok(total)
}

#[cfg(all(test, feature = "api"))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;

    #[tokio::test]
    async fn scrapes_return_promptly_while_scan_is_blocked_without_overlapping() {
        let metrics = Arc::new(MetricsProcess::new());
        let scan_started = Arc::new(Notify::new());
        let release_scan = Arc::new(Barrier::new(2));
        let scan_calls = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(Notify::new());

        let metrics_task = Arc::clone(&metrics);
        let scan_started_clone = Arc::clone(&scan_started);
        let release_scan_clone = Arc::clone(&release_scan);
        let scan_calls_clone = Arc::clone(&scan_calls);
        let shutdown_clone = Arc::clone(&shutdown);

        let handle = tokio::spawn(async move {
            run_datadir_size_sampler(
                &metrics_task,
                PathBuf::from("/fake/datadir"),
                Duration::from_secs(60),
                shutdown_clone.notified(),
                move |_path, _cancelled| {
                    scan_calls_clone.fetch_add(1, Ordering::SeqCst);
                    scan_started_clone.notify_one();
                    release_scan_clone.wait();
                    Ok(12_345)
                },
            )
            .await;
        });

        scan_started.notified().await;

        // While the initial blocking scan is stalled, repeated scrapes must return promptly,
        // omit the unset gauge, and never launch additional scans.
        for _ in 0..5 {
            let output = metrics.gather_metrics().expect("gather_metrics");
            assert!(
                !output.contains("datadir_size_bytes"),
                "gauge must be omitted before first success; got: {output}"
            );
        }
        assert_eq!(scan_calls.load(Ordering::SeqCst), 1);

        // Unblock the first scan and wait for publication.
        release_scan.wait();
        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.datadir_size_bytes().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first scan should publish");

        let output = metrics.gather_metrics().expect("gather_metrics");
        assert!(
            output.contains("datadir_size_bytes 12345"),
            "expected published gauge, got: {output}"
        );
        assert_eq!(scan_calls.load(Ordering::SeqCst), 1);

        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("sampler should shut down promptly")
            .expect("sampler task should not panic");
    }

    #[tokio::test]
    async fn shutdown_cooperatively_cancels_and_drains_active_scan() {
        let metrics = Arc::new(MetricsProcess::new());
        let scan_started = Arc::new(Notify::new());
        let scan_exited = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(Notify::new());

        let metrics_task = Arc::clone(&metrics);
        let scan_started_clone = Arc::clone(&scan_started);
        let scan_exited_clone = Arc::clone(&scan_exited);
        let shutdown_clone = Arc::clone(&shutdown);

        let handle = tokio::spawn(async move {
            run_datadir_size_sampler(
                &metrics_task,
                PathBuf::from("/fake/datadir"),
                Duration::from_secs(60),
                shutdown_clone.notified(),
                move |_path, cancelled| {
                    scan_started_clone.notify_one();
                    while !cancelled.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    scan_exited_clone.store(true, Ordering::Release);
                    Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
                },
            )
            .await;
        });

        scan_started.notified().await;
        shutdown.notify_one();

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("sampler should drain cancelled scan promptly")
            .expect("sampler task should not panic");

        assert!(
            scan_exited.load(Ordering::Acquire),
            "sampler must wait for the cooperatively cancelled scan to exit before returning"
        );
        assert_eq!(metrics.datadir_size_bytes(), None);
    }

    #[tokio::test]
    async fn sampler_preserves_last_good_on_error_and_refreshes() {
        let metrics = Arc::new(MetricsProcess::new());
        let shutdown = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let done_four = Arc::new(Notify::new());

        let metrics_task = Arc::clone(&metrics);
        let shutdown_clone = Arc::clone(&shutdown);
        let calls_clone = Arc::clone(&calls);
        let done_four_clone = Arc::clone(&done_four);

        let handle = tokio::spawn(async move {
            run_datadir_size_sampler(
                &metrics_task,
                PathBuf::from("/fake/datadir"),
                Duration::from_millis(15),
                shutdown_clone.notified(),
                move |_path, _cancelled| {
                    let n = calls_clone.fetch_add(1, Ordering::SeqCst);
                    match n {
                        // Initial failure -> gauge stays omitted
                        0 => Err(io::Error::other("transient initial error")),
                        // First success -> publishes 100
                        1 => Ok(100),
                        // Transient failure -> keeps 100
                        2 => Err(io::Error::other("transient mid-run error")),
                        // Next refresh -> updates to 250
                        3 => {
                            done_four_clone.notify_one();
                            Ok(250)
                        }
                        _ => Ok(250),
                    }
                },
            )
            .await;
        });

        tokio::time::timeout(Duration::from_secs(2), done_four.notified())
            .await
            .expect("should reach 4th scan");

        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.datadir_size_bytes() != Some(250) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("should observe refreshed value");

        let output = metrics.gather_metrics().expect("gather_metrics");
        assert!(output.contains("datadir_size_bytes 250"));

        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("sampler should exit cleanly")
            .expect("sampler task should not panic");
    }

    #[tokio::test]
    async fn sampler_preserves_last_good_value_across_failure_synchronously() {
        let metrics = Arc::new(MetricsProcess::new());
        let shutdown = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let after_second = Arc::new(Notify::new());

        let metrics_task = Arc::clone(&metrics);
        let shutdown_clone = Arc::clone(&shutdown);
        let calls_clone = Arc::clone(&calls);
        let after_second_clone = Arc::clone(&after_second);

        let handle = tokio::spawn(async move {
            run_datadir_size_sampler(
                &metrics_task,
                PathBuf::from("/fake/datadir"),
                Duration::from_millis(15),
                shutdown_clone.notified(),
                move |_path, _cancelled| {
                    let n = calls_clone.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Ok(777)
                    } else {
                        if n == 1 {
                            after_second_clone.notify_one();
                        }
                        Err(io::Error::other("disk error"))
                    }
                },
            )
            .await;
        });

        tokio::time::timeout(Duration::from_secs(2), after_second.notified())
            .await
            .expect("second scan should run");
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(metrics.datadir_size_bytes(), Some(777));
        let output = metrics.gather_metrics().expect("gather_metrics");
        assert!(output.contains("datadir_size_bytes 777"));

        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("sampler should exit cleanly")
            .expect("sampler task should not panic");
    }

    #[test]
    fn directory_size_sums_nested_files_and_handles_missing_root() {
        let unique = format!(
            "ethrex_metrics_dir_size_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let nested = root.join("sub");
        fs::create_dir_all(&nested).expect("create test dirs");
        fs::write(root.join("a.bin"), vec![1u8; 128]).expect("write a.bin");
        fs::write(nested.join("b.bin"), vec![2u8; 256]).expect("write b.bin");

        let size = directory_size(&root).expect("directory_size");
        assert_eq!(size, 384);

        // Removing a file updates the measured size.
        fs::remove_file(nested.join("b.bin")).expect("remove b.bin");
        assert_eq!(directory_size(&root).expect("directory_size"), 128);

        // Removing the root returns NotFound instead of silently reporting 0.
        fs::remove_dir_all(&root).expect("cleanup root");
        let err = directory_size(&root).expect_err("missing root must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn directory_size_cancellable_aborts_when_cancelled() {
        let unique = format!(
            "ethrex_metrics_cancel_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        fs::create_dir_all(&root).expect("create test dir");
        fs::write(root.join("a.bin"), vec![1u8; 64]).expect("write a.bin");

        let cancelled = AtomicBool::new(true);
        let err = directory_size_cancellable(&root, &cancelled)
            .expect_err("cancelled scan must return Interrupted");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_size_rejects_regular_file_and_detects_root_replaced_mid_traversal() {
        let unique = format!(
            "ethrex_metrics_root_replace_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let base = std::env::temp_dir().join(unique);
        let root = base.join("datadir");
        let relocated = base.join("datadir_old");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("create dirs");
        fs::write(root.join("a.bin"), [1u8; 64]).expect("write a");
        fs::write(sub.join("b.bin"), [2u8; 128]).expect("write b");

        // Regular file passed as datadir root must be rejected (never replaces last-good total).
        let file_path = base.join("not_a_dir.bin");
        fs::write(&file_path, [9u8; 32]).expect("write file");
        let err = directory_size(&file_path).expect_err("regular file root must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotADirectory);

        // Replace `root` with a brand-new empty directory DURING traversal (after root is read
        // and `sub` is queued, before `sub` is visited): walker must return NotFound instead
        // of publishing the partial sum (64 bytes).
        let replaced = AtomicBool::new(false);
        let never = AtomicBool::new(false);
        let err = directory_size_cancellable_inner(&root, &never, |visited| {
            if visited == root && !replaced.swap(true, Ordering::SeqCst) {
                fs::rename(&root, &relocated).expect("rename original root");
                fs::create_dir(&root).expect("create replacement root");
            }
        })
        .expect_err("mid-traversal root replacement must fail instead of returning partial sum");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Also verify removing root completely mid-traversal returns NotFound.
        fs::remove_dir_all(&root).expect("remove replacement root");
        fs::rename(&relocated, &root).expect("restore root");
        let removed = AtomicBool::new(false);
        let err = directory_size_cancellable_inner(&root, &never, |visited| {
            if visited == root && !removed.swap(true, Ordering::SeqCst) {
                fs::remove_dir_all(&root).expect("remove root mid-scan");
            }
        })
        .expect_err("mid-traversal root deletion must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn directory_size_tolerates_concurrent_file_deletions() {
        let unique = format!(
            "ethrex_metrics_race_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let sub = root.join("churn");
        fs::create_dir_all(&sub).expect("create dirs");
        fs::write(root.join("steady.bin"), vec![0u8; 64]).expect("write steady");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let churner = std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop_clone.load(Ordering::Relaxed) {
                let p = sub.join(format!("f_{i}.sst"));
                let _ = fs::write(&p, [0u8; 32]);
                let _ = fs::remove_file(&p);
                i = i.wrapping_add(1);
            }
        });

        for _ in 0..50 {
            let size = directory_size(&root).expect("directory_size should tolerate NotFound");
            assert!(size >= 64, "steady file must be counted; got {size}");
        }

        stop.store(true, Ordering::Relaxed);
        churner.join().expect("join churner");
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sampler_retries_after_transient_interrupted_error() {
        let metrics = Arc::new(MetricsProcess::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_scan = Arc::clone(&calls);
        let cancel = Arc::new(tokio::sync::Notify::new());
        let cancel_for_task = Arc::clone(&cancel);
        let metrics_for_task = Arc::clone(&metrics);

        let handle = tokio::spawn(async move {
            run_datadir_size_sampler(
                &metrics_for_task,
                PathBuf::from("/unused/transient-eintr"),
                Duration::from_millis(10),
                cancel_for_task.notified(),
                move |_path, _cancelled| {
                    let n = calls_for_scan.fetch_add(1, Ordering::SeqCst);
                    match n {
                        0 => Ok(4096),
                        1 => Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "transient EINTR",
                        )),
                        _ => Ok(8192),
                    }
                },
            )
            .await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "sampler must continue retrying after a transient Interrupted error"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(metrics.datadir_size_bytes(), Some(8192));

        cancel.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("sampler exits on shutdown")
            .expect("sampler task must not panic");
    }
}
