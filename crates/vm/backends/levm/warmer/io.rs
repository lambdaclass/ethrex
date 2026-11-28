use super::discovery::WarmMisses;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::{Address, H256};
use ethrex_levm::db::Database;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Threads reading state for warming. They wait on the disk rather than compute, so there
/// are far more of them than cores: a drive answers many reads at once, and each thread has
/// one in flight.
#[cfg(feature = "rayon")]
const WARM_IO_THREADS: usize = 64;

#[cfg(feature = "rayon")]
type WarmIoJob = Box<dyn FnOnce() + Send + 'static>;

/// Plain threads sleeping on a queue, rather than a rayon pool: idle rayon workers spin
/// looking for work, and with this many of them the spinning would take cores from
/// execution.
#[cfg(feature = "rayon")]
fn spawn_io_threads(name: &str, count: usize) -> Option<std::sync::mpsc::Sender<WarmIoJob>> {
    let (sender, receiver) = std::sync::mpsc::channel::<WarmIoJob>();
    let receiver = Arc::new(std::sync::Mutex::new(receiver));
    for i in 0..count {
        let receiver = receiver.clone();
        std::thread::Builder::new()
            .name(format!("{name}-{i}"))
            .spawn(move || {
                loop {
                    let job = match receiver.lock() {
                        Ok(receiver) => receiver.recv(),
                        Err(_) => return,
                    };
                    let Ok(job) = job else { return };
                    // A failed read only leaves a key cold; keep the thread.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .ok()?;
    }
    Some(sender)
}

/// Queue for the reads warming waits on (discovery fetches).
#[cfg(feature = "rayon")]
fn warm_io_queue() -> Option<&'static std::sync::mpsc::Sender<WarmIoJob>> {
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::Sender<WarmIoJob>>> =
        std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| spawn_io_threads("warm-io", WARM_IO_THREADS))
        .as_ref()
}

/// Threads for warming nobody waits on, such as trie paths. Kept apart from
/// [`warm_io_queue`] so its large batches never sit ahead of a discovery fetch.
#[cfg(feature = "rayon")]
const BACKGROUND_IO_THREADS: usize = 16;

#[cfg(feature = "rayon")]
fn background_io_queue() -> Option<&'static std::sync::mpsc::Sender<WarmIoJob>> {
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::Sender<WarmIoJob>>> =
        std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| spawn_io_threads("warm-bg", BACKGROUND_IO_THREADS))
        .as_ref()
}

/// Runs `task` on the warming I/O threads without waiting for it: for cache warming whose
/// result nobody waits on, such as reading the trie paths a block will write.
#[cfg(feature = "rayon")]
pub fn spawn_warm_io(task: impl FnOnce() + Send + 'static) {
    let job: WarmIoJob = Box::new(task);
    if let Some(queue) = background_io_queue().or_else(warm_io_queue)
        && let Err(std::sync::mpsc::SendError(job)) = queue.send(job)
    {
        job();
    }
}

/// Counts outstanding warming reads; the last one to finish (or unwind) wakes the waiter.
#[cfg(feature = "rayon")]
struct WarmIoLatch {
    pending: std::sync::Mutex<usize>,
    done: std::sync::Condvar,
}

#[cfg(feature = "rayon")]
struct WarmIoLatchGuard(Arc<WarmIoLatch>);

#[cfg(feature = "rayon")]
impl Drop for WarmIoLatchGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.0.pending.lock() {
            *pending = pending.saturating_sub(1);
            if *pending == 0 {
                self.0.done.notify_all();
            }
        }
    }
}

/// Called with the storage slots and accounts a warming unit wrote, as it finishes.
#[cfg(feature = "rayon")]
pub type WarmWritesSink<'a> = &'a (dyn Fn(Vec<(Address, H256)>, Vec<Address>) + Sync);

/// The slots and accounts whose values a warming run changed from the parent state.
#[cfg(feature = "rayon")]
pub(super) fn speculative_writes(db: &GeneralizedDatabase) -> (Vec<(Address, H256)>, Vec<Address>) {
    let mut slots = Vec::new();
    let mut accounts = Vec::new();
    for (address, account) in db.current_accounts_state.iter() {
        if account.is_unmodified() {
            continue;
        }
        let initial = db.initial_accounts_state.get(address);
        let written_before = slots.len();
        for (key, value) in &account.storage {
            if initial.and_then(|initial| initial.storage.get(key)) != Some(value) {
                slots.push((*address, *key));
            }
        }
        let info_changed = initial.is_none_or(|initial| {
            initial.info.balance != account.info.balance
                || initial.info.nonce != account.info.nonce
                || initial.info.code_hash != account.info.code_hash
        });
        if info_changed || slots.len() > written_before {
            accounts.push(*address);
        }
    }
    (slots, accounts)
}

