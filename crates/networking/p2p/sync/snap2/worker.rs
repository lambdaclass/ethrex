//! Single range requests for the snap/2 download.
//!
//! These differ from their snap/1 counterparts only in shape: they answer with
//! a value instead of writing into the caller's bookkeeping, because the snap/2
//! driver schedules account and storage work against one shared frontier and
//! has to fold both kinds of answer into the same place.
//!
//! Each request is split in two: the round trip, which yields the peer's reply
//! as it came off the wire, and the verification of that reply. `caps/snap.md`
//! has every response verified against the root the request named, and for
//! storage that root is the account's own, which is only correct while the
//! account leaf that carried it came from the same pivot. The driver guarantees
//! that; these do not check it.

use ethrex_common::{
    H256, U256,
    types::{AccountState, BlockHeader},
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_trie::verify_range;
use tracing::debug;

use crate::{
    peer_table::RequestPermit,
    rlpx::{
        connection::server::PeerConnection,
        error::PeerConnectionError,
        message::Message as RLPxMessage,
        snap::{AccountRange, GetAccountRange, GetStorageRanges, StorageRanges},
    },
    snap::{encodable_to_proof, peer_scheduler::PeerRequestTuning, telemetry::SNAP_TELEMETRY},
    sync::snap2::cursor::next_hash,
};
use std::time::{Duration, Instant};

/// Why a range request produced nothing usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeFailure {
    /// The peer did not answer within the request timeout.
    Timeout,
    /// The request failed on the connection, or the peer answered with a
    /// message of the wrong kind.
    Transport,
    /// An empty answer with no proof: the peer does not hold the requested
    /// root.
    EmptyWithoutProof,
    /// The answer failed verification, or had a shape no honest peer sends.
    InvalidProof,
    /// The task serving the request ended without an answer.
    WorkerTerminated,
}

impl RangeFailure {
    fn from_request_error(err: &PeerConnectionError) -> Self {
        match err {
            PeerConnectionError::Timeout => Self::Timeout,
            _ => Self::Transport,
        }
    }

    /// Whether the peer sent data it should not have, as opposed to not
    /// answering usefully.
    pub fn is_invalid_proof(self) -> bool {
        matches!(self, Self::InvalidProof)
    }
}

/// An account-range reply as it came off the wire, or why there is none.
pub type AccountReply = Result<AccountRange, RangeFailure>;

/// A storage-range reply as it came off the wire, or why there is none.
pub type StorageReply = Result<StorageRanges, RangeFailure>;

/// What one account-range request produced.
#[derive(Debug)]
pub struct AccountRangeOutcome {
    pub peer_id: H256,
    pub accounts: Vec<(H256, AccountState)>,
    /// Where to resume, or `None` once the range is served in full.
    pub remaining: Option<H256>,
    /// Why nothing usable came back. When set, `accounts` is empty.
    pub failure: Option<RangeFailure>,
    pub verified_bytes: u64,
    pub rtt: Duration,
}

impl AccountRangeOutcome {
    /// An answer that produced nothing usable.
    pub fn failed(peer_id: H256, failure: RangeFailure, rtt: Duration) -> Self {
        Self {
            peer_id,
            accounts: Vec::new(),
            remaining: None,
            failure: Some(failure),
            verified_bytes: 0,
            rtt,
        }
    }

    pub fn verified(&self) -> bool {
        self.failure.is_none()
    }

    pub fn invalid_proof(&self) -> bool {
        self.failure.is_some_and(RangeFailure::is_invalid_proof)
    }
}

/// One account's slots from a storage-range request.
#[derive(Debug)]
pub struct StorageServed {
    pub account_hash: H256,
    /// The verified slots inside the requested `[start, limit]` interval.
    pub slots: Vec<(H256, U256)>,
    /// Where to resume within the interval, or `None` once the interval is
    /// served in full.
    pub remaining: Option<H256>,
}

/// What one storage-range request produced.
#[derive(Debug)]
pub struct StorageRangeOutcome {
    pub peer_id: H256,
    pub served: Vec<StorageServed>,
    /// Requested accounts the response did not reach. A peer may truncate from
    /// the tail, so these are simply re-requested.
    pub unserved: Vec<H256>,
    /// Why nothing usable came back. When set, `served` is empty and every
    /// requested account is in `unserved`.
    pub failure: Option<RangeFailure>,
    pub verified_bytes: u64,
    pub rtt: Duration,
}

