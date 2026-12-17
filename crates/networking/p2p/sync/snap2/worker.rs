//! Single range requests for the snap/2 download.
//!
//! These differ from their snap/1 counterparts only in shape: they answer with
//! a value instead of writing into the caller's bookkeeping, because the snap/2
//! driver schedules account and storage work against one shared frontier and
//! has to fold both kinds of answer into the same place.
//!
//! Both verify the response before returning it. `caps/snap.md` has every
//! response verified against the root the request named, and for storage that
//! root is the account's own, which is only correct while the account leaf that
//! carried it came from the same pivot. The driver guarantees that; these do
//! not check it.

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
        message::Message as RLPxMessage,
        snap::{AccountRange, GetAccountRange, GetStorageRanges, StorageRanges},
    },
    snap::{
        constants::HASH_MAX, encodable_to_proof, peer_scheduler::PeerRequestTuning,
        telemetry::SNAP_TELEMETRY,
    },
    sync::snap2::cursor::next_hash,
};
use std::time::{Duration, Instant};

/// What one account-range request produced.
pub struct AccountRangeOutcome {
    pub peer_id: H256,
    pub accounts: Vec<(H256, AccountState)>,
    /// Where to resume, or `None` once the range is served in full.
    pub remaining: Option<H256>,
    /// False when the peer failed to answer or answered unverifiably, in which
    /// case `accounts` is empty and `remaining` still covers the whole range.
    pub verified: bool,
    pub invalid_proof: bool,
    pub verified_bytes: u64,
    pub rtt: Duration,
}

/// One account's slots from a storage-range request.
pub struct StorageServed {
    pub account_hash: H256,
    pub slots: Vec<(H256, U256)>,
    /// Where to resume, for a contract too large to be served in one response.
    pub remaining: Option<H256>,
}

/// What one storage-range request produced.
pub struct StorageRangeOutcome {
    pub peer_id: H256,
    pub served: Vec<StorageServed>,
    /// Requested accounts the response did not reach. A peer may truncate from
    /// the tail, so these are simply re-requested.
    pub unserved: Vec<H256>,
    pub verified: bool,
    pub invalid_proof: bool,
    pub verified_bytes: u64,
    pub rtt: Duration,
}

