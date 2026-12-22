//! Pillar 2: 16-Shard Progressive Verified History via Bottom-Up Temporal Merkle Sweep.
//!
//! Instead of re-executing EVM opcodes or re-walking the entire state trie independently at every
//! block `0..=D`, this engine partitions account + storage reverse-diff histories by the first
//! nibble of `account_hash` (`shard in 0..16`), validates reverse-diff ordering/uniqueness,
//! reconstructs canonical Ethereum MPT commitments at EVERY block `0..=D` (including storage
//! tries, embedded `<32B` MPT children, singleton/extension/branch transitions, deletions, and
//! storage wipes), and verifies each shard commitment against `MERKLE_BLOCK_ROOT[B]` (itself
//! verified against canonical `header[B].state_root`).
//!
//! Once shard `s` passes all blocks `0..=D`, it is atomically promoted to 100% local serving via
//! [`crate::hypersync::ShardPromotionState`].

use std::collections::{BTreeMap, BTreeSet};

use ethrex_common::{
    H256,
    types::{AccountState, BlockNumber},
    utils::keccak,
};
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::error::StoreError;
use ethrex_trie::EMPTY_TRIE_HASH;

use crate::native_merkle::{
    HistoricalRootSummary, HistoricalSubtree, build_bucket_mpt_summary_only, combine_16_subtrees,
    finalize_root_summary,
};

/// Reverse-diff history of a single flat key (account or storage slot):
/// - `live_value`: value at the durable tip `end_block` (`None` if absent at `end_block`).
/// - `changes`: strictly ascending `(block_number, previous_value)` records where `previous_value`
///   is the value held *before* `block_number` modified the key (`None` if created at `block_number`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseDiffKeyHistory {
    pub key: H256,
    pub live_value: Option<Vec<u8>>,
    pub changes: Vec<(BlockNumber, Option<Vec<u8>>)>,
}

/// Complete reverse-diff history for one first-nibble account shard (`shard in 0..16`).
#[derive(Debug, Clone)]
pub struct ShardReverseHistory {
    pub shard: u8,
    pub start_block: BlockNumber,
    pub end_block: BlockNumber,
    /// Account reverse-diff histories (every key MUST have `key.as_bytes()[0] >> 4 == shard`).
    pub accounts: Vec<ReverseDiffKeyHistory>,
    /// Per-account storage reverse-diff histories (`account_hash -> slot histories`).
    pub storages: BTreeMap<H256, Vec<ReverseDiffKeyHistory>>,
}

/// Verification report for one shard Temporal Merkle Sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardSweepReport {
    pub shard: u8,
    pub blocks_verified: u64,
    pub accounts_checked: u64,
    pub storage_slots_checked: u64,
    /// Deterministic commitment digest over all verified block shard commitments.
    pub shard_commitment_digest: H256,
}

/// A key's value at the start block, then each later value with the block that set it. `None` is
/// an absent key.
type ForwardTimeline = (Option<Vec<u8>>, Vec<(BlockNumber, Option<Vec<u8>>)>);

/// Validates reverse-diff key invariants and converts a reverse-diff history into forward
/// chronological transitions `BTreeMap<BlockNumber, Option<Vec<u8>>>` (exact state at `start_block`
/// plus every block `b in (start_block, end_block]` where the key changed).
///
/// Fails closed on:
/// - duplicate or out-of-order block numbers,
/// - changes outside `(start_block, end_block]`.
fn reverse_diffs_to_forward_timeline(
    hist: &ReverseDiffKeyHistory,
    start_block: BlockNumber,
    end_block: BlockNumber,
) -> Result<ForwardTimeline, StoreError> {
    let mut prev_blk: Option<BlockNumber> = None;
    for &(blk, _) in &hist.changes {
        if blk <= start_block || blk > end_block {
            return Err(StoreError::Custom(format!(
                "reverse-diff entry for key {:#x} at block {blk} is outside ({start_block}, {end_block}]",
                hist.key
            )));
        }
        if let Some(p) = prev_blk
            && blk <= p
        {
            return Err(StoreError::Custom(format!(
                "duplicate or out-of-order reverse-diff for key {:#x}: block {blk} after {p}",
                hist.key
            )));
        }
        prev_blk = Some(blk);
    }

    if hist.changes.is_empty() {
        return Ok((hist.live_value.clone(), Vec::new()));
    }

    // At `start_block`, the value is the `previous_value` recorded by the FIRST change `> start_block`.
    let initial = hist.changes[0].1.clone();
    let mut forward = Vec::with_capacity(hist.changes.len());
    for i in 0..hist.changes.len() {
        let change_block = hist.changes[i].0;
        // Post-value after `change_block` is the `previous_value` of the NEXT change, or
        // `live_value` if this is the last change up to `end_block`.
        let post_val = if i + 1 < hist.changes.len() {
            hist.changes[i + 1].1.clone()
        } else {
            hist.live_value.clone()
        };
        forward.push((change_block, post_val));
    }
    Ok((initial, forward))
}