#[cfg(feature = "rayon")]
enum WarmKey {
    Account(Address),
    Slot(Address, H256),
    Code(H256),
    CodeLength(H256),
}

/// Share of recent warming reads that went to the disk, in parts per million: a moving average
/// that starts at all of them, so a node assumes its store is cold until reads say otherwise.
#[cfg(feature = "rayon")]
static DISK_READ_SHARE_PPM: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1_000_000);

/// Read time above which a read is taken to have gone to the disk rather than to memory.
#[cfg(feature = "rayon")]
const DISK_READ_NANOS: u128 = 50_000;

/// Share of disk reads above which warming runs discovery passes.
#[cfg(feature = "rayon")]
const COLD_STORE_SHARE_PPM: u64 = 50_000;

#[cfg(feature = "rayon")]
fn record_read_latency(elapsed: std::time::Duration) {
    let sample = if elapsed.as_nanos() > DISK_READ_NANOS {
        1_000_000
    } else {
        0
    };
    let _ = DISK_READ_SHARE_PPM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
        Some(share - share / 64 + sample / 64)
    });
}

/// Whether warming reads have lately been going to the disk, which is when discovery passes
/// pay for rerunning transactions.
#[cfg(feature = "rayon")]
pub(super) fn store_reads_are_cold() -> bool {
    DISK_READ_SHARE_PPM.load(Ordering::Relaxed) > COLD_STORE_SHARE_PPM
}

#[cfg(feature = "rayon")]
fn read_warm_key(store: &Arc<dyn Database>, key: WarmKey) {
    match key {
        WarmKey::Account(address) => {
            // A transaction reads an account's code right after the account when it
            // calls it; fetching both here saves a pass per call level.
            if let Ok(state) = store.get_account_state(address)
                && state.code_hash != *EMPTY_KECCAK_HASH
            {
                let _ = store.get_account_code(state.code_hash);
            }
        }
        WarmKey::Slot(address, slot) => {
            let _ = store.get_storage_value(address, slot);
        }
        WarmKey::Code(hash) => {
            let _ = store.get_account_code(hash);
        }
        WarmKey::CodeLength(hash) => {
            let _ = store.get_code_metadata(hash);
        }
    }
}

/// Reads every missed key through `store`, which keeps what it reads, one read in flight per
/// I/O thread. Errors are dropped: a key that fails here is read again by whoever needs it.
#[cfg(feature = "rayon")]
pub(super) fn fetch_misses(store: &Arc<dyn Database>, misses: WarmMisses) {
    let keys: Vec<WarmKey> = misses
        .accounts
        .into_iter()
        .map(WarmKey::Account)
        .chain(misses.slots.into_iter().map(|(a, k)| WarmKey::Slot(a, k)))
        .chain(misses.codes.into_iter().map(WarmKey::Code))
        .chain(misses.code_lengths.into_iter().map(WarmKey::CodeLength))
        .collect();
    let read = |store: &Arc<dyn Database>, key: WarmKey| {
        let start = std::time::Instant::now();
        read_warm_key(store, key);
        record_read_latency(start.elapsed());
    };
    let Some(queue) = warm_io_queue() else {
        keys.into_iter().for_each(|key| read(store, key));
        return;
    };
    let latch = Arc::new(WarmIoLatch {
        pending: std::sync::Mutex::new(keys.len()),
        done: std::sync::Condvar::new(),
    });
    for key in keys {
        let store = store.clone();
        let guard = WarmIoLatchGuard(latch.clone());
        let job: WarmIoJob = Box::new(move || {
            let _guard = guard;
            read(&store, key);
        });
        if let Err(std::sync::mpsc::SendError(job)) = queue.send(job) {
            job();
        }
    }
    if let Ok(mut pending) = latch.pending.lock() {
        while *pending > 0 {
            match latch.done.wait(pending) {
                Ok(next) => pending = next,
                Err(_) => return,
            }
        }
    }
}