/// Request the accounts in `[start, end]` at `pivot`'s state root.
#[allow(clippy::too_many_arguments)]
pub async fn request_account_range(
    peer_id: H256,
    mut connection: PeerConnection,
    permit: RequestPermit,
    tuning: PeerRequestTuning,
    pivot: &BlockHeader,
    start: H256,
    end: H256,
) -> AccountRangeOutcome {
    let wait_start = Instant::now();
    let state_root = pivot.state_root;
    let response = connection
        .outgoing_request(
            RLPxMessage::GetAccountRange(GetAccountRange {
                id: rand::random(),
                root_hash: state_root,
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
    let rtt = wait_start.elapsed();

    let failed = |invalid_proof: bool| AccountRangeOutcome {
        peer_id,
        accounts: Vec::new(),
        remaining: Some(start),
        verified: false,
        invalid_proof,
        verified_bytes: 0,
        rtt,
    };

    let Ok(RLPxMessage::AccountRange(AccountRange {
        accounts, proof, ..
    })) = response
    else {
        debug!(%peer_id, "snap/2 account range request failed");
        return failed(false);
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
        return failed(false);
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
    let Ok(should_continue) = verify_range(
        state_root,
        &start,
        &hashes,
        &encoded,
        &encodable_to_proof(&proof),
    ) else {
        SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
        debug!(%peer_id, "snap/2 account range failed verification");
        return failed(true);
    };
    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());

    // The peer may overshoot the requested limit; anything past it belongs to
    // the next range and is dropped rather than double-counted.
    let accounts: Vec<(H256, AccountState)> = accounts
        .into_iter()
        .filter(|unit| unit.hash <= end)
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
        verified: true,
        invalid_proof: false,
        verified_bytes: wire_bytes,
        rtt,
    }
}

/// Request storage for `accounts`, verifying each against the matching entry in
/// `roots`.
///
/// `start` is the first slot hash wanted. It is only meaningful for a single
/// account, since the request carries one starting hash for the whole batch, so
/// a resuming contract is requested on its own.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]
pub async fn request_storage_ranges(
    peer_id: H256,
    mut connection: PeerConnection,
    permit: RequestPermit,
    tuning: PeerRequestTuning,
    pivot: &BlockHeader,
    accounts: Vec<H256>,
    roots: Vec<H256>,
    start: H256,
) -> StorageRangeOutcome {
    let wait_start = Instant::now();
    let response = connection
        .outgoing_request(
            RLPxMessage::GetStorageRanges(GetStorageRanges {
                id: rand::random(),
                root_hash: pivot.state_root,
                account_hashes: accounts.clone(),
                starting_hash: start,
                limit_hash: HASH_MAX,
                response_bytes: tuning
                    .response_bytes
                    .min(crate::snap::client::MAX_STORAGE_RANGE_REQUEST_BYTES),
            }),
            tuning.timeout,
        )
        .await;
    drop(permit);
    let rtt = wait_start.elapsed();

    let failed = |accounts: Vec<H256>, invalid_proof: bool| StorageRangeOutcome {
        peer_id,
        served: Vec::new(),
        unserved: accounts,
        verified: false,
        invalid_proof,
        verified_bytes: 0,
        rtt,
    };

    let Ok(RLPxMessage::StorageRanges(StorageRanges { slots, proof, .. })) = response else {
        debug!(%peer_id, "snap/2 storage range request failed");
        return failed(accounts, false);
    };
    // A contract resumed part-way through its slots may have none left from `start` on, once
    // the pivot has moved. The peer then answers with the contract's empty slot list, or with
    // no list at all, and the proof of that. Only a proof that no slot is left completes the
    // contract.
    let no_slots =
        slots.is_empty() || (slots.len() == 1 && slots.first().is_some_and(Vec::is_empty));
    if no_slots
        && !proof.is_empty()
        && let (&[account_hash], &[root]) = (accounts.as_slice(), roots.as_slice())
    {
        let verify_start = Instant::now();
        let wire_bytes =
            u64::try_from(slots.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
        let none_left = matches!(
            verify_range(root, &start, &[], &[], &encodable_to_proof(&proof)),
            Ok(false)
        );
        SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
        if !none_left {
            debug!(%peer_id, "snap/2 empty storage range failed verification");
            return failed(accounts, true);
        }
        return StorageRangeOutcome {
            peer_id,
            served: vec![StorageServed {
                account_hash,
                slots: Vec::new(),
                remaining: None,
            }],
            unserved: Vec::new(),
            verified: true,
            invalid_proof: false,
            verified_bytes: wire_bytes,
            rtt,
        };
    }
    if slots.is_empty() {
        return failed(accounts, false);
    }
    if slots.len() > accounts.len() {
        return failed(accounts, true);
    }

    let verify_start = Instant::now();
    // Exact RLP wire payload length (zero extra allocation).
    let wire_bytes =
        u64::try_from(slots.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
    let proof = encodable_to_proof(&proof);
    let last = slots.len() - 1;
    let mut served = Vec::with_capacity(slots.len());

    for (index, account_slots) in slots.into_iter().enumerate() {
        if account_slots.is_empty() {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            return failed(accounts, true);
        }
        let (Some(account_hash), Some(root)) = (accounts.get(index), roots.get(index)) else {
            SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
            return failed(accounts, true);
        };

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
                    return failed(accounts, true);
                }
            }
        } else {
            if verify_range(*root, &start, &hashes, &encoded, &[]).is_err() {
                SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());
                debug!(%peer_id, "snap/2 storage range failed verification");
                return failed(accounts, true);
            }
            false
        };

        served.push(StorageServed {
            account_hash: *account_hash,
            slots: account_slots
                .into_iter()
                .map(|slot| (slot.hash, slot.data))
                .collect(),
            remaining: should_continue
                .then(|| hashes.last().copied().and_then(next_hash))
                .flatten(),
        });
    }
    SNAP_TELEMETRY.record_verify_cpu(verify_start.elapsed());

    let unserved = accounts[served.len()..].to_vec();
    StorageRangeOutcome {
        peer_id,
        served,
        unserved,
        verified: true,
        invalid_proof: false,
        verified_bytes: wire_bytes,
        rtt,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        peer_handler::PeerHandler,
        rlpx::{p2p::SUPPORTED_SNAP_CAPABILITIES, snap::StorageSlot},
        snap::{
            client::storage_range_tail_tests::{State, after, before, connect_peer, state},
            process_storage_ranges_request,
        },
    };
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    /// Requests the slots of `accounts` from `start` on, each verified against `storage_root`,
    /// from one peer. The peer answers as a node holding `state` does, through
    /// `process_storage_ranges_request`, after `alter` changes the reply.
    pub(in crate::sync::snap2) async fn request_slots(
        state: &State,
        accounts: Vec<H256>,
        storage_root: H256,
        start: H256,
        alter: impl FnOnce(&mut StorageRanges),
    ) -> (PeerHandler, StorageRangeOutcome) {
        let (peers, _, replies, mut outbound) = connect_peer(&state.store).await;
        let (peer_id, connection, permit, tuning, _in_flight) = peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await
            .expect("peer table")
            .expect("a peer");
        let pivot = BlockHeader {
            state_root: state.root,
            ..Default::default()
        };
        let answer = async {
            let request = loop {
                let item = outbound.recv().await.expect("a storage range request");
                if let RLPxMessage::GetStorageRanges(request) = item.message {
                    break request;
                }
            };
            let mut reply = process_storage_ranges_request(request, state.store.clone())
                .await
                .expect("storage ranges");
            alter(&mut reply);
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .expect("permit");
            replies
                .incoming_message_for_test(RLPxMessage::StorageRanges(reply), permit)
                .expect("deliver the reply");
        };
        let roots = vec![storage_root; accounts.len()];
        let (outcome, ()) = tokio::join!(
            request_storage_ranges(
                peer_id, connection, permit, tuning, &pivot, accounts, roots, start
            ),
            answer
        );
        (peers, outcome)
    }

    /// The hash after the account's last slot, where a contract whose storage shrank resumes.
    pub(in crate::sync::snap2) fn past_the_last_slot(state: &State) -> H256 {
        after(*state.slots.last().expect("slot"))
    }

    /// The hash right before the account's last slot, so one slot is left.
    pub(in crate::sync::snap2) fn before_the_last_slot(state: &State) -> H256 {
        before(*state.slots.last().expect("slot"))
    }

    /// The contract is complete: served with no slot and nothing left to resume.
    fn assert_complete(state: &State, outcome: StorageRangeOutcome) {
        assert!(outcome.verified);
        assert!(!outcome.invalid_proof);
        assert!(outcome.verified_bytes > 0);
        assert!(outcome.unserved.is_empty());
        let [served] = outcome.served.as_slice() else {
            panic!("one account must be served, got {}", outcome.served.len());
        };
        assert_eq!(served.account_hash, state.account);
        assert!(served.slots.is_empty());
        assert_eq!(served.remaining, None);
    }

    /// Nothing is served, and every requested account is still owed.
    fn assert_refused(outcome: &StorageRangeOutcome, accounts: &[H256], invalid_proof: bool) {
        assert!(!outcome.verified);
        assert_eq!(outcome.invalid_proof, invalid_proof);
        assert!(outcome.served.is_empty());
        assert_eq!(outcome.unserved, accounts);
    }

    /// A contract resumed past its last slot is complete on its empty slot list and the proof
    /// that no slot is left, as the storage-range server answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_slot_list_with_its_proof_completes_the_contract() {
        for slots in [1, 4] {
            let state = state(slots).await;
            let start = past_the_last_slot(&state);
            let (_, outcome) = request_slots(
                &state,
                vec![state.account],
                state.storage_root,
                start,
                |reply| {
                    assert!(matches!(reply.slots.as_slice(), [list] if list.is_empty()));
                    assert!(!reply.proof.is_empty());
                },
            )
            .await;
            assert_complete(&state, outcome);
        }
    }

    /// So it is when the peer sends the proof alone, with no slot list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proof_without_a_slot_list_completes_the_contract() {
        for slots in [1, 4] {
            let state = state(slots).await;
            let start = past_the_last_slot(&state);
            let (_, outcome) = request_slots(
                &state,
                vec![state.account],
                state.storage_root,
                start,
                |reply| {
                    reply.slots.clear();
                    assert!(!reply.proof.is_empty());
                },
            )
            .await;
            assert_complete(&state, outcome);
        }
    }

    /// Asks for the slots from right before the last one, and from past it against another
    /// storage root, and has the peer answer both with `slots` and its honest proof: one holds
    /// a slot of the range, the other is not of the root.
    async fn assert_invalid_proofs_are_refused(slots: Vec<Vec<StorageSlot>>) {
        for count in [1, 4] {
            let state = state(count).await;
            for (storage_root, start) in [
                (state.storage_root, before_the_last_slot(&state)),
                (H256::repeat_byte(0x42), past_the_last_slot(&state)),
            ] {
                let accounts = vec![state.account];
                let (_, outcome) =
                    request_slots(&state, accounts.clone(), storage_root, start, |reply| {
                        assert!(!reply.proof.is_empty());
                        reply.slots = slots.clone();
                    })
                    .await;
                assert_refused(&outcome, &accounts, true);
            }
        }
    }

    /// An empty slot list is not believed when its proof shows a slot at or after the first
    /// one requested, or does not verify.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_slot_list_with_an_invalid_proof_is_refused() {
        assert_invalid_proofs_are_refused(vec![vec![]]).await;
    }

    /// Nor is such a proof without a slot list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_invalid_proof_without_a_slot_list_is_refused() {
        assert_invalid_proofs_are_refused(vec![]).await;
    }

    /// An empty answer without a proof completes nothing, and neither does one to a request of
    /// several accounts, though its proof shows that the first has no slot left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_proven_answer_for_one_account_completes_it() {
        let state = state(4).await;
        let start = past_the_last_slot(&state);
        let one = vec![state.account];
        let (_, outcome) = request_slots(&state, one.clone(), state.storage_root, start, |reply| {
            reply.slots.clear();
            reply.proof.clear();
        })
        .await;
        assert_refused(&outcome, &one, false);

        let mut proof = Vec::new();
        request_slots(&state, one, state.storage_root, start, |reply| {
            proof = reply.proof.clone();
        })
        .await;
        assert!(!proof.is_empty());
        let two = vec![state.account; 2];
        for (slots, invalid_proof) in [(vec![], false), (vec![vec![]], true)] {
            let (_, outcome) =
                request_slots(&state, two.clone(), state.storage_root, start, |reply| {
                    reply.slots = slots;
                    reply.proof = proof.clone();
                })
                .await;
            assert_refused(&outcome, &two, invalid_proof);
        }
    }
}