/// Reconstructs the canonical Ethereum MPT [`HistoricalSubtree`] commitment for a single
/// first-nibble account shard (`0..16`) given the full map of live accounts in that shard
/// (`hashed_address -> rlp_account`).
///
/// Reuses `native_merkle::build_bucket_mpt_summary_only` directly so branch collapse, extensions,
/// and `< 32 B` embedded MPT nodes match EthrexDB v6's `MERKLE_BLOCK_ROOT` bit-for-bit.
pub fn compute_shard_subtree(
    shard: u8,
    accounts_in_shard: &BTreeMap<H256, Vec<u8>>,
) -> Result<HistoricalSubtree, StoreError> {
    if shard >= 16 {
        return Err(StoreError::Custom(format!(
            "invalid shard index {shard} (must be 0..16)"
        )));
    }
    let mut entries: Vec<(H256, Vec<u8>)> = Vec::with_capacity(accounts_in_shard.len());
    for (&acct_hash, rlp) in accounts_in_shard {
        if (acct_hash.as_bytes()[0] >> 4) != shard {
            return Err(StoreError::Custom(format!(
                "account {acct_hash:#x} does not belong to first-nibble shard {shard:#x}"
            )));
        }
        entries.push((acct_hash, rlp.clone()));
    }
    Ok(build_bucket_mpt_summary_only(&[shard], &entries))
}

/// Computes the exact Ethereum storage trie root for one contract from its current slot map
/// (`hashed_slot -> rlp_u256`).
pub fn compute_storage_root(slots: &BTreeMap<H256, Vec<u8>>) -> Result<H256, StoreError> {
    if slots.is_empty() {
        return Ok(EMPTY_TRIE_HASH);
    }
    let entries: Vec<(H256, Vec<u8>)> = slots.iter().map(|(&k, v)| (k, v.clone())).collect();
    let summary = build_bucket_mpt_summary_only(&[], &entries);
    let mut nodes = Vec::new();
    finalize_root_summary(
        &summary,
        &mut |key| {
            slots
                .get(&key)
                .cloned()
                .ok_or_else(|| StoreError::Custom(format!("missing storage singleton {key:#x}")))
        },
        &mut nodes,
    )
}

/// Computes the exact canonical Ethereum `state_root` of a [`HistoricalRootSummary`] using
/// `lookup_singleton` to resolve any depth-1 singleton leaf values.
pub fn compute_summary_state_root(
    summary: &HistoricalRootSummary,
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
) -> Result<H256, StoreError> {
    let mut nodes = Vec::new();
    match summary {
        HistoricalRootSummary::Empty => Ok(EMPTY_TRIE_HASH),
        HistoricalRootSummary::Single(sub) => {
            finalize_root_summary(sub, lookup_singleton, &mut nodes)
        }
        HistoricalRootSummary::Branch16(children) => {
            let root_sub = combine_16_subtrees(&[], children, lookup_singleton, &mut nodes)?;
            finalize_root_summary(&root_sub, lookup_singleton, &mut nodes)
        }
        HistoricalRootSummary::SameAsParent => Err(StoreError::Custom(
            "unresolved SameAsParent summary cannot hash directly to state_root".into(),
        )),
    }
}

