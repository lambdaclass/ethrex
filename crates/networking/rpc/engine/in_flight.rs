//! `engine_newPayload` requests by block hash: those still being received and the
//! executions still running.
//!
//! A consensus client re-sends `newPayload` when the first call is slow to answer. A
//! re-send that arrives before the block is stored would otherwise be queued behind the
//! first and executed again; instead it waits for the execution already running.
//!
//! A consensus client may also send `engine_forkchoiceUpdated` for a block right after the
//! block's `newPayload`, over another connection. Before a `newPayload` request starts its
//! block's execution it decodes the payload and checks it against the store, so the update
//! can arrive while the request is still being received. The update waits through both
//! stages instead of missing the block.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use ethrex_common::H256;
use tokio::sync::watch;

use crate::{types::payload::PayloadStatus, utils::RpcErr};

/// The answer every request for a block gets once its execution has been classified.
pub type PayloadOutcome = Result<PayloadStatus, RpcErr>;

pub(crate) type OutcomeReceiver = watch::Receiver<Option<PayloadOutcome>>;

/// The `newPayload` requests still being received and the executions still running, by
/// block hash.
#[derive(Default)]
pub struct InFlightPayloads {
    state: Mutex<State>,
}

/// Both stages sit under one lock, so a request leaves the receiving stage in the same step
/// that registers its execution, and an observer never finds the block in neither stage.
#[derive(Default)]
struct State {
    /// Blocks whose execution is running, each with the channel its outcome is published
    /// on. A request registers here only after it has checked the block's hash, so a
    /// payload that claims another block's hash cannot make a real request for that block
    /// wait on it.
    executions: HashMap<H256, OutcomeReceiver>,
    /// Block hashes claimed by `newPayload` requests that have not yet started or joined
    /// an execution. The hash is not checked yet.
    receiving: HashMap<H256, ReceivingEntry>,
}

/// The `newPayload` requests receiving the block they claim to be.
struct ReceivingEntry {
    /// How many requests are receiving the block.
    count: usize,
    /// Bumped, and sent on `notify`, whenever a waiting forkchoice update has to look
    /// again: when any of these requests stops receiving, when one of them starts the
    /// block's execution, and when that execution ends.
    version: u64,
    notify: watch::Sender<u64>,
    /// Set when an execution of the block ended while these requests were receiving it,
    /// so the ones left are duplicates with nothing to add, and cleared when a new
    /// request starts receiving the block.
    execution_finished: bool,
}

impl ReceivingEntry {
    fn new() -> Self {
        Self {
            count: 0,
            version: 0,
            notify: watch::channel(0).0,
            execution_finished: false,
        }
    }

    fn wake_waiters(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.notify.send_replace(self.version);
    }
}

/// Where the `newPayload` requests for a block are, as a forkchoice update finds them.
pub(crate) enum InFlightState {
    /// No request for the block is executing, and none is being received except
    /// duplicates of an execution that has ended.
    Idle,
    /// A request for the block is being received. `notify` changes from `seen_version`
    /// when the update has to look again.
    Receiving {
        notify: watch::Receiver<u64>,
        seen_version: u64,
    },
    /// The block is executing; its outcome is published on the channel.
    Executing(OutcomeReceiver),
}

/// How a request takes part in executing its block.
pub enum Role<T> {
    /// No execution was running: this request enqueued the block and owns publishing its
    /// outcome.
    Leader {
        outcome: OutcomeReceiver,
        completion: Completion,
        enqueued: T,
    },
    /// The block is already executing: wait for that execution's outcome.
    Follower { outcome: OutcomeReceiver },
}

impl InFlightPayloads {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a `newPayload` request receiving the block it claims to be `hash`, until
    /// the request starts or joins the block's execution (see
    /// [`Self::join_or_start_with_receiving`]) or drops the returned guard.
    ///
    /// A zero hash is not registered: no forkchoice update waits for it.
    pub fn begin_receiving(self: &Arc<Self>, hash: H256) -> ReceivingGuard {
        if hash.is_zero() {
            return ReceivingGuard { inner: None };
        }
        let mut state = self.lock();
        let entry = state
            .receiving
            .entry(hash)
            .or_insert_with(ReceivingEntry::new);
        entry.count += 1;
        entry.execution_finished = false;
        drop(state);
        ReceivingGuard {
            inner: Some(ReceivingInner {
                in_flight: Arc::clone(self),
                hash,
            }),
        }
    }

