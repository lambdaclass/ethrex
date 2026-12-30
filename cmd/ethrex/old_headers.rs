//! Moves old headers to compact files while the node runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ethrex_storage::{HEADERS_PER_ARCHIVE, Store};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const PAUSE: Duration = Duration::from_secs(60);

/// Every so many blocks, move the finalized headers that are old enough. After a sync these are nearly
/// all of them, which takes minutes. Blocks go on meanwhile.
pub async fn run(store: Store, cancel: CancellationToken) {
    let stop = Arc::new(AtomicBool::new(false));
    // Where the last attempt ended. A history with holes may have nothing to move.
    let mut tried = 0;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(PAUSE) => {}
        }
        // The checks of a downloaded state come first, as the node vouches for no block before.
        if store.verification_gate().is_closed() {
            continue;
        }
        let end = match store.old_headers_end() {
            Ok(Some(end)) if end >= tried + HEADERS_PER_ARCHIVE => end,
            Ok(_) => continue,
            Err(err) => {
                warn!("Could not look for old headers: {err}");
                continue;
            }
        };
        tried = end;
        let started = Instant::now();
        let mut job = tokio::task::spawn_blocking({
            let (store, stop) = (store.clone(), stop.clone());
            move || store.archive_headers(end, &stop)
        });
        let result = tokio::select! {
            result = &mut job => result,
            _ = cancel.cancelled() => {
                stop.store(true, Ordering::Relaxed);
                job.await
            }
        };
        match result {
            Ok(Ok(0)) => {}
            Ok(Ok(blocks)) => {
                info!(blocks, end, elapsed = ?started.elapsed(), "Moved old headers to a compact file")
            }
            // Nothing changed then. The next attempt is after some more blocks, or a restart.
            _ if cancel.is_cancelled() => {}
            Ok(Err(err)) => warn!("Could not move old headers to a compact file: {err}"),
            Err(err) => warn!("Moving old headers to a compact file failed: {err}"),
        }
    }
}