/// Verifies a `HistoricalRootSummary` (`MERKLE_BLOCK_ROOT[B]`) independently against canonical
/// `expected_state_root` and extracts the expected [`HistoricalSubtree`] commitment for `shard`.
///
/// Crucially, `lookup_singleton` resolves any singleton inside `shard` from the verifier's own
/// reconstructed shard state, guaranteeing that tampering with a singleton account's balance,
/// nonce, `storage_root`, or `code_hash` fails `computed_root != expected_state_root` immediately.
pub fn extract_authenticated_shard_commitment(
    summary: &HistoricalRootSummary,
    expected_state_root: H256,
    shard: u8,
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
) -> Result<HistoricalSubtree, StoreError> {
    let computed_root = compute_summary_state_root(summary, lookup_singleton)?;
    if computed_root != expected_state_root {
        return Err(StoreError::Custom(format!(
            "MERKLE_BLOCK_ROOT summary hashes to {computed_root:#x} != canonical state_root {expected_state_root:#x}"
        )));
    }
    match summary {
        HistoricalRootSummary::Empty => Ok(HistoricalSubtree::Empty),
        HistoricalRootSummary::Single(sub) => match sub {
            HistoricalSubtree::Empty => Ok(HistoricalSubtree::Empty),
            HistoricalSubtree::Singleton { key } => {
                if (key.as_bytes()[0] >> 4) == shard {
                    Ok(sub.clone())
                } else {
                    Ok(HistoricalSubtree::Empty)
                }
            }
            HistoricalSubtree::Branch { branch_path, .. } => {
                if branch_path.first().copied() == Some(shard) {
                    Ok(sub.clone())
                } else {
                    Ok(HistoricalSubtree::Empty)
                }
            }
        },
        HistoricalRootSummary::Branch16(children) => Ok(children[usize::from(shard)].clone()),
        HistoricalRootSummary::SameAsParent => Err(StoreError::Custom(
            "unresolved SameAsParent summary passed to temporal shard verifier".into(),
        )),
    }
}

