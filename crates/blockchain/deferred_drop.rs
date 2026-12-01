//! Frees large per-block values off the block-import path.
//!
//! Once a block is executed and stored, the state its execution built up (every account
//! and storage slot it touched, the warmer's per-transaction results) is no longer needed,
//! but freeing it takes long enough to delay the answer the block was imported for. A
//! single background thread frees it instead.

use std::any::Any;
use std::sync::{OnceLock, mpsc};

/// How many values may wait to be freed. Bounded so a stalled thread cannot let them pile
/// up: with the queue full, the caller frees the value itself, as it would without this.
const QUEUE_CAPACITY: usize = 4;

type DeferredValue = Box<dyn Any + Send>;

/// The queue to the thread that frees deferred values; `None` if it could not be started.
/// One thread serves the whole process and lives as long as it does.
static QUEUE: OnceLock<Option<mpsc::SyncSender<DeferredValue>>> = OnceLock::new();

/// Hands `value` to the background thread to be freed there. The value must not need to
/// be freed at any particular time: it must hold no lock, file, database handle or other
/// resource someone may wait for, only memory. Frees it in place when the thread could
/// not be started or is behind.
pub(crate) fn drop_in_background<T: Send + 'static>(value: T) {
    let queue = QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<DeferredValue>(QUEUE_CAPACITY);
        std::thread::Builder::new()
            .name("deferred_drop".to_string())
            .spawn(move || {
                for value in receiver {
                    drop(value);
                }
            })
            .ok()
            .map(|_| sender)
    });
    if let Some(sender) = queue {
        // A full queue hands the value back inside the error, which frees it here.
        let _ = sender.try_send(Box::new(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    /// The queue is process-wide; one test filling it would make another's value be
    /// freed in place, so the tests take turns.
    static QUEUE_USERS: Mutex<()> = Mutex::new(());

    /// Reports the thread it is freed on.
    struct ReportsDrop(mpsc::Sender<std::thread::ThreadId>);

    impl Drop for ReportsDrop {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    #[test]
    fn frees_the_value_on_another_thread() {
        let _turn = QUEUE_USERS.lock().unwrap_or_else(|e| e.into_inner());
        // Block imports in other tests share the queue and may fill it for a moment, in
        // which case a value is freed in place; one attempt finding room is enough.
        for _ in 0..100 {
            let (sender, receiver) = mpsc::channel();
            drop_in_background(ReportsDrop(sender));
            let freed_on = receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the value is freed");
            if freed_on != std::thread::current().id() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no value was freed on the background thread");
    }

    #[test]
    fn frees_every_value_handed_over() {
        let _turn = QUEUE_USERS.lock().unwrap_or_else(|e| e.into_inner());
        let (sender, receiver) = mpsc::channel();
        let count = 4 * QUEUE_CAPACITY;
        for _ in 0..count {
            drop_in_background(ReportsDrop(sender.clone()));
        }
        drop(sender);
        // Each value is freed exactly once, on the background thread or, with the
        // queue full, right here.
        for _ in 0..count {
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("every value is freed");
        }
    }
}
