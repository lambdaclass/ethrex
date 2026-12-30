//! Recompute the state root from the accounts and slots alone, and compare every Merkle hash that is
//! stored next to them with the recomputed one. See [`crate::state_walk`] for how, and for all that has to be right.
use crate::{
    api::Placement,
    error::StoreError,
    state_walk::{Roots, Stored, WrongState, walk},
};
use ethrexdb::{At, BlockId, Database, PageStore};
use std::{collections::HashSet, sync::atomic::AtomicBool};

/// What was compared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MerkleAudit {
    pub accounts: u64,
    pub slots: u64,
    pub anchors: u64,
}

const WRONG: &str = "wrong state data: ";

/// Whether an audit found data that is surely wrong.
pub fn is_wrong_data(err: &StoreError) -> bool {
    matches!(err, StoreError::Custom(text) if text.starts_with(WRONG))
}

/// Whether a page audit accounts for every page of the file.
pub fn check_page_count(audit: &ethrexdb::AuditReport) -> Result<(), StoreError> {
    let known =
        audit.live_tree_pages + audit.free_list_meta_pages + audit.free_or_quarantined_pages;
    // The first two pages are the roots.
    let pages = audit.next_id.saturating_sub(2);
    if known != pages {
        return Err(StoreError::Custom(format!(
            "state file: {known} of {pages} pages are in use or free"
        )));
    }
    Ok(())
}

/// Check the durable state of `db`, whose pages `store` reads, against the state root that it names, while blocks
/// go on. The caller has to compare the block with the chain. The last part is the hashes of all bytecode that
/// accounts have.
///
/// Anchors in a wrong place prove that a snapshot is bad, which its publisher has checked. In any other database
/// they are only reported: its contents are right.
#[allow(clippy::type_complexity)]
pub fn audit_durable(
    db: &Database,
    store: &dyn PageStore,
    placement: Placement,
) -> Result<(BlockId, MerkleAudit, HashSet<[u8; 32]>), StoreError> {
    if !db.is_format_v6() {
        return Err(StoreError::Custom(format!(
            "{WRONG}only database format v6 can be checked"
        )));
    }
    // The pages could not be read. That may be a local problem.
    let unread = |what: String| StoreError::Custom(format!("cannot read the state: {what}"));
    // Pins the pages.
    let snapshot = db
        .begin_read(At::Head)
        .map_err(|err| unread(err.to_string()))?;
    let (_, block, ..) = snapshot.ring_snapshot_info();
    let never = AtomicBool::new(false);
    let pages = Stored::new(store);
    let walked = walk(
        &pages,
        Roots::in_use(&snapshot),
        block.state_root,
        placement,
        &never,
    )
    .map_err(|err| match err.downcast_ref::<WrongState>() {
        Some(why) => StoreError::Custom(format!("{WRONG}{why}")),
        None => unread(format!("{err:#}")),
    })?;
    if walked.misplaced > 0 {
        tracing::warn!(
            entries = walked.misplaced,
            "The state is right, but some of its entries are where the storage engine does not look for them"
        );
    }
    let audit = MerkleAudit {
        accounts: walked.accounts,
        slots: walked.slots,
        anchors: walked.anchors,
    };
    Ok((block, audit, walked.codes))
}