    /// [`Self::join_or_start_with_receiving`] for a request that registered nothing with
    /// [`Self::begin_receiving`].
    #[cfg(any(test, feature = "test-utils"))]
    pub fn join_or_start<T, E>(
        self: &Arc<Self>,
        hash: H256,
        enqueue: impl FnOnce() -> Result<T, E>,
    ) -> Result<Role<T>, E> {
        self.join_or_start_with_receiving(hash, None, enqueue)
    }

    /// Joins the execution already running for `hash`, or starts one by calling `enqueue`.
    ///
    /// `enqueue` runs only when no execution is running, while the in-flight set is
    /// locked, so two requests can't both enqueue the same block. It must hand the block
    /// off without blocking. If it fails, nothing is registered and its error is returned.
    ///
    /// The request stops receiving in the same step, whatever the result: `receiving` is
    /// taken by value, so no request holds it while it waits for an execution. A request
    /// that starts the execution also wakes the forkchoice updates waiting while other
    /// requests still receive the block, such as a slow duplicate, so they wait for the
    /// execution instead.
    pub fn join_or_start_with_receiving<T, E>(
        self: &Arc<Self>,
        hash: H256,
        mut receiving: Option<ReceivingGuard>,
        enqueue: impl FnOnce() -> Result<T, E>,
    ) -> Result<Role<T>, E> {
        let mut state = self.lock();
        if let Some(outcome) = state.executions.get(&hash) {
            let outcome = outcome.clone();
            consume_receiving_locked(&mut state, &mut receiving);
            return Ok(Role::Follower { outcome });
        }
        let enqueued = match enqueue() {
            Ok(enqueued) => enqueued,
            Err(error) => {
                consume_receiving_locked(&mut state, &mut receiving);
                return Err(error);
            }
        };
        let (sender, outcome) = watch::channel(None);
        state.executions.insert(hash, outcome.clone());
        consume_receiving_locked(&mut state, &mut receiving);
        if let Some(entry) = state.receiving.get_mut(&hash) {
            entry.wake_waiters();
        }
        drop(state);
        let entry = Entry {
            in_flight: Arc::clone(self),
            hash,
            outcome: outcome.clone(),
        };
        Ok(Role::Leader {
            outcome,
            completion: Completion {
                _entry: entry,
                sender,
            },
            enqueued,
        })
    }

    /// Returns the outcome channel for a currently executing payload, if any.
    ///
    /// An execution makes its writes to the store (the block, or the record that the block
    /// is invalid) before it publishes its outcome, and the block leaves the set only after
    /// that. So a caller that finds no entry sees in the store whatever an earlier
    /// execution of the block wrote, and so does a caller that reads an outcome from the
    /// returned channel.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn get(&self, hash: H256) -> Option<OutcomeReceiver> {
        self.lock().executions.get(&hash).cloned()
    }

    /// Where the `newPayload` requests for `hash` are: executing, being received, or
    /// neither. An execution counts first, since a duplicate request may still be
    /// receiving a block that is already executing. Requests still receiving a block whose
    /// execution has ended count as neither: they are duplicates of that execution.
    ///
    /// An execution makes its writes to the store before the block leaves the executing
    /// stage, and a request that stops receiving without starting an execution has made
    /// its own writes (a stashed block, or the record that the block is invalid) by then.
    /// So a caller that finds neither stage sees in the store whatever those requests wrote.
    pub(crate) fn observe(&self, hash: H256) -> InFlightState {
        let state = self.lock();
        if let Some(outcome) = state.executions.get(&hash) {
            return InFlightState::Executing(outcome.clone());
        }
        match state.receiving.get(&hash) {
            Some(entry) if !entry.execution_finished => InFlightState::Receiving {
                notify: entry.notify.subscribe(),
                seen_version: entry.version,
            },
            _ => InFlightState::Idle,
        }
    }

    /// How many forkchoice updates wait on the requests receiving `hash` (for
    /// deterministic synchronization in tests).
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn receiving_waiter_count(&self, hash: H256) -> usize {
        self.lock()
            .receiving
            .get(&hash)
            .map_or(0, |entry| entry.notify.receiver_count())
    }

    /// Whether a `newPayload` request is receiving `hash` (for tests).
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn is_receiving(&self, hash: H256) -> bool {
        self.lock().receiving.contains_key(&hash)
    }
}

