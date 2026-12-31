//! Loopback peers of tests that answer with wrong data.

use std::sync::{
    Arc, Mutex, PoisonError, Weak,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::{H256, U256, types::BlockHeader};

use crate::rlpx::snap::{AccountRange, StorageRanges};

/// What a peer does wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lie {
    /// Makes up headers from this block on.
    HeadersFrom(u64),
    /// Sends block 1 with another parent, and the blocks after it linked to that, but only once.
    WrongStartOnce,
    /// Sends no more than this many headers, which is allowed.
    FewHeaders(usize),
    Accounts,
    Storage,
}

/// How many wrong answers a peer has sent.
type WrongAnswers = Arc<AtomicUsize>;

static LIARS: Mutex<Vec<(Weak<Blockchain>, Lie, WrongAnswers)>> = Mutex::new(Vec::new());

/// Makes the peer with this `blockchain` do that from now on.
pub(crate) fn make_liar(blockchain: &Arc<Blockchain>, lie: Lie) -> WrongAnswers {
    let answers = WrongAnswers::default();
    LIARS.lock().unwrap_or_else(PoisonError::into_inner).push((
        Arc::downgrade(blockchain),
        lie,
        Arc::clone(&answers),
    ));
    answers
}

fn lie_of(blockchain: &Arc<Blockchain>) -> Option<(Lie, WrongAnswers)> {
    let liars = LIARS.lock().unwrap_or_else(PoisonError::into_inner);
    liars
        .iter()
        .find(|(liar, _, _)| std::ptr::eq(liar.as_ptr(), Arc::as_ptr(blockchain)))
        .map(|(_, lie, answers)| (*lie, Arc::clone(answers)))
}

/// Made up headers are linked to each other and to the real parent of the first one.
pub(crate) fn spoil_headers(blockchain: &Arc<Blockchain>, headers: &mut Vec<BlockHeader>) {
    let mut parent = None;
    let from = match lie_of(blockchain) {
        Some((Lie::HeadersFrom(from), answers)) => {
            answers.fetch_add(1, Ordering::Relaxed);
            from
        }
        Some((Lie::WrongStartOnce, answers))
            if headers.first().is_some_and(|header| header.number == 1)
                && answers.fetch_add(1, Ordering::Relaxed) == 0 =>
        {
            parent = Some(H256::repeat_byte(1));
            1
        }
        Some((Lie::FewHeaders(few), _)) => return headers.truncate(few),
        _ => return,
    };
    for header in headers.iter_mut().filter(|header| header.number >= from) {
        header.extra_data = Bytes::from_static(b"made up");
        header.parent_hash = parent.unwrap_or(header.parent_hash);
        header.hash = Default::default();
        parent = Some(header.hash());
    }
}

pub(crate) fn spoil_accounts(blockchain: &Arc<Blockchain>, range: &mut AccountRange) {
    if let Some((Lie::Accounts, answers)) = lie_of(blockchain)
        && let Some(unit) = range.accounts.first_mut()
    {
        unit.account.balance += U256::one();
        answers.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn spoil_storage(blockchain: &Arc<Blockchain>, ranges: &mut StorageRanges) {
    if let Some((Lie::Storage, answers)) = lie_of(blockchain)
        && let Some(slot) = ranges.slots.iter_mut().flatten().next()
    {
        slot.data += U256::one();
        answers.fetch_add(1, Ordering::Relaxed);
    }
}
