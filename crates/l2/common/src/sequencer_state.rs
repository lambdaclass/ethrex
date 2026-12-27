use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use ethereum_types::Address;
use serde::{Deserialize, Serialize};

/// The sequencer whose blocks and batches are accepted from peers. `None`, which the zero address
/// maps to, must reject every signature.
#[derive(Debug, Clone, Default)]
pub struct TrustedSequencer(Arc<Mutex<TrustedInner>>);

#[derive(Debug, Default)]
struct TrustedInner {
    address: Option<Address>,
    /// When `address` stops being trusted, unless it is set again before.
    valid_until: Option<Instant>,
    /// How many [`Publication`]s exist.
    publications: usize,
}

impl TrustedInner {
    fn trusted(&self) -> Option<Address> {
        let expired = self
            .valid_until
            .is_some_and(|deadline| Instant::now() >= deadline);
        self.address.filter(|_| !expired)
    }
}

impl TrustedSequencer {
    /// Trusts `address` until it is changed.
    pub fn new(address: Option<Address>) -> Self {
        let trusted = Self::default();
        trusted.inner().address = address.filter(|address| *address != Address::zero());
        trusted
    }

    pub fn address(&self) -> Option<Address> {
        self.inner().trusted()
    }

    /// Trusts `address`, only until `valid_until` if it is set. If the address changes while a
    /// [`Publication`] exists, trusts nobody and returns `false`: call it again until it returns
    /// `true`.
    #[must_use = "the address isn't trusted if this returns false"]
    pub fn try_set(&self, address: Address, valid_until: Option<Instant>) -> bool {
        let address = Some(address).filter(|address| *address != Address::zero());
        let mut inner = self.inner();
        let changes = address.is_none() || inner.address != address;
        if changes && inner.publications > 0 {
            inner.address = None;
            return false;
        }
        inner.address = address;
        inner.valid_until = valid_until;
        true
    }

    /// Returns `None` if `signer` isn't trusted. Hold the result while making a block or batch
    /// signed by `signer` part of the chain: another sequencer isn't trusted until it is dropped.
    pub fn begin_publication(&self, signer: Address) -> Option<Publication> {
        let mut inner = self.inner();
        if inner.trusted() != Some(signer) {
            return None;
        }
        inner.publications = inner.publications.saturating_add(1);
        Some(Publication(self.clone()))
    }

    /// Whether a [`Publication`] exists.
    pub fn is_publishing(&self) -> bool {
        self.inner().publications > 0
    }

    fn inner(&self) -> MutexGuard<'_, TrustedInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A block or batch of the trusted sequencer is becoming part of the chain while this exists.
#[derive(Debug)]
#[must_use = "the publication ends when this is dropped"]
pub struct Publication(TrustedSequencer);

impl Drop for Publication {
    fn drop(&mut self) {
        let mut inner = self.0.inner();
        inner.publications = inner.publications.saturating_sub(1);
    }
}

#[derive(Debug, Clone)]
pub struct SequencerState(Arc<Mutex<StateInner>>);

#[derive(Debug)]
struct StateInner {
    status: SequencerStatus,
    peer_work_allowed: bool,
    production_paused: bool,
    /// How many [`PeerWork`]s exist.
    peer_work: usize,
}

impl SequencerState {
    /// Keep the old status while retrying a failed L1 read, but never produce
    /// another block while the leadership transfer is unresolved.
    pub fn pause_production(&self) {
        self.inner().production_paused = true;
    }

    pub fn can_produce(&self) -> bool {
        let inner = self.inner();
        inner.status == SequencerStatus::Sequencing && !inner.production_paused
    }

    pub fn status(&self) -> SequencerStatus {
        self.inner().status
    }

    /// Before changing to [`SequencerStatus::Sequencing`], call [`Self::stop_peer_work`] until it
    /// returns `true`.
    pub fn new_status(&self, status: SequencerStatus) {
        let mut inner = self.inner();
        inner.status = status;
        inner.production_paused = false;
        inner.peer_work_allowed = status != SequencerStatus::Sequencing;
    }

    /// Returns `None` if the node is sequencing, or about to. Hold the result while applying
    /// blocks or batches from peers.
    pub fn begin_peer_work(&self) -> Option<PeerWork> {
        let mut inner = self.inner();
        if !inner.peer_work_allowed {
            return None;
        }
        inner.peer_work = inner.peer_work.saturating_add(1);
        Some(PeerWork(self.clone()))
    }

    /// Whether [`Self::begin_peer_work`] doesn't return `None`.
    pub fn accepts_peer_work(&self) -> bool {
        self.inner().peer_work_allowed
    }

    /// Lets no more peer work begin until the next [`Self::new_status`]. Returns whether all of
    /// it has finished.
    pub fn stop_peer_work(&self) -> bool {
        let mut inner = self.inner();
        inner.peer_work_allowed = false;
        inner.peer_work == 0
    }