/// Removes one receiving request for `hash` and wakes the waiting forkchoice updates.
///
/// They wake even when other requests still receive the block: a request that stops
/// without executing the block may have settled it in the store (recorded it as invalid,
/// say), and then the updates must not wait for a slow duplicate.
fn release_receiving_locked(state: &mut State, hash: H256) {
    let Some(entry) = state.receiving.get_mut(&hash) else {
        return;
    };
    entry.count = entry.count.saturating_sub(1);
    entry.wake_waiters();
    if entry.count == 0 {
        state.receiving.remove(&hash);
    }
}

/// Releases `receiving` under the lock already held, so dropping the guard afterwards
/// does not lock again.
fn consume_receiving_locked(state: &mut State, receiving: &mut Option<ReceivingGuard>) {
    if let Some(inner) = receiving.as_mut().and_then(|guard| guard.inner.take()) {
        release_receiving_locked(state, inner.hash);
    }
}

/// A `newPayload` request's registration as receiving its block, released when dropped or
/// when handed to [`InFlightPayloads::join_or_start_with_receiving`].
pub struct ReceivingGuard {
    /// `None` for a zero hash, which is never registered, and once released.
    inner: Option<ReceivingInner>,
}

struct ReceivingInner {
    in_flight: Arc<InFlightPayloads>,
    hash: H256,
}

impl Drop for ReceivingGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            release_receiving_locked(&mut inner.in_flight.lock(), inner.hash);
        }
    }
}

/// Publishes a block's outcome to every request waiting on it. Dropping it, whether or
/// not it published, takes the block out of the in-flight set; waiters left without an
/// outcome get an error.
pub struct Completion {
    // Fields drop in declaration order: the block leaves the in-flight set before the
    // sender closes, so a request arriving as an abandoned execution ends starts a new
    // one instead of joining it.
    _entry: Entry,
    sender: watch::Sender<Option<PayloadOutcome>>,
}

impl Completion {
    pub fn publish(self, outcome: PayloadOutcome) {
        self.sender.send_replace(Some(outcome));
    }

    /// Current number of watch receivers attached to this in-flight execution (for
    /// deterministic follower synchronization in tests).
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn receiver_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// A block's registration in the in-flight set, removed when dropped.
struct Entry {
    in_flight: Arc<InFlightPayloads>,
    hash: H256,
    outcome: OutcomeReceiver,
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut state = self.in_flight.lock();
        // Only remove our own registration, never a newer execution's for the same block.
        if state
            .executions
            .get(&self.hash)
            .is_some_and(|current| current.same_channel(&self.outcome))
        {
            state.executions.remove(&self.hash);
            // Requests still receiving the block are duplicates of this execution: wake
            // the updates waiting on them, which now find the execution's writes.
            if let Some(entry) = state.receiving.get_mut(&self.hash) {
                entry.execution_finished = true;
                entry.wake_waiters();
            }
        }
    }
}

