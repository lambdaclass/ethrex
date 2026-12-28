//! Work on many pools at once.

use crate::QuoteError;
use std::sync::Mutex;
use tracing::dispatcher;

/// Pools worked on at once.
const THREADS: usize = 8;

/// Does something with each item, and gives what came out in the order of the items. Each thread
/// takes the next item left, as some take a hundred times longer than others: put those first.
/// `tools` makes what a thread needs for all its items.
pub(crate) fn each<T: Send, W, R: Send>(
    items: Vec<T>,
    tools: impl Fn() -> Result<W, QuoteError> + Sync,
    work: impl Fn(&mut W, T) -> Result<R, QuoteError> + Sync,
) -> Result<Vec<R>, QuoteError> {
    let threads = THREADS.min(items.len());
    if threads <= 1 {
        let mut tools = tools()?;
        let done = items.into_iter().map(|item| work(&mut tools, item));
        return done.collect();
    }
    // Threads do not take over where this one logs to, which can be nowhere.
    let logs = dispatcher::get_default(Clone::clone);
    let count = items.len();
    let queue = Mutex::new(items.into_iter().enumerate());
    let next = || queue.lock().unwrap_or_else(|e| e.into_inner()).next();
    let thread = || {
        dispatcher::with_default(&logs, || {
            let mut tools = tools()?;
            let mut done = Vec::new();
            while let Some((place, item)) = next() {
                done.push((place, work(&mut tools, item)?));
            }
            Ok::<_, QuoteError>(done)
        })
    };
    let mut done = Vec::with_capacity(count);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(thread)).collect();
        // All of them, or the scope panics in turn for those that did.
        let ended: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        for thread in ended {
            done.extend(thread.map_err(|_| QuoteError::Panicked)??);
        }
        Ok::<_, QuoteError>(())
    })?;
    done.sort_unstable_by_key(|(place, _)| *place);
    Ok(done.into_iter().map(|(_, result)| result).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::Address;

    #[test]
    fn keeps_the_order_and_tells_of_errors() {
        let none = || Ok::<_, QuoteError>(());
        let squares: Vec<u64> =
            each((0..100).collect(), none, |_: &mut (), n: u64| Ok(n * n)).unwrap();
        assert_eq!(squares, (0..100).map(|n| n * n).collect::<Vec<_>>());
        let nothing: Vec<u64> = each(vec![], none, |_: &mut (), n: u64| Ok(n)).unwrap();
        assert!(nothing.is_empty());
        let odd = |_: &mut (), n: u64| match n {
            70 => Err(QuoteError::Inconsistent(Address::zero())),
            _ => Ok(n),
        };
        assert!(each((0..100).collect(), none, odd).is_err());
        let panics = |_: &mut (), _: u64| -> Result<(), _> { panic!("as it should") };
        let ended = each((0..100).collect(), none, panics);
        assert!(matches!(ended, Err(QuoteError::Panicked)));
    }
}