/// Runs a complete bottom-up **Temporal Merkle Sweep** over one first-nibble shard (`shard in
/// 0..16`) across EVERY block `start_block..=end_block`, verifying:
/// 1. Every account and storage key belongs to `shard` and has strictly valid reverse-diff history.
/// 2. Every account's `storage_root` at every block agrees with its reconstructed storage trie
///    (catching omitted storage diffs, wrong storage values, and storage-wipe/recreation bugs!).
/// 3. The reconstructed shard subtree commitment at EVERY block `b in start_block..=end_block`
///    equals the authenticated `MERKLE_BLOCK_ROOT[b]` child for `shard` (itself verified against
///    canonical `expected_state_roots[b]`).
///
/// `external_singletons` provides RLP values ONLY for singleton shards OTHER than `history.shard`
/// when `MERKLE_BLOCK_ROOT[b]` contains singleton children in other first-nibble shards (typical
/// only near early blocks; Mainnet shards after early blocks all contain >1 account).
pub fn verify_shard_temporal_sweep(
    history: &ShardReverseHistory,
    expected_state_roots: &BTreeMap<BlockNumber, H256>,
    block_root_summaries: &BTreeMap<BlockNumber, HistoricalRootSummary>,
    external_singletons: &BTreeMap<BlockNumber, BTreeMap<H256, Vec<u8>>>,
) -> Result<ShardSweepReport, StoreError> {
    if history.shard >= 16 {
        return Err(StoreError::Custom(format!(
            "invalid shard {} (must be 0..16)",
            history.shard
        )));
    }
    let start = history.start_block;
    let end = history.end_block;
    if start > end {
        return Err(StoreError::Custom(format!(
            "invalid sweep range {start}..={end}"
        )));
    }

    // 1. Convert account & storage reverse diffs into initial states + per-block forward delta queues.
    let mut cur_accounts: BTreeMap<H256, Vec<u8>> = BTreeMap::new();
    type AccountEvent = (H256, Option<Vec<u8>>);
    let mut acct_events: BTreeMap<BlockNumber, Vec<AccountEvent>> = BTreeMap::new();
    let mut seen_accts: BTreeSet<H256> = BTreeSet::new();

    for acct_hist in &history.accounts {
        if (acct_hist.key.as_bytes()[0] >> 4) != history.shard {
            return Err(StoreError::Custom(format!(
                "account {:#x} in shard {} history has wrong first nibble",
                acct_hist.key, history.shard
            )));
        }
        if !seen_accts.insert(acct_hist.key) {
            return Err(StoreError::Custom(format!(
                "duplicate account history entry for {:#x}",
                acct_hist.key
            )));
        }
        let (init, changes) = reverse_diffs_to_forward_timeline(acct_hist, start, end)?;
        if let Some(v) = init {
            cur_accounts.insert(acct_hist.key, v);
        }
        for (blk, post) in changes {
            acct_events
                .entry(blk)
                .or_default()
                .push((acct_hist.key, post));
        }
    }

    let mut cur_storages: BTreeMap<H256, BTreeMap<H256, Vec<u8>>> = BTreeMap::new();
    type StorageEvent = (H256, H256, Option<Vec<u8>>);
    let mut storage_events: BTreeMap<BlockNumber, Vec<StorageEvent>> = BTreeMap::new();
    let mut total_slots_checked = 0u64;

    for (&acct_hash, slot_hists) in &history.storages {
        if (acct_hash.as_bytes()[0] >> 4) != history.shard {
            return Err(StoreError::Custom(format!(
                "storage owner {acct_hash:#x} in shard {} history has wrong first nibble",
                history.shard
            )));
        }
        let mut seen_slots: BTreeSet<H256> = BTreeSet::new();
        for sh in slot_hists {
            if !seen_slots.insert(sh.key) {
                return Err(StoreError::Custom(format!(
                    "duplicate storage slot history {:#x} for account {acct_hash:#x}",
                    sh.key
                )));
            }
            total_slots_checked += 1;
            let (init, changes) = reverse_diffs_to_forward_timeline(sh, start, end)?;
            if let Some(v) = init {
                cur_storages.entry(acct_hash).or_default().insert(sh.key, v);
            }
            for (blk, post) in changes {
                storage_events
                    .entry(blk)
                    .or_default()
                    .push((acct_hash, sh.key, post));
            }
        }
    }

    // 2. Verify initial storage roots at `start_block` for all accounts with storage.
    let mut cached_storage_roots: BTreeMap<H256, H256> = BTreeMap::new();
    for (&acct_hash, acct_rlp) in &cur_accounts {
        let acct = AccountState::decode(acct_rlp)?;
        let expected_sr = acct.storage_root;
        let actual_sr = cur_storages
            .get(&acct_hash)
            .map(compute_storage_root)
            .transpose()?
            .unwrap_or(EMPTY_TRIE_HASH);
        if actual_sr != expected_sr {
            return Err(StoreError::Custom(format!(
                "storage_root mismatch at start block {start} for account {acct_hash:#x}: \
                 reconstructed {actual_sr:#x} != account {expected_sr:#x}"
            )));
        }
        cached_storage_roots.insert(acct_hash, actual_sr);
    }

    // 3. Sweep block-by-block across `start..=end`, recomputing ONLY dirty accounts/storages and
    //    reusing unchanged shard commitments across quiet blocks!
    let mut cur_shard_subtree = compute_shard_subtree(history.shard, &cur_accounts)?;
    let mut digest_buf = Vec::new();
    let mut blocks_verified = 0u64;

    for blk in start..=end {
        if blk > start {
            let mut dirty_storage_accts: BTreeSet<H256> = BTreeSet::new();
            let mut shard_dirty = false;

            if let Some(s_evs) = storage_events.remove(&blk) {
                for (acct_hash, slot_hash, post) in s_evs {
                    match post {
                        Some(v) => {
                            cur_storages
                                .entry(acct_hash)
                                .or_default()
                                .insert(slot_hash, v);
                        }
                        None => {
                            if let Some(m) = cur_storages.get_mut(&acct_hash) {
                                m.remove(&slot_hash);
                                if m.is_empty() {
                                    cur_storages.remove(&acct_hash);
                                }
                            }
                        }
                    }
                    dirty_storage_accts.insert(acct_hash);
                }
            }

            if let Some(a_evs) = acct_events.remove(&blk) {
                shard_dirty = true;
                for (acct_hash, post) in a_evs {
                    match post {
                        Some(v) => {
                            cur_accounts.insert(acct_hash, v);
                            dirty_storage_accts.insert(acct_hash);
                        }
                        None => {
                            cur_accounts.remove(&acct_hash);
                            cached_storage_roots.remove(&acct_hash);
                            // Ensure deleted account has no stale live storage left behind.
                            if cur_storages.get(&acct_hash).is_some_and(|m| !m.is_empty()) {
                                return Err(StoreError::Custom(format!(
                                    "deleted account {acct_hash:#x} at block {blk} still has non-empty storage slots"
                                )));
                            }
                        }
                    }
                }
            }

            // Verify storage_root consistency for every account touched in `blk`.
            for acct_hash in dirty_storage_accts {
                if let Some(acct_rlp) = cur_accounts.get(&acct_hash) {
                    let acct = AccountState::decode(acct_rlp)?;
                    let actual_sr = cur_storages
                        .get(&acct_hash)
                        .map(compute_storage_root)
                        .transpose()?
                        .unwrap_or(EMPTY_TRIE_HASH);
                    if actual_sr != acct.storage_root {
                        return Err(StoreError::Custom(format!(
                            "storage_root mismatch at block {blk} for account {acct_hash:#x}: \
                             reconstructed {actual_sr:#x} != account {:#x}",
                            acct.storage_root
                        )));
                    }
                    cached_storage_roots.insert(acct_hash, actual_sr);
                } else if cur_storages.get(&acct_hash).is_some_and(|m| !m.is_empty()) {
                    return Err(StoreError::Custom(format!(
                        "orphan storage write at block {blk} for absent account {acct_hash:#x}"
                    )));
                }
            }

            if shard_dirty {
                cur_shard_subtree = compute_shard_subtree(history.shard, &cur_accounts)?;
            }
        }

        let &expected_root = expected_state_roots.get(&blk).ok_or_else(|| {
            StoreError::Custom(format!("missing canonical state_root for block {blk}"))
        })?;
        let summary = block_root_summaries.get(&blk).ok_or_else(|| {
            StoreError::Custom(format!("missing MERKLE_BLOCK_ROOT summary for block {blk}"))
        })?;
        let expected_shard = extract_authenticated_shard_commitment(
            summary,
            expected_root,
            history.shard,
            &mut |key| {
                if (key.as_bytes()[0] >> 4) == history.shard {
                    cur_accounts.get(&key).cloned().ok_or_else(|| {
                        StoreError::Custom(format!(
                            "missing reconstructed singleton {key:#x} in shard {} at block {blk}",
                            history.shard
                        ))
                    })
                } else {
                    external_singletons
                        .get(&blk)
                        .and_then(|m| m.get(&key))
                        .cloned()
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "missing external singleton {key:#x} for root check at block {blk}"
                            ))
                        })
                }
            },
        )?;
        if cur_shard_subtree != expected_shard {
            return Err(StoreError::Custom(format!(
                "temporal sweep shard {} commitment mismatch at block {blk}: \
                 reconstructed {:?} != authenticated {:?}",
                history.shard, cur_shard_subtree, expected_shard
            )));
        }

        digest_buf.extend_from_slice(&blk.to_be_bytes());
        digest_buf.extend_from_slice(&expected_root.0);
        blocks_verified += 1;
    }

    Ok(ShardSweepReport {
        shard: history.shard,
        blocks_verified,
        accounts_checked: history.accounts.len() as u64,
        storage_slots_checked: total_slots_checked,
        shard_commitment_digest: keccak(&digest_buf),
    })
}