/// Waits for the outcome published on `outcome`.
pub async fn wait(mut outcome: OutcomeReceiver) -> PayloadOutcome {
    let published = match outcome.wait_for(Option::is_some).await {
        Ok(value) => Option::clone(&value),
        Err(_) => None,
    };
    published.unwrap_or_else(|| {
        Err(RpcErr::Internal(
            "payload execution ended without a result".to_string(),
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use futures::FutureExt;

    use super::*;
    use crate::types::payload::PayloadValidationStatus;

    fn join(in_flight: &Arc<InFlightPayloads>, hash: H256, enqueues: &Cell<u32>) -> Role<()> {
        let joined: Result<Role<()>, RpcErr> = in_flight.join_or_start(hash, || {
            enqueues.set(enqueues.get() + 1);
            Ok(())
        });
        joined.unwrap()
    }

    fn valid(hash: H256) -> PayloadOutcome {
        Ok(PayloadStatus::valid_with_hash(hash))
    }

    fn status(outcome: PayloadOutcome) -> (PayloadValidationStatus, Option<H256>) {
        let status = outcome.unwrap();
        (status.status, status.latest_valid_hash)
    }

    #[tokio::test]
    async fn duplicates_join_the_running_execution() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let enqueues = Cell::new(0);

        let Role::Leader {
            outcome: leader,
            completion,
            ..
        } = join(&in_flight, hash, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };
        let followers: Vec<_> = (0..2)
            .map(|_| match join(&in_flight, hash, &enqueues) {
                Role::Follower { outcome } => outcome,
                Role::Leader { .. } => panic!("a duplicate started a second execution"),
            })
            .collect();
        assert_eq!(enqueues.get(), 1);

        completion.publish(valid(hash));
        assert_eq!(
            status(wait(leader).await),
            (PayloadValidationStatus::Valid, Some(hash))
        );
        for follower in followers {
            assert_eq!(
                status(wait(follower).await),
                (PayloadValidationStatus::Valid, Some(hash))
            );
        }
    }

    #[test]
    fn a_published_execution_leaves_the_in_flight_set() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(2);
        let enqueues = Cell::new(0);

        let Role::Leader { completion, .. } = join(&in_flight, hash, &enqueues) else {
            panic!("the first request for a block must lead its execution");
        };
        completion.publish(valid(hash));

        assert!(
            matches!(join(&in_flight, hash, &enqueues), Role::Leader { .. }),
            "a request after the outcome was published joined the finished execution"
        );
        assert_eq!(enqueues.get(), 2);
    }

    #[tokio::test]
    async fn an_abandoned_execution_fails_its_waiters_and_leaves_the_in_flight_set() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(3);
        let enqueues = Cell::new(0);

        let Role::Leader { completion, .. } = join(&in_flight, hash, &enqueues) else {
            panic!("the first request for a block must lead its execution");
        };
        let Role::Follower { outcome: follower } = join(&in_flight, hash, &enqueues) else {
            panic!("a duplicate started a second execution");
        };
        // The task that owned the completion panicked or was cancelled.
        drop(completion);

        assert!(matches!(wait(follower).await, Err(RpcErr::Internal(_))));
        assert!(
            matches!(join(&in_flight, hash, &enqueues), Role::Leader { .. }),
            "a request after the execution was abandoned joined it"
        );
    }

    #[tokio::test]
    async fn a_leader_whose_caller_went_away_still_answers_its_followers() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(4);
        let enqueues = Cell::new(0);

        let Role::Leader {
            outcome: leader,
            completion,
            ..
        } = join(&in_flight, hash, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };
        let Role::Follower { outcome: follower } = join(&in_flight, hash, &enqueues) else {
            panic!("a duplicate started a second execution");
        };
        // The consensus client that sent the first request disconnected.
        drop(leader);
        completion.publish(valid(hash));

        assert_eq!(
            status(wait(follower).await),
            (PayloadValidationStatus::Valid, Some(hash))
        );
    }

    #[tokio::test]
    async fn get_returns_the_outcome_channel_of_the_running_execution() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(5);
        let enqueues = Cell::new(0);
        assert!(in_flight.get(hash).is_none(), "nothing is executing yet");

        let Role::Leader {
            outcome: leader,
            completion,
            ..
        } = join(&in_flight, hash, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };
        let found = in_flight
            .get(hash)
            .expect("a running execution must be found");
        assert!(found.same_channel(&leader));
        assert!(
            in_flight.get(H256::repeat_byte(6)).is_none(),
            "another block's execution must not be found"
        );
        assert_eq!(enqueues.get(), 1, "a lookup must not start an execution");

        completion.publish(valid(hash));
        assert_eq!(
            status(wait(found).await),
            (PayloadValidationStatus::Valid, Some(hash))
        );
    }

    #[test]
    fn get_finds_nothing_once_the_outcome_is_published() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(7);
        let enqueues = Cell::new(0);

        let Role::Leader { completion, .. } = join(&in_flight, hash, &enqueues) else {
            panic!("the first request for a block must lead its execution");
        };
        completion.publish(valid(hash));

        assert!(in_flight.get(hash).is_none());
    }

    #[tokio::test]
    async fn get_finds_nothing_once_the_execution_is_abandoned() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(8);
        let enqueues = Cell::new(0);

        let Role::Leader { completion, .. } = join(&in_flight, hash, &enqueues) else {
            panic!("the first request for a block must lead its execution");
        };
        let found = in_flight
            .get(hash)
            .expect("a running execution must be found");
        // The task that owned the completion panicked or was cancelled.
        drop(completion);

        assert!(in_flight.get(hash).is_none());
        assert!(matches!(wait(found).await, Err(RpcErr::Internal(_))));
    }

    /// The receiving stage as a forkchoice update finds it.
    fn observe_receiving(in_flight: &InFlightPayloads, hash: H256) -> (watch::Receiver<u64>, u64) {
        match in_flight.observe(hash) {
            InFlightState::Receiving {
                notify,
                seen_version,
            } => (notify, seen_version),
            InFlightState::Idle => panic!("{hash:#x} is not being received"),
            InFlightState::Executing(_) => panic!("{hash:#x} is already executing"),
        }
    }

    /// Whether a forkchoice update waiting on `notify` since `seen_version` wakes now.
    fn woken(notify: &mut watch::Receiver<u64>, seen_version: u64) -> bool {
        notify
            .wait_for(|&version| version != seen_version)
            .now_or_never()
            .is_some()
    }

    fn is_idle(in_flight: &InFlightPayloads, hash: H256) -> bool {
        matches!(in_flight.observe(hash), InFlightState::Idle)
    }

    fn is_executing(in_flight: &InFlightPayloads, hash: H256) -> bool {
        matches!(in_flight.observe(hash), InFlightState::Executing(_))
    }

    /// Asserts that neither stage keeps anything for `hash`.
    fn assert_forgotten(in_flight: &InFlightPayloads, hash: H256) {
        let state = in_flight.lock();
        assert!(
            !state.executions.contains_key(&hash),
            "execution left behind"
        );
        assert!(
            !state.receiving.contains_key(&hash),
            "receiving entry left behind"
        );
    }

    fn join_receiving(
        in_flight: &Arc<InFlightPayloads>,
        hash: H256,
        receiving: ReceivingGuard,
        enqueues: &Cell<u32>,
    ) -> Role<()> {
        let joined: Result<Role<()>, RpcErr> =
            in_flight.join_or_start_with_receiving(hash, Some(receiving), || {
                enqueues.set(enqueues.get() + 1);
                Ok(())
            });
        joined.unwrap()
    }

    #[test]
    fn a_zero_hash_is_never_registered_as_receiving() {
        let in_flight = Arc::new(InFlightPayloads::default());

        let guard = in_flight.begin_receiving(H256::zero());

        assert!(is_idle(&in_flight, H256::zero()));
        assert!(!in_flight.is_receiving(H256::zero()));
        drop(guard);
        assert!(in_flight.lock().receiving.is_empty());
    }

    #[test]
    fn dropping_the_last_receiving_guard_wakes_waiters_and_leaves_nothing() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(9);

        let guard = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);
        assert_eq!(in_flight.receiving_waiter_count(hash), 1);
        assert!(!woken(&mut notify, seen_version));

        // The request answered before executing: an invalid block, or one already stored.
        drop(guard);

        assert!(woken(&mut notify, seen_version));
        assert!(is_idle(&in_flight, hash));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn starting_the_execution_moves_the_block_from_receiving_to_executing_in_one_step() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(10);
        let enqueues = Cell::new(0);

        let guard = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);
        let Role::Leader { completion, .. } = join_receiving(&in_flight, hash, guard, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };

        assert!(
            woken(&mut notify, seen_version),
            "an update waiting while the block was received must wake at once"
        );
        assert!(
            is_executing(&in_flight, hash),
            "the block must be executing, never in neither stage"
        );
        assert!(!in_flight.is_receiving(hash));
        assert_eq!(enqueues.get(), 1);

        completion.publish(valid(hash));
        assert!(is_idle(&in_flight, hash));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn receiving_lasts_until_the_last_of_several_requests_stops() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(11);

        let first = in_flight.begin_receiving(hash);
        let second = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);

        // A request that stops may have settled the block in the store: waiters look
        // again, and find the block still being received by the other request.
        drop(first);
        assert!(woken(&mut notify, seen_version));
        let (mut notify, bumped_version) = observe_receiving(&in_flight, hash);
        assert_ne!(bumped_version, seen_version);
        assert!(!woken(&mut notify, bumped_version));

        drop(second);
        assert!(woken(&mut notify, bumped_version));
        assert!(is_idle(&in_flight, hash));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn starting_the_execution_wakes_waiters_while_a_duplicate_is_still_receiving() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(12);
        let enqueues = Cell::new(0);

        let leader = in_flight.begin_receiving(hash);
        let slow_duplicate = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);
        let Role::Leader { completion, .. } = join_receiving(&in_flight, hash, leader, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };

        assert!(
            woken(&mut notify, seen_version),
            "waiters must not wait for the slow duplicate"
        );
        assert!(
            in_flight.is_receiving(hash),
            "the duplicate is still receiving"
        );
        assert!(
            is_executing(&in_flight, hash),
            "an execution must count before a request still receiving"
        );

        drop(slow_duplicate);
        assert!(!in_flight.is_receiving(hash));
        completion.publish(valid(hash));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn starting_the_execution_without_a_guard_also_wakes_receiving_waiters() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(13);
        let enqueues = Cell::new(0);

        let receiving = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);
        let Role::Leader { completion, .. } = join(&in_flight, hash, &enqueues) else {
            panic!("the first request for a block must lead its execution");
        };

        assert!(woken(&mut notify, seen_version));
        assert!(is_executing(&in_flight, hash));

        drop(completion);
        drop(receiving);
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn a_follower_stops_receiving_when_it_joins() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(14);
        let enqueues = Cell::new(0);

        let Role::Leader { completion, .. } = join(&in_flight, hash, &enqueues) else {
            panic!("the first request for a block must lead its execution");
        };
        let duplicate = in_flight.begin_receiving(hash);
        assert!(in_flight.is_receiving(hash));

        let Role::Follower { .. } = join_receiving(&in_flight, hash, duplicate, &enqueues) else {
            panic!("a duplicate started a second execution");
        };

        assert!(
            !in_flight.is_receiving(hash),
            "a follower must not stay registered as receiving while it waits"
        );
        assert_eq!(enqueues.get(), 1);
        completion.publish(valid(hash));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn a_failed_enqueue_stops_receiving_and_registers_no_execution() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(15);

        let guard = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);
        let joined: Result<Role<()>, RpcErr> =
            in_flight.join_or_start_with_receiving(hash, Some(guard), || {
                Err(RpcErr::Internal("the block executor stopped".to_string()))
            });

        assert!(matches!(joined, Err(RpcErr::Internal(_))));
        assert!(woken(&mut notify, seen_version));
        assert!(is_idle(&in_flight, hash));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn an_abandoned_execution_started_from_receiving_leaves_nothing() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(16);
        let enqueues = Cell::new(0);

        let leader = in_flight.begin_receiving(hash);
        let duplicate = in_flight.begin_receiving(hash);
        let Role::Leader { completion, .. } = join_receiving(&in_flight, hash, leader, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };
        let Role::Follower { outcome } = join_receiving(&in_flight, hash, duplicate, &enqueues)
        else {
            panic!("a duplicate started a second execution");
        };
        // The task that owned the completion panicked or was cancelled.
        drop(completion);

        assert!(matches!(
            wait(outcome).now_or_never(),
            Some(Err(RpcErr::Internal(_)))
        ));
        assert_forgotten(&in_flight, hash);
    }

    #[test]
    fn waiter_count_follows_the_updates_subscribed_to_a_received_block() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(17);
        assert_eq!(in_flight.receiving_waiter_count(hash), 0);

        let guard = in_flight.begin_receiving(hash);
        assert_eq!(in_flight.receiving_waiter_count(hash), 0);
        let first = observe_receiving(&in_flight, hash);
        let second = observe_receiving(&in_flight, hash);
        assert_eq!(in_flight.receiving_waiter_count(hash), 2);

        drop(first);
        assert_eq!(in_flight.receiving_waiter_count(hash), 1);
        drop(second);
        drop(guard);
        assert_eq!(in_flight.receiving_waiter_count(hash), 0);
    }

    #[test]
    fn duplicates_still_receiving_a_block_whose_execution_ended_count_as_idle() {
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(18);
        let enqueues = Cell::new(0);

        let leader = in_flight.begin_receiving(hash);
        let slow_duplicate = in_flight.begin_receiving(hash);
        let (mut notify, seen_version) = observe_receiving(&in_flight, hash);
        let Role::Leader { completion, .. } = join_receiving(&in_flight, hash, leader, &enqueues)
        else {
            panic!("the first request for a block must lead its execution");
        };
        // The execution ends before the waiting update looks again.
        completion.publish(valid(hash));

        assert!(woken(&mut notify, seen_version));
        assert!(
            in_flight.is_receiving(hash),
            "the duplicate is still receiving"
        );
        assert!(
            is_idle(&in_flight, hash),
            "an update must not wait for a duplicate of an execution that ended"
        );

        // A request that starts receiving the block afterwards is a new attempt.
        let retry = in_flight.begin_receiving(hash);
        observe_receiving(&in_flight, hash);
        drop(retry);
        drop(slow_duplicate);
        assert_forgotten(&in_flight, hash);
    }
}