impl StorageRangeOutcome {
    /// An answer that produced nothing usable.
    pub fn failed(
        peer_id: H256,
        accounts: Vec<H256>,
        failure: RangeFailure,
        rtt: Duration,
    ) -> Self {
        Self {
            peer_id,
            served: Vec::new(),
            unserved: accounts,
            failure: Some(failure),
            verified_bytes: 0,
            rtt,
        }
    }

    pub fn verified(&self) -> bool {
        self.failure.is_none()
    }

    pub fn invalid_proof(&self) -> bool {
        self.failure.is_some_and(RangeFailure::is_invalid_proof)
    }
}

/// Ask for the accounts in `[start, end]` at `pivot`'s state root, and return
/// the reply unverified along with how long it took.
pub async fn fetch_account_range(
    mut connection: PeerConnection,
    permit: RequestPermit,
    tuning: PeerRequestTuning,
    pivot: &BlockHeader,
    start: H256,
    end: H256,
) -> (AccountReply, Duration) {
    let wait_start = Instant::now();
    let response = connection
        .outgoing_request(
            RLPxMessage::GetAccountRange(GetAccountRange {
                id: rand::random(),
                root_hash: pivot.state_root,
                starting_hash: start,
                limit_hash: end,
                response_bytes: tuning
                    .response_bytes
                    .min(crate::snap::client::MAX_ACCOUNT_RANGE_REQUEST_BYTES),
            }),
            tuning.timeout,
        )
        .await;
    drop(permit);
    let reply = match response {
        Ok(RLPxMessage::AccountRange(range)) => Ok(range),
        Ok(_) => Err(RangeFailure::Transport),
        Err(err) => Err(RangeFailure::from_request_error(&err)),
    };
    (reply, wait_start.elapsed())
}

/// Ask for the slots in `[start, limit]` of each of `accounts` at `pivot`'s
/// state root, and return the reply unverified along with how long it took.
///
/// The bounds are only meaningful for a single account, since the request
/// carries one pair for the whole batch, so an interval of a contract is
/// requested on its own; a batch of contracts asks for their whole slot space.
pub async fn fetch_storage_ranges(
    mut connection: PeerConnection,
    permit: RequestPermit,
    tuning: PeerRequestTuning,
    pivot: &BlockHeader,
    accounts: Vec<H256>,
    start: H256,
    limit: H256,
) -> (StorageReply, Duration) {
    let wait_start = Instant::now();
    let response = connection
        .outgoing_request(
            RLPxMessage::GetStorageRanges(GetStorageRanges {
                id: rand::random(),
                root_hash: pivot.state_root,
                account_hashes: accounts,
                starting_hash: start,
                limit_hash: limit,
                response_bytes: tuning
                    .response_bytes
                    .min(crate::snap::client::MAX_STORAGE_RANGE_REQUEST_BYTES),
            }),
            tuning.timeout,
        )
        .await;
    drop(permit);
    let reply = match response {
        Ok(RLPxMessage::StorageRanges(ranges)) => Ok(ranges),
        Ok(_) => Err(RangeFailure::Transport),
        Err(err) => Err(RangeFailure::from_request_error(&err)),
    };
    (reply, wait_start.elapsed())
}

