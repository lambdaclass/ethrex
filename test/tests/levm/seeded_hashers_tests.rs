//! Every map whose keys a block can choose hashes them with a seed of its own, so keys
//! crafted to share one bucket under an unseeded hasher such as FxHash land apart.
//! `ethrex_common::seeded_hash` tests how the seeded hasher spreads such keys; these tests
//! take each map as production code builds it and check that it is seeded at all.

use std::{hash::BuildHasher, sync::Arc};

use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountUpdate,
        block_access_list::{
            AccountChanges, BalSynthesisItem, BlockAccessList, BlockAccessListRecorder, SlotChange,
        },
    },
};
use ethrex_levm::{
    account::LevmAccount,
    call_frame::CallFrameBackup,
    db::gen_db::GeneralizedDatabase,
    vm::{AccessedAddresses, AccessedStorageSlots},
};

use super::test_db::TestDatabase;

/// Fails if `state` hashes a key like a fresh instance of its type does. Every instance of
/// an unseeded hasher agrees on every key, so a key crafted for one bucket of one map lands
/// in that bucket in all of them.
#[track_caller]
fn assert_seeded<S: BuildHasher + Default>(state: &S) {
    let key = H256::repeat_byte(0x5a);
    assert_ne!(
        state.hash_one(key),
        S::default().hash_one(key),
        "this map hashes its keys without a seed of its own"
    );
}

#[test]
fn levm_account_storage_is_seeded() {
    assert_seeded(LevmAccount::default().storage.hasher());
}

#[test]
fn generalized_database_maps_are_seeded() {
    // Code is keyed by its hash, but deployed code can be ground into a bucket and called
    // again for 100 gas, with every call looking its code up by hash.
    let db = GeneralizedDatabase::new(Arc::new(TestDatabase::new()));
    assert_seeded(db.current_accounts_state.hasher());
    assert_seeded(db.initial_accounts_state.hasher());
    assert_seeded(db.codes.hasher());
    assert_seeded(db.code_metadata.hasher());
}

#[test]
fn call_frame_backup_is_seeded() {
    let backup = CallFrameBackup::default();
    assert_seeded(backup.original_accounts_info.hasher());
    assert_seeded(backup.original_account_storage_slots.hasher());
}

#[test]
fn accessed_addresses_and_slots_are_seeded() {
    assert_seeded(AccessedAddresses::default().hasher());
    let slots = AccessedStorageSlots::default();
    assert_seeded(slots.hasher());
}

#[test]
fn storage_original_values_are_seeded() {
    // Original storage values are co-located with warmth inside `AccessedStorageSlots`.
    assert_seeded(AccessedStorageSlots::default().hasher());
}

#[test]
fn account_update_added_storage_is_seeded() {
    assert_seeded(AccountUpdate::default().added_storage.hasher());
}

#[test]
fn bal_synthesis_added_storage_is_seeded() {
    assert_seeded(BalSynthesisItem::default().added_storage.hasher());
}

#[test]
fn bal_validation_index_is_seeded() {
    let mut changes = AccountChanges::new(Address::zero());
    changes.storage_changes.push(SlotChange::new(U256::zero()));
    let index = BlockAccessList::from_accounts(vec![changes]).build_validation_index();
    assert_seeded(index.addr_to_idx.hasher());
    let slots = index
        .slot_idx_by_account
        .first()
        .expect("one account in the BAL");
    assert_seeded(slots.hasher());
}

#[test]
fn bal_recorder_tx_initial_storage_is_seeded() {
    assert_seeded(
        BlockAccessListRecorder::new()
            .take_tx_initial_storage()
            .hasher(),
    );
}