    fn inner(&self) -> MutexGuard<'_, StateInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl From<SequencerStatus> for SequencerState {
    fn from(status: SequencerStatus) -> Self {
        Self(Arc::new(Mutex::new(StateInner {
            status,
            peer_work_allowed: status != SequencerStatus::Sequencing,
            peer_work: 0,
            production_paused: false,
        })))
    }
}

/// Blocks or batches from peers are being applied while this exists.
#[derive(Debug)]
#[must_use = "peer work ends when this is dropped"]
pub struct PeerWork(SequencerState);

impl Drop for PeerWork {
    fn drop(&mut self) {
        let mut inner = self.0.inner();
        inner.peer_work = inner.peer_work.saturating_sub(1);
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, Copy)]
pub enum SequencerStatus {
    Sequencing,
    #[default]
    Syncing,
    Following,
}

impl std::fmt::Display for SequencerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SequencerStatus::Sequencing => write!(f, "Sequencing"),
            SequencerStatus::Syncing => write!(f, "Syncing"),
            SequencerStatus::Following => write!(f, "Following"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const LEADER: Address = Address::repeat_byte(1);
    const NEXT_LEADER: Address = Address::repeat_byte(2);

    #[test]
    fn zero_address_is_not_trusted() {
        assert_eq!(TrustedSequencer::new(Some(Address::zero())).address(), None);
        assert_eq!(TrustedSequencer::new(None).address(), None);
        assert_eq!(TrustedSequencer::default().address(), None);

        let trusted = TrustedSequencer::new(Some(LEADER));
        assert!(trusted.try_set(Address::zero(), None));
        assert_eq!(trusted.address(), None);
        assert!(trusted.begin_publication(Address::zero()).is_none());
    }

    #[test]
    fn updates_are_seen_by_every_clone() {
        let trusted = TrustedSequencer::new(Some(LEADER));
        let shared = trusted.clone();
        assert_eq!(shared.address(), Some(LEADER));

        assert!(trusted.try_set(NEXT_LEADER, None));
        assert_eq!(shared.address(), Some(NEXT_LEADER));
    }

    #[test]
    fn a_sequencer_is_not_trusted_past_its_deadline() {
        let now = Instant::now();
        let later = now.checked_add(Duration::from_secs(3600));
        let trusted = TrustedSequencer::new(None);
        assert!(trusted.try_set(LEADER, later));
        assert_eq!(trusted.address(), Some(LEADER));
        assert!(trusted.begin_publication(LEADER).is_some());

        assert!(trusted.try_set(LEADER, Some(now)));
        assert_eq!(trusted.address(), None);
        assert!(trusted.begin_publication(LEADER).is_none());

        assert!(trusted.try_set(LEADER, later));
        assert_eq!(trusted.address(), Some(LEADER));
    }

    #[test]
    fn a_new_sequencer_waits_for_the_publications_in_progress() {
        for next in [NEXT_LEADER, Address::zero()] {
            let trusted = TrustedSequencer::new(Some(LEADER));
            assert!(trusted.begin_publication(next).is_none());
            let first = trusted.begin_publication(LEADER).unwrap();
            let second = trusted.begin_publication(LEADER).unwrap();

            assert!(!trusted.try_set(next, None));
            // Nothing else of the former sequencer is published from here on.
            assert_eq!(trusted.address(), None);
            assert!(trusted.begin_publication(LEADER).is_none());
            drop(first);
            assert!(!trusted.try_set(next, None));
            assert!(trusted.begin_publication(next).is_none());
            drop(second);
            assert!(!trusted.is_publishing());
            assert!(trusted.try_set(next, None));
            assert!(trusted.begin_publication(LEADER).is_none());
        }
    }

    #[test]
    fn the_same_sequencer_is_renewed_during_a_publication() {
        let trusted = TrustedSequencer::new(Some(LEADER));
        let _publication = trusted.begin_publication(LEADER).unwrap();
        assert!(trusted.try_set(LEADER, None));
        assert_eq!(trusted.address(), Some(LEADER));
    }

    #[test]
    fn sequencing_waits_for_the_peer_work_in_progress() {
        let state = SequencerState::from(SequencerStatus::Following);
        let first = state.begin_peer_work().unwrap();
        let second = state.begin_peer_work().unwrap();

        assert!(state.accepts_peer_work());
        assert!(!state.stop_peer_work());
        assert!(!state.accepts_peer_work());
        assert!(state.begin_peer_work().is_none());
        drop(first);
        assert!(!state.stop_peer_work());
        drop(second);
        assert!(state.stop_peer_work());

        state.new_status(SequencerStatus::Sequencing);
        assert!(!state.accepts_peer_work());
        assert!(state.begin_peer_work().is_none());
        state.new_status(SequencerStatus::Following);
        assert!(state.accepts_peer_work());
        assert!(state.begin_peer_work().is_some());
    }

    #[test]
    fn no_peer_work_begins_on_a_node_that_starts_sequencing() {
        let state = SequencerState::from(SequencerStatus::Sequencing);
        assert!(state.begin_peer_work().is_none());

        // Neither while it is about to.
        let state = SequencerState::from(SequencerStatus::Following);
        assert!(state.stop_peer_work());
        assert!(!state.accepts_peer_work());
        assert!(state.begin_peer_work().is_none());
    }
}