/// Verify an account-range reply for `[start, end]` against `state_root`.
pub fn verify_account_range(
    peer_id: H256,
    state_root: H256,
    start: H256,
    end: H256,
    reply: AccountReply,
    rtt: Duration,
) -> AccountRangeOutcome {
    let AccountRange {
        accounts, proof, ..
    } = match reply {
        Ok(range) => range,
        Err(failure) => {
            debug!(%peer_id, ?failure, "snap/2 account range request failed");
            return AccountRangeOutcome::failed(peer_id, failure, rtt);
        }
    };
    // devp2p `caps/snap.md` has a peer answer with at least one account whenever
    // it holds the state, falling back to the first account past `limit_hash` if
    // the range itself is empty. So an empty answer with no proof is the peer
    // saying it does not hold this root, and is a failure. An empty answer that
    // does carry a proof proves the range holds nothing, which is the only
    // possible answer past the last account of the trie; `verify_range` checks
    // that proof of absence, and the range is then served in full.
    if accounts.is_empty() && proof.is_empty() {
        debug!(%peer_id, "snap/2 peer does not hold the requested state root");
        return AccountRangeOutcome::failed(peer_id, RangeFailure::EmptyWithoutProof, rtt);
    }

    let verify_start = Instant::now();
    // Exact slim RLP wire payload length (zero extra allocation).
    let wire_bytes =
        u64::try_from(accounts.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
    let hashes: Vec<H256> = accounts.iter().map(|unit| unit.hash).collect();
    let encoded: Vec<Vec<u8>> = accounts
        .iter()
        .map(|unit| unit.account.encode_to_vec())
        .collect();
    // An answer without a proof claims to hold the whole trie, so it is verified from the first
    // key of the trie on, not from `start`.
    let left_bound = if proof.is_empty() {
        H256::zero()
    } else {
        start
    };
    let Ok(should_continue) = verify_range(
        state_root,
        &left_bound,
        &hashes,
        &encoded,
        &encodable_to_proof(&proof),
    ) else {
        SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
        debug!(%peer_id, "snap/2 account range failed verification");
        return AccountRangeOutcome::failed(peer_id, RangeFailure::InvalidProof, rtt);
    };
    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());

    // The peer may overshoot the requested limit; anything past it belongs to
    // the next range and is dropped rather than double-counted. A reply that
    // proves the whole trie may also reach below `start`, into the part of
    // the range already served.
    let accounts: Vec<(H256, AccountState)> = accounts
        .into_iter()
        .filter(|unit| unit.hash >= start && unit.hash <= end)
        .map(|unit| (unit.hash, unit.account))
        .collect();

    let remaining = should_continue
        .then(|| hashes.last().copied().and_then(next_hash))
        .flatten()
        .filter(|next| *next <= end);

    AccountRangeOutcome {
        peer_id,
        accounts,
        remaining,
        failure: None,
        verified_bytes: wire_bytes,
        rtt,
    }
}

/// Verify a storage-range reply for the slots in `[start, limit]` of each of
/// `accounts`, each against the matching entry in `roots`.
///
/// What comes back for an account is only the part of its reply inside the
/// interval. A peer proves the right edge of a bounded request by including
/// the first slot past `limit`; that slot is verified with the rest and then
/// dropped, since it belongs to a later interval.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn verify_storage_ranges(
    peer_id: H256,
    accounts: Vec<H256>,
    roots: &[H256],
    start: H256,
    limit: H256,
    reply: StorageReply,
    rtt: Duration,
) -> StorageRangeOutcome {
    let StorageRanges { slots, proof, .. } = match reply {
        Ok(ranges) => ranges,
        Err(failure) => {
            debug!(%peer_id, ?failure, "snap/2 storage range request failed");
            return StorageRangeOutcome::failed(peer_id, accounts, failure, rtt);
        }
    };
    // Exact RLP wire payload length (zero extra allocation).
    let wire_bytes =
        u64::try_from(slots.length().saturating_add(proof.length())).unwrap_or(u64::MAX);

    // Nothing at all, or a single account with nothing: the two shapes a
    // compliant server uses to say the requested account holds no slot at or
    // after `start`. Without a proof that is the peer not holding the root.
    // With one it can only be the proof that a resumed contract has no slot
    // left, because a contract with a non-empty root always has a first slot
    // to send.
    let is_empty_response = match slots.as_slice() {
        [] => true,
        [only] => only.is_empty(),
        _ => false,
    };
    if is_empty_response {
        if proof.is_empty() {
            debug!(%peer_id, "snap/2 peer does not hold the requested storage");
            return StorageRangeOutcome::failed(
                peer_id,
                accounts,
                RangeFailure::EmptyWithoutProof,
                rtt,
            );
        }
        return verify_empty_suffix(peer_id, accounts, roots, start, &proof, wire_bytes, rtt);
    }
    if slots.len() > accounts.len() {
        return StorageRangeOutcome::failed(peer_id, accounts, RangeFailure::InvalidProof, rtt);
    }

    let verify_start = Instant::now();
    let proof = encodable_to_proof(&proof);
    let last = slots.len() - 1;
    let mut served = Vec::with_capacity(slots.len());

    for (index, account_slots) in slots.into_iter().enumerate() {
        let (Some(account_hash), Some(root)) = (accounts.get(index), roots.get(index)) else {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            return StorageRangeOutcome::failed(peer_id, accounts, RangeFailure::InvalidProof, rtt);
        };
        if account_slots.is_empty() {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            return StorageRangeOutcome::failed(peer_id, accounts, RangeFailure::InvalidProof, rtt);
        }

        let hashes: Vec<H256> = account_slots.iter().map(|slot| slot.hash).collect();
        let encoded: Vec<Vec<u8>> = account_slots
            .iter()
            .map(|slot| slot.data.encode_to_vec())
            .collect();

        // Only the final account in a response may be cut short, and only that
        // one carries a proof. The rest are complete ranges.
        let should_continue = if index == last && !proof.is_empty() {
            match verify_range(*root, &start, &hashes, &encoded, &proof) {
                Ok(should_continue) => should_continue,
                Err(_) => {
                    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                    debug!(%peer_id, "snap/2 storage range failed verification");
                    return StorageRangeOutcome::failed(
                        peer_id,
                        accounts,
                        RangeFailure::InvalidProof,
                        rtt,
                    );
                }
            }
        } else {
            // Verified from the first key of the trie on: a peer may answer with the whole
            // trie even past the first interval.
            if verify_range(*root, &H256::zero(), &hashes, &encoded, &[]).is_err() {
                SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                debug!(%peer_id, "snap/2 storage range failed verification");
                return StorageRangeOutcome::failed(
                    peer_id,
                    accounts,
                    RangeFailure::InvalidProof,
                    rtt,
                );
            }
            false
        };

        // The interval ends once the peer has nothing more, or has reached
        // past `limit`; otherwise it resumes right after the last verified slot.
        let remaining = should_continue
            .then(|| hashes.last().copied())
            .flatten()
            .filter(|last_verified| *last_verified < limit)
            .and_then(next_hash)
            .filter(|next| *next <= limit);

        // Both bounds hold the interval to what this request owns: a reply
        // proving the whole trie reaches below `start`, and the slot proving
        // the right edge lies past `limit`.
        served.push(StorageServed {
            account_hash: *account_hash,
            slots: account_slots
                .into_iter()
                .filter(|slot| slot.hash >= start && slot.hash <= limit)
                .map(|slot| (slot.hash, slot.data))
                .collect(),
            remaining,
        });
    }
    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());

    let unserved = accounts[served.len()..].to_vec();
    StorageRangeOutcome {
        peer_id,
        served,
        unserved,
        failure: None,
        verified_bytes: wire_bytes,
        rtt,
    }
}

