//! Loopback peers of tests that answer with wrong data.

use std::sync::{
    Arc, Mutex, PoisonError, Weak,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::{U256, types::BlockHeader};

use crate::rlpx::snap::{AccountRange, StorageRanges};

/// What a peer lies about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Lie {
    #[default]
    Headers,
    Accounts,
    AccountsAndStorage,
}

/// Wrong answers that a peer has sent.
#[derive(Debug, Default)]
pub(crate) struct WrongAnswers {
    about: Lie,
    pub(crate) headers: AtomicUsize,
    pub(crate) accounts: AtomicUsize,
    pub(crate) storage: AtomicUsize,
}

static LIARS: Mutex<Vec<(Weak<Blockchain>, Arc<WrongAnswers>)>> = Mutex::new(Vec::new());

/// Makes the peer with this `blockchain` answer every request for what it lies about with wrong data.
pub(crate) fn make_liar(blockchain: &Arc<Blockchain>, about: Lie) -> Arc<WrongAnswers> {
    let answers = Arc::new(WrongAnswers {
        about,
        ..Default::default()
    });
    LIARS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((Arc::downgrade(blockchain), Arc::clone(&answers)));
    answers
}

fn answers_of(blockchain: &Arc<Blockchain>, about: &[Lie]) -> Option<Arc<WrongAnswers>> {
    let liars = LIARS.lock().unwrap_or_else(PoisonError::into_inner);
    liars
        .iter()
        .find(|(liar, answers)| {
            about.contains(&answers.about) && std::ptr::eq(liar.as_ptr(), Arc::as_ptr(blockchain))
        })
        .map(|(_, answers)| Arc::clone(answers))
}

/// Made up headers, which are linked to each other and to the real parent of the first one.
pub(crate) fn spoil_headers(blockchain: &Arc<Blockchain>, headers: &mut [BlockHeader]) {
    let Some(answers) = answers_of(blockchain, &[Lie::Headers]) else {
        return;
    };
    let mut parent = None;
    for header in headers.iter_mut() {
        header.extra_data = Bytes::from_static(b"made up");
        header.parent_hash = parent.unwrap_or(header.parent_hash);
        header.hash = Default::default();
        parent = Some(header.hash());
    }
    if parent.is_some() {
        answers.headers.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn spoil_accounts(blockchain: &Arc<Blockchain>, range: &mut AccountRange) {
    if let Some(answers) = answers_of(blockchain, &[Lie::Accounts, Lie::AccountsAndStorage])
        && let Some(unit) = range.accounts.first_mut()
    {
        unit.account.balance += U256::one();
        answers.accounts.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn spoil_storage(blockchain: &Arc<Blockchain>, ranges: &mut StorageRanges) {
    if let Some(answers) = answers_of(blockchain, &[Lie::AccountsAndStorage])
        && let Some(slot) = ranges.slots.iter_mut().flatten().next()
    {
        slot.data += U256::one();
        answers.storage.fetch_add(1, Ordering::Relaxed);
    }
}