/// Check a reply holding no slot but a proof: valid only for a single
/// contract resumed past zero, where it proves the contract has no slot at or
/// after `start`, which finishes the interval.
fn verify_empty_suffix(
    peer_id: H256,
    accounts: Vec<H256>,
    roots: &[H256],
    start: H256,
    proof: &[bytes::Bytes],
    wire_bytes: u64,
    rtt: Duration,
) -> StorageRangeOutcome {
    let ([account_hash], [root]) = (accounts.as_slice(), roots) else {
        debug!(%peer_id, "snap/2 storage reply proved nothing for a batch of contracts");
        return StorageRangeOutcome::failed(peer_id, accounts, RangeFailure::InvalidProof, rtt);
    };
    if start.is_zero() {
        debug!(%peer_id, "snap/2 storage reply proved an empty contract with a non-empty root");
        return StorageRangeOutcome::failed(peer_id, accounts, RangeFailure::InvalidProof, rtt);
    }
    let verify_start = Instant::now();
    let verified = verify_range(*root, &start, &[], &[], &encodable_to_proof(proof));
    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
    // `Ok(false)`: the proof shows nothing at or after `start`. Anything else
    // claims slots the reply should have carried, or fails outright.
    if !matches!(verified, Ok(false)) {
        debug!(%peer_id, "snap/2 storage absence proof failed verification");
        return StorageRangeOutcome::failed(peer_id, accounts, RangeFailure::InvalidProof, rtt);
    }
    StorageRangeOutcome {
        peer_id,
        served: vec![StorageServed {
            account_hash: *account_hash,
            slots: Vec::new(),
            remaining: None,
        }],
        unserved: Vec::new(),
        failure: None,
        verified_bytes: wire_bytes,
        rtt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        snap::constants::HASH_MAX,
        sync::snap2::test_peer::{EmptyShape, State},
    };

    const PEER: H256 = H256::repeat_byte(0xee);
    const CONTRACT: H256 = H256::repeat_byte(0xc0);

    fn slot(byte: u8) -> H256 {
        H256::repeat_byte(byte)
    }

    /// A contract whose slots sit at `0x10…`, `0x20…`, … `0x50…`.
    fn contract() -> State {
        State::default().with_contract(
            CONTRACT,
            [0x10, 0x20, 0x30, 0x40, 0x50].map(|byte| (slot(byte), U256::from(byte))),
        )
    }

    fn verify(
        state: &State,
        accounts: &[H256],
        start: H256,
        limit: H256,
        reply: StorageReply,
    ) -> StorageRangeOutcome {
        let roots: Vec<H256> = accounts
            .iter()
            .map(|account| state.storage_root(*account))
            .collect();
        verify_storage_ranges(
            PEER,
            accounts.to_vec(),
            &roots,
            start,
            limit,
            reply,
            Duration::ZERO,
        )
    }

    fn served_slots(outcome: &StorageRangeOutcome) -> Vec<H256> {
        outcome
            .served
            .iter()
            .flat_map(|served| served.slots.iter().map(|(hash, _)| *hash))
            .collect()
    }

    /// A resumed contract with nothing left at or after `start` SHALL be
    /// completed by the proof of absence, whichever of the two empty shapes
    /// carries it, with no charge to the peer.
    #[test]
    fn a_proven_empty_suffix_completes_the_contract() {
        let state = contract();
        let start = slot(0x60);
        for shape in [EmptyShape::NoList, EmptyShape::EmptyList] {
            let reply = state.serve_storage(&[CONTRACT], start, HASH_MAX, 8, shape);
            assert!(!reply.proof.is_empty());
            let outcome = verify(&state, &[CONTRACT], start, HASH_MAX, Ok(reply));
            assert!(outcome.verified(), "{shape:?}: {:?}", outcome.failure);
            assert!(!outcome.invalid_proof());
            assert_eq!(outcome.served.len(), 1, "{shape:?}");
            assert_eq!(outcome.served[0].account_hash, CONTRACT);
            assert!(outcome.served[0].slots.is_empty());
            assert_eq!(outcome.served[0].remaining, None);
            assert!(outcome.unserved.is_empty());
        }
    }

    /// An empty reply without a proof SHALL be a plain failure to retry, not
    /// an invalid proof: it is how a peer says it lacks the root.
    #[test]
    fn an_empty_reply_without_proof_is_retried() {
        let state = contract();
        for slots in [Vec::new(), vec![Vec::new()]] {
            let outcome = verify(
                &state,
                &[CONTRACT],
                slot(0x60),
                HASH_MAX,
                Ok(StorageRanges {
                    id: 0,
                    slots,
                    proof: Vec::new(),
                }),
            );
            assert_eq!(outcome.failure, Some(RangeFailure::EmptyWithoutProof));
            assert!(!outcome.invalid_proof());
            assert!(outcome.served.is_empty());
            assert_eq!(outcome.unserved, vec![CONTRACT]);
        }
    }

    /// An absence proof SHALL be rejected as invalid when it hides slots, when
    /// it belongs to another trie, when it claims a contract with a non-empty
    /// root is empty from its first slot, or when it covers a batch.
    #[test]
    fn an_absence_proof_that_does_not_hold_is_invalid() {
        let state = contract();
        let other = State::default().with_contract(CONTRACT, [(slot(0x70), U256::one())]);

        // Slots `0x20…` onwards exist past this start.
        let hiding = state.serve_storage(&[CONTRACT], slot(0x60), HASH_MAX, 8, EmptyShape::NoList);
        let outcome = verify(
            &state,
            &[CONTRACT],
            slot(0x15),
            HASH_MAX,
            Ok(StorageRanges {
                id: 0,
                slots: Vec::new(),
                proof: state
                    .serve_storage(&[CONTRACT], slot(0x15), slot(0x15), 1, EmptyShape::NoList)
                    .proof,
            }),
        );
        assert_eq!(outcome.failure, Some(RangeFailure::InvalidProof));
        assert!(outcome.invalid_proof());

        let foreign = other.serve_storage(&[CONTRACT], slot(0x80), HASH_MAX, 8, EmptyShape::NoList);
        let outcome = verify(&state, &[CONTRACT], slot(0x80), HASH_MAX, Ok(foreign));
        assert_eq!(outcome.failure, Some(RangeFailure::InvalidProof));

        let from_zero = verify(
            &state,
            &[CONTRACT],
            H256::zero(),
            HASH_MAX,
            Ok(hiding.clone()),
        );
        assert_eq!(from_zero.failure, Some(RangeFailure::InvalidProof));

        let batch = verify(
            &state,
            &[CONTRACT, CONTRACT],
            slot(0x60),
            HASH_MAX,
            Ok(StorageRanges {
                id: 0,
                slots: vec![Vec::new()],
                proof: hiding.proof,
            }),
        );
        assert_eq!(batch.failure, Some(RangeFailure::InvalidProof));
    }

    /// A bounded request SHALL keep only the slots inside its interval. The
    /// slot past `limit` that proves the right edge is verified and dropped,
    /// and reaching it ends the interval.
    #[test]
    fn an_interval_keeps_its_own_slots_and_ends_at_its_limit() {
        let state = contract();
        let (start, limit) = (slot(0x18), slot(0x35));
        let reply = state.serve_storage(&[CONTRACT], start, limit, 8, EmptyShape::NoList);
        assert_eq!(
            reply.slots[0].last().map(|slot| slot.hash),
            Some(slot(0x40)),
            "the server reaches past the limit"
        );
        let outcome = verify(&state, &[CONTRACT], start, limit, Ok(reply));
        assert!(outcome.verified());
        assert_eq!(served_slots(&outcome), vec![slot(0x20), slot(0x30)]);
        assert_eq!(outcome.served[0].remaining, None);
    }

    /// An interval with no slot of its own SHALL be completed by the proof
    /// that the first slot after it lies past `limit`.
    #[test]
    fn an_empty_middle_interval_completes_with_nothing_kept() {
        let state = contract();
        let (start, limit) = (slot(0x21), slot(0x2f));
        let reply = state.serve_storage(&[CONTRACT], start, limit, 8, EmptyShape::NoList);
        let outcome = verify(&state, &[CONTRACT], start, limit, Ok(reply));
        assert!(outcome.verified(), "{:?}", outcome.failure);
        assert_eq!(outcome.served.len(), 1);
        assert!(outcome.served[0].slots.is_empty());
        assert_eq!(outcome.served[0].remaining, None);
    }

    /// A page cut short inside its interval SHALL resume right after its last
    /// slot, and never past `limit`.
    #[test]
    fn a_short_page_resumes_inside_its_interval() {
        let state = contract();
        let (start, limit) = (slot(0x18), slot(0x45));
        let reply = state.serve_storage(&[CONTRACT], start, limit, 2, EmptyShape::NoList);
        let outcome = verify(&state, &[CONTRACT], start, limit, Ok(reply));
        assert!(outcome.verified());
        assert_eq!(served_slots(&outcome), vec![slot(0x20), slot(0x30)]);
        assert_eq!(outcome.served[0].remaining, next_hash(slot(0x30)));

        // Cut short exactly at the limit: nothing of the interval is left.
        let limit = slot(0x30);
        let reply = state.serve_storage(&[CONTRACT], start, limit, 2, EmptyShape::NoList);
        let outcome = verify(&state, &[CONTRACT], start, limit, Ok(reply));
        assert_eq!(outcome.served[0].remaining, None);
    }

    /// A reply proving the whole trie without edge proofs SHALL be accepted,
    /// keeping only the slots at or after `start`: those below it belong to an
    /// interval already served.
    #[test]
    fn a_whole_trie_reply_keeps_only_slots_from_start() {
        let state = contract();
        let whole =
            state.serve_storage(&[CONTRACT], H256::zero(), HASH_MAX, 64, EmptyShape::NoList);
        assert!(whole.proof.is_empty());
        let start = slot(0x25);
        let outcome = verify(&state, &[CONTRACT], start, HASH_MAX, Ok(whole));
        assert!(outcome.verified(), "{:?}", outcome.failure);
        assert_eq!(
            served_slots(&outcome),
            vec![slot(0x30), slot(0x40), slot(0x50)]
        );
        assert_eq!(outcome.served[0].remaining, None);
    }

    /// A request that never got an answer SHALL keep the reason, so the
    /// download can tell a timeout from a transport error.
    #[test]
    fn a_failed_request_keeps_its_reason() {
        let state = contract();
        for failure in [RangeFailure::Timeout, RangeFailure::Transport] {
            let outcome = verify(&state, &[CONTRACT], H256::zero(), HASH_MAX, Err(failure));
            assert_eq!(outcome.failure, Some(failure));
            assert!(!outcome.invalid_proof());
            assert_eq!(outcome.unserved, vec![CONTRACT]);
        }
    }
}
