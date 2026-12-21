//! Consistency checks of the state a node serves at past blocks, live or archived.
//!
//! [`verify_archive`] samples blocks of the canonical chain and, for each one, checks what
//! the node answers there against the block's own header: the state is servable, the
//! receipts hash to the header's receipts root, and every account the block touched reads
//! the same through the flat history as through a Merkle proof checked node by node against
//! the header's state root. Optionally the whole state trie, and the storage tries of the
//! touched accounts, are walked with every node checked against the hash its parent names,
//! which rebuilds the state root from the stored nodes alone.
//!
//! [`verify_archive_state`] checks a node that executed every block but no longer keeps some
//! blocks' bodies and receipts: each block's header against its canonical hash and its
//! parent's, and its state through accounts and storage slots drawn from the archive's own
//! history, with no body read.

use std::collections::{BTreeMap, BTreeSet};

use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, BlockHeader, BlockNumber, Fork, TxKind, compute_receipts_root},
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::{
    ArchiveBackend, Store, UNCOMPUTED_STORAGE_ROOT, error::StoreError, store::AccountProof,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Node, Trie};

use crate::{
    index::HistoryCf,
    lookup::HistoryReader,
    store::RocksDbArchiveStore,
    view::{account_leaf_key, hashed_storage_leaf_key},
};

/// Accounts a state-only check of a block draws from the archive's history (see
/// [`verify_archive_state`]), besides the block's miner.
pub const STATE_ONLY_SAMPLED_ACCOUNTS: usize = 16;
/// Storage slots a state-only check of a block draws from the archive's history.
pub const STATE_ONLY_SAMPLED_SLOTS: usize = 16;

/// What to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyOptions {
    pub from: BlockNumber,
    pub to: BlockNumber,
    /// How many blocks of `from..=to` to check, spread evenly with both ends included; every
    /// block when `0` or when the range holds no more.
    pub sample: u64,
    /// Also walk the state trie and the touched accounts' storage tries node by node. Its
    /// cost grows with the size of the state: meant for small chains and spot checks.
    pub full_trie: bool,
}

/// What [`verify_archive`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Blocks checked, in order.
    pub blocks: Vec<BlockNumber>,
    /// Accounts read through the flat history.
    pub accounts_read: u64,
    /// Account proofs checked against a state root.
    pub proofs_checked: u64,
    /// Tries walked node by node.
    pub tries_walked: u64,
    /// Storage slots read through the flat history (state-only checks).
    pub slots_read: u64,
    /// Storage slot proofs checked against a storage root (state-only checks).
    pub slot_proofs_checked: u64,
    /// Blocks whose body and receipts were not checked (state-only checks).
    pub payload_checks_skipped: u64,
    /// Accounts and slots whose flat values had no trie to be proven against: a plain
    /// archive keeps none for historical blocks, whose checks then fail (state-only checks).
    pub proofs_skipped: u64,
    /// Every inconsistency found, by block.
    pub failures: Vec<(BlockNumber, String)>,
}

impl VerifyReport {
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty()
    }
}

/// The blocks of `from..=to` a check of `sample` blocks covers: evenly spread, both ends
/// included, every block when `sample` is `0` or at least the range's length. Empty when
/// `from > to`.
pub fn sample_blocks(from: BlockNumber, to: BlockNumber, sample: u64) -> Vec<BlockNumber> {
    if from > to {
        return Vec::new();
    }
    let span = to - from;
    if sample == 0 || sample > span {
        return (from..=to).collect();
    }
    if sample == 1 {
        return vec![from];
    }
    let steps = u128::from(sample - 1);
    let mut blocks: Vec<BlockNumber> = (0..sample)
        .map(|i| {
            // `i * span / steps <= span`, which fits a block number.
            let offset = u128::from(i) * u128::from(span) / steps;
            from + u64::try_from(offset).unwrap_or(span)
        })
        .collect();
    blocks.dedup();
    blocks
}

/// Checks the blocks `options` selects; see the module documentation. Inconsistencies are
/// collected in the report, block by block; only a failure to read the database is an
/// error.
pub async fn verify_archive(
    store: &Store,
    options: &VerifyOptions,
) -> Result<VerifyReport, StoreError> {
    let mut report = VerifyReport::default();
    for number in sample_blocks(options.from, options.to, options.sample) {
        report.blocks.push(number);
        if let Err(reason) = verify_block(store, number, options.full_trie, &mut report).await? {
            report.failures.push((number, reason));
        }
    }
    Ok(report)
}

/// Checks one block. The outer error is a database failure; the inner one, the first
/// inconsistency found.
async fn verify_block(
    store: &Store,
    number: BlockNumber,
    full_trie: bool,
    report: &mut VerifyReport,
) -> Result<Result<(), String>, StoreError> {
    let (hash, header) = match canonical_header(store, number).await? {
        Ok(found) => found,
        Err(reason) => return Ok(Err(reason)),
    };
    let Some(body) = store.get_block_body_by_hash(hash).await? else {
        return Ok(Err("no body".to_string()));
    };
    if let Err(err) = ethrex_common::types::validate_block_body(&header, &body, &NativeCrypto) {
        return Ok(Err(format!(
            "the stored block body disagrees with header commitments: {err}"
        )));
    }
    let receipts = store.get_receipts_for_block(&hash).await?;
    if receipts.len() != body.transactions.len() {
        return Ok(Err(format!(
            "{} receipts for {} transactions",
            receipts.len(),
            body.transactions.len()
        )));
    }
    let receipts_root = compute_receipts_root(&receipts, &NativeCrypto);
    if receipts_root != header.receipts_root {
        return Ok(Err(format!(
            "the stored receipts hash to {receipts_root:#x}, the header names {:#x}",
            header.receipts_root
        )));
    }

    let Some(view) = store.state_view_at(number, header.state_root)? else {
        return Ok(Err(format!(
            "state {:#x} is neither live nor archived",
            header.state_root
        )));
    };

    // The accounts the block touched: its miners, its withdrawals' recipients and its
    // transactions' ends. Senders are recovered under the block's fork: Frontier accepted a
    // signature with a high `s`, which EIP-2 (Homestead) rejects.
    let frontier = store.get_chain_config().fork_for_header(&header) < Fork::Homestead;
    let mut accounts = BTreeSet::from([header.coinbase]);
    accounts.extend(body.ommers.iter().map(|ommer| ommer.coinbase));
    accounts.extend(
        body.withdrawals
            .iter()
            .flatten()
            .map(|withdrawal| withdrawal.address),
    );
    for (index, transaction) in body.transactions.iter().enumerate() {
        let sender = if frontier {
            transaction.sender_allowing_high_s(&NativeCrypto)
        } else {
            transaction.sender(&NativeCrypto)
        };
        match sender {
            Ok(sender) => accounts.insert(sender),
            Err(error) => {
                return Ok(Err(format!(
                    "transaction {index}'s sender does not recover: {error}"
                )));
            }
        };
        if let TxKind::Call(to) = transaction.to() {
            accounts.insert(to);
        }
    }

    let proofs = store.archive_supports_proofs() != Some(false) || !view.is_historical();
    let mut with_storage = Vec::new();
    for address in accounts {
        let flat = view.account_state(address)?;
        report.accounts_read += 1;
        if !proofs {
            continue;
        }
        let Some(proof) = store
            .get_account_proof_at(number, header.state_root, address, &[])
            .await?
        else {
            return Ok(Err(format!("no proof of {address:#x}")));
        };
        let proven = match prove_account(header.state_root, address, &proof) {
            Ok(proven) => proven,
            Err(reason) => return Ok(Err(format!("proof of {address:#x}: {reason}"))),
        };
        report.proofs_checked += 1;
        // Flat history holds no storage root for an account a window of blocks merkleized
        // together changed before this block; the proof's root is the computed one.
        let flat = match (flat, proven) {
            (Some(mut flat), Some(proven)) if flat.storage_root == UNCOMPUTED_STORAGE_ROOT => {
                flat.storage_root = proven.storage_root;
                Some(flat)
            }
            (flat, _) => flat,
        };
        if proven != flat {
            return Ok(Err(format!(
                "{address:#x} reads {flat:?} from the flat history and {proven:?} from its proof"
            )));
        }
        if let Some(account) = proven
            && account.storage_root != EMPTY_TRIE_HASH
        {
            with_storage.push((address, account.storage_root));
        }
    }

    if full_trie
        && proofs
        && let Err(reason) = walk_tries(store, &header, &with_storage, report)?
    {
        return Ok(Err(reason));
    }
    Ok(Ok(()))
}

/// The canonical hash of block `number` and the header stored under it, which must be that
/// block's. The outer error is a database failure; the inner one, the inconsistency found.
async fn canonical_header(
    store: &Store,
    number: BlockNumber,
) -> Result<Result<(H256, BlockHeader), String>, StoreError> {
    let Some(hash) = store.get_canonical_block_hash(number).await? else {
        return Ok(Err("no canonical block".to_string()));
    };
    use ethrex_rlp::encode::RLPEncode as _;
    let on_disk = store
        .disk_read_view()?
        .get(ethrex_storage::api::tables::HEADERS, &hash.encode_to_vec())?
        .map(|bytes| BlockHeader::decode(&bytes))
        .transpose()?;
    let header = match on_disk {
        Some(header) => header,
        None => match store.get_block_header_by_hash(hash)? {
            Some(header) => header,
            None => return Ok(Err(format!("no header for canonical hash {hash:#x}"))),
        },
    };
    // A header read by hash carries that hash as its own: only hashing its fields again
    // tells whether the stored header is the block's.
    let computed = header.compute_block_hash(&NativeCrypto);
    if header.number != number || computed != hash {
        return Ok(Err(format!(
            "the header stored under {hash:#x} is block {} with hash {computed:#x}",
            header.number
        )));
    }
    Ok(Ok((hash, header)))
}

/// Checks the blocks `options` selects without reading their bodies or receipts, for a node
/// that does not keep them for every block whose state it serves; see the module
/// documentation. Each block's header must be the one its canonical hash names and name its
/// canonical parent, and its state must be the archive's at its state root. Then accounts and
/// storage slots drawn from the archive's flat history (see
/// [`RocksDbArchiveStore::sample_history_keys`]), seeded by the block's number, and the
/// block's miner, must read the same through the flat history as through Merkle proofs
/// checked node by node against the block's state root, and each account's storage root. A
/// plain archive keeps no tries for historical blocks: their values are read but cannot be
/// proven, which fails the block, the proofs counted as skipped. `options.full_trie` also walks
/// the state trie. Inconsistencies are collected in the report, block by block; only a failure
/// to read a database is an error.
pub async fn verify_archive_state(
    store: &Store,
    archive: &RocksDbArchiveStore,
    options: &VerifyOptions,
) -> Result<VerifyReport, StoreError> {
    let mut report = VerifyReport::default();
    for number in sample_blocks(options.from, options.to, options.sample) {
        report.blocks.push(number);
        if let Err(reason) =
            verify_block_state(store, archive, number, options.full_trie, &mut report).await?
        {
            report.failures.push((number, reason));
        }
    }
    Ok(report)
}

/// Checks one block's header and state (see [`verify_archive_state`]). The outer error is a
/// database failure; the inner one, the first inconsistency found.
async fn verify_block_state(
    store: &Store,
    archive: &RocksDbArchiveStore,
    number: BlockNumber,
    full_trie: bool,
    report: &mut VerifyReport,
) -> Result<Result<(), String>, StoreError> {
    let (_, header) = match canonical_header(store, number).await? {
        Ok(found) => found,
        Err(reason) => return Ok(Err(reason)),
    };
    if let Some(parent) = number.checked_sub(1) {
        let parent_hash = store.get_canonical_block_hash(parent).await?;
        if parent_hash != Some(header.parent_hash) {
            return Ok(Err(format!(
                "the header names parent {:#x}, the canonical block {parent} is {parent_hash:?}",
                header.parent_hash
            )));
        }
    }
    report.payload_checks_skipped += 1;

    let disk = store.disk_snapshot()?;
    let Some(edge) = disk.edge_block else {
        return Ok(Err("the database records no state on disk".to_string()));
    };
    let Some(reader) =
        archive.open_reader(number, header.state_root, edge, disk.edge_hash, disk.view)?
    else {
        return Ok(Err(format!(
            "state {:#x} is not the archive's at this block",
            header.state_root
        )));
    };
    let state_trie = store.state_trie_at(number, header.state_root)?;
    if state_trie.is_none() && archive.supports_proofs() {
        return Ok(Err("the state trie is unavailable".to_string()));
    }

    let sample = archive.sample_history_keys(
        keccak(number.to_be_bytes()),
        STATE_ONLY_SAMPLED_ACCOUNTS,
        STATE_ONLY_SAMPLED_SLOTS,
    )?;
    let mut accounts: BTreeSet<H256> = sample.accounts.into_iter().collect();
    accounts.insert(keccak(header.coinbase.to_fixed_bytes()));
    accounts.extend(sample.slots.iter().map(|(account, _)| *account));

    let skipped_before = report.proofs_skipped;
    let mut proven_accounts = BTreeMap::new();
    for hashed_address in accounts {
        let flat = flat_account(&reader, hashed_address)?;
        report.accounts_read += 1;
        let Some(trie) = &state_trie else {
            report.proofs_skipped += 1;
            continue;
        };
        let proven = match prove_path(
            header.state_root,
            hashed_address.as_bytes(),
            &trie.get_proof(hashed_address.as_bytes())?,
        )
        .and_then(|leaf| {
            leaf.map(|encoded| AccountState::decode(&encoded))
                .transpose()
                .map_err(|error| format!("undecodable account: {error}"))
        }) {
            Ok(proven) => proven,
            Err(reason) => {
                return Ok(Err(format!(
                    "proof of account {hashed_address:#x}: {reason}"
                )));
            }
        };
        report.proofs_checked += 1;
        // Flat history holds no storage root for an account a window of blocks merkleized
        // together changed before this block; the proof's root is the computed one.
        let flat = match (flat, proven) {
            (Some(mut flat), Some(proven)) if flat.storage_root == UNCOMPUTED_STORAGE_ROOT => {
                flat.storage_root = proven.storage_root;
                Some(flat)
            }
            (flat, _) => flat,
        };
        if proven != flat {
            return Ok(Err(format!(
                "account {hashed_address:#x} reads {flat:?} from the flat history and \
                 {proven:?} from its proof"
            )));
        }
        proven_accounts.insert(hashed_address, proven);
    }

    for (hashed_address, hashed_slot) in sample.slots {
        let flat = flat_slot(&reader, hashed_address, hashed_slot)?;
        report.slots_read += 1;
        if state_trie.is_none() {
            report.proofs_skipped += 1;
            continue;
        }
        let storage_root = proven_accounts
            .get(&hashed_address)
            .copied()
            .flatten()
            .map_or(EMPTY_TRIE_HASH, |account| account.storage_root);
        let proven = if storage_root == EMPTY_TRIE_HASH {
            None
        } else {
            let Some(storage_trie) =
                store.storage_trie_at(number, header.state_root, hashed_address, storage_root)?
            else {
                return Ok(Err(format!(
                    "the storage trie of account {hashed_address:#x} is unavailable"
                )));
            };
            match prove_path(
                storage_root,
                hashed_slot.as_bytes(),
                &storage_trie.get_proof(hashed_slot.as_bytes())?,
            )
            .and_then(|leaf| {
                leaf.map(|encoded| U256::decode(&encoded))
                    .transpose()
                    .map_err(|error| format!("undecodable slot value: {error}"))
            }) {
                Ok(proven) => proven,
                Err(reason) => {
                    return Ok(Err(format!(
                        "proof of slot {hashed_slot:#x} of account {hashed_address:#x}: {reason}"
                    )));
                }
            }
        };
        report.slot_proofs_checked += 1;
        if proven != flat {
            return Ok(Err(format!(
                "slot {hashed_slot:#x} of account {hashed_address:#x} reads {flat:?} from the \
                 flat history and {proven:?} from its proof"
            )));
        }
    }
    let unproven = report.proofs_skipped.saturating_sub(skipped_before);
    if unproven > 0 {
        return Ok(Err(format!(
            "{unproven} values read cannot be proven against state root {:#x}: the archive \
             keeps no trie nodes for this block",
            header.state_root
        )));
    }

    if full_trie && let Some(trie) = state_trie {
        if let Err(error) = trie.validate() {
            return Ok(Err(format!("state trie: {error}")));
        }
        report.tries_walked += 1;
    }
    Ok(Ok(()))
}

/// The account whose hashed address is `hashed_address`, as `reader`'s block's flat history
/// holds it.
fn flat_account(
    reader: &HistoryReader,
    hashed_address: H256,
) -> Result<Option<AccountState>, StoreError> {
    reader
        .lookup(HistoryCf::AccountFlat, &account_leaf_key(hashed_address))?
        .map(|encoded| AccountState::decode(&encoded).map_err(StoreError::from))
        .transpose()
}

/// The value of storage slot `hashed_slot` of the account whose hashed address is
/// `hashed_address`, as `reader`'s block's flat history holds it: none for an account that
/// does not exist then, or whose storage is empty.
fn flat_slot(
    reader: &HistoryReader,
    hashed_address: H256,
    hashed_slot: H256,
) -> Result<Option<U256>, StoreError> {
    let Some(account) = flat_account(reader, hashed_address)? else {
        return Ok(None);
    };
    if account.storage_root == EMPTY_TRIE_HASH {
        return Ok(None);
    }
    reader
        .lookup(
            HistoryCf::StorageFlat,
            &hashed_storage_leaf_key(hashed_address, hashed_slot),
        )?
        .map(|encoded| U256::decode(&encoded).map_err(StoreError::from))
        .transpose()
}

/// Walks the state trie of `header`'s block and the storage tries of `accounts`, every node
/// checked against the hash its parent names.
fn walk_tries(
    store: &Store,
    header: &BlockHeader,
    accounts: &[(Address, H256)],
    report: &mut VerifyReport,
) -> Result<Result<(), String>, StoreError> {
    let Some(state_trie) = store.state_trie_at(header.number, header.state_root)? else {
        return Ok(Err("the state trie is unavailable".to_string()));
    };
    if let Err(error) = state_trie.validate() {
        return Ok(Err(format!("state trie: {error}")));
    }
    report.tries_walked += 1;
    for (address, storage_root) in accounts {
        let Some(storage_trie) = store.storage_trie_at(
            header.number,
            header.state_root,
            keccak(address.to_fixed_bytes()),
            *storage_root,
        )?
        else {
            return Ok(Err(format!(
                "the storage trie of {address:#x} is unavailable"
            )));
        };
        if let Err(error) = storage_trie.validate() {
            return Ok(Err(format!("storage trie of {address:#x}: {error}")));
        }
        report.tries_walked += 1;
    }
    Ok(Ok(()))
}

/// Checks `proof` against `state_root` from its nodes alone, every node checked against the
/// hash its parent names, and returns the account it proves (`None` for a proof of absence).
/// It must be the account the proof claims.
pub fn prove_account(
    state_root: H256,
    address: Address,
    proof: &AccountProof,
) -> Result<Option<AccountState>, String> {
    let proven = prove_path(
        state_root,
        keccak(address.to_fixed_bytes()).as_bytes(),
        &proof.proof,
    )?
    .map(|encoded| AccountState::decode(&encoded))
    .transpose()
    .map_err(|error| format!("undecodable account: {error}"))?;
    if proven != proof.account {
        return Err(format!(
            "it proves {proven:?} but claims {:?}",
            proof.account
        ));
    }
    Ok(proven)
}

/// Checks the nodes of `proof` against `root` alone, every node checked against the hash its
/// parent names, and returns the value they prove at `path` (`None` for a proof of absence).
pub(crate) fn prove_path(
    root: H256,
    path: &[u8],
    proof: &[Vec<u8>],
) -> Result<Option<Vec<u8>>, String> {
    // Each node is keyed by the hash of the bytes the proof carries, not of their decoded
    // node encoded again: a node in a non-canonical encoding then hashes to nothing its
    // parent names, and the walk fails on it.
    let mut nodes = BTreeMap::new();
    for encoded in proof {
        let node = Node::decode(encoded).map_err(|error| format!("undecodable node: {error}"))?;
        nodes.insert(keccak(encoded), node);
    }
    let root = Trie::get_embedded_root(&nodes, root)
        .map_err(|error| format!("the proof lacks the root: {error}"))?;
    Trie::new_temp_with_root(root)
        .get(path)
        .map_err(|error| format!("the proof lacks a node on the path: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::U256;
    use ethrex_rlp::encode::RLPEncode;

    /// Two addresses whose hashed keys share their first nibble and differ in the second,
    /// so each one's leaf sits below a one-nibble extension and a branch, with an
    /// even-length (62-nibble) path left.
    fn sibling_addresses() -> (Address, Address) {
        let nibbles = |address: &Address| {
            let hash = keccak(address.to_fixed_bytes());
            (hash.0[0] >> 4, hash.0[0] & 0x0f)
        };
        let first = Address::from_low_u64_be(1);
        let (high, low) = nibbles(&first);
        let second = (2..10_000u64)
            .map(Address::from_low_u64_be)
            .find(|candidate| {
                let (candidate_high, candidate_low) = nibbles(candidate);
                candidate_high == high && candidate_low != low
            })
            .expect("a sibling within 10k addresses");
        (first, second)
    }

    /// A proof is checked against the hash of the bytes it carries. A leaf whose hex-prefix
    /// padding nibble is altered spells the same path, but its bytes hash to nothing its parent
    /// names, and the decoder takes only one encoding of a path, so it is refused.
    #[test]
    fn a_proof_node_in_another_encoding_of_the_same_node_is_refused() {
        let (address, sibling) = sibling_addresses();
        let account = AccountState {
            nonce: 7,
            balance: U256::from(1_000),
            ..Default::default()
        };
        let mut trie = Trie::new_temp();
        for (key, state) in [(address, account), (sibling, AccountState::default())] {
            trie.insert(
                keccak(key.to_fixed_bytes()).as_bytes().to_vec(),
                state.encode_to_vec(),
            )
            .expect("insert");
        }
        let state_root = trie.hash(&NativeCrypto).expect("root");
        let proof = AccountProof {
            proof: trie
                .get_proof(keccak(address.to_fixed_bytes()).as_bytes())
                .expect("proof"),
            account: Some(account),
            storage_proof: Vec::new(),
        };
        assert_eq!(proof.proof.len(), 3, "extension, branch, leaf");
        assert_eq!(
            prove_account(state_root, address, &proof),
            Ok(Some(account))
        );

        // The leaf is a long list (`0xf8`, length) whose first item is its 32-byte compact
        // path (`0xa0`): the even-leaf flag byte 0x20, then 31 bytes of path.
        let mut tampered = AccountProof {
            proof: proof.proof.clone(),
            account: proof.account,
            storage_proof: Vec::new(),
        };
        let leaf = tampered.proof.last_mut().expect("leaf");
        assert_eq!(
            (leaf[0], leaf[2], leaf[3]),
            (0xf8, 0x80 + 32, 0x20),
            "a leaf with an even path"
        );
        leaf[3] = 0x2f;
        assert!(
            Node::decode(leaf).is_err(),
            "the padding nibble is not zero"
        );
        assert!(Node::decode(&proof.proof[2]).is_ok());
        assert!(prove_account(state_root, address, &tampered).is_err());
    }

    /// A header altered after it was stored under its block's hash SHALL fail verification:
    /// read by that hash it claims it as its own, so only hashing its fields again tells.
    #[tokio::test]
    async fn a_header_altered_under_its_hash_fails_verification() {
        use ethrex_common::types::{Block, BlockBody};
        use ethrex_storage::{EngineType, api::tables::HEADERS};

        let store = Store::new("", EngineType::InMemory).expect("store");
        let mut headers: Vec<BlockHeader> = Vec::new();
        for number in 0..=2u64 {
            let header = BlockHeader {
                number,
                parent_hash: headers.last().map_or(H256::zero(), BlockHeader::hash),
                timestamp: 12 * number,
                ..Default::default()
            };
            store
                .add_block(Block::new(header.clone(), BlockBody::default()))
                .await
                .expect("store block");
            headers.push(header);
        }
        let canonical = headers
            .iter()
            .map(|header| (header.number, header.hash()))
            .collect();
        store
            .forkchoice_update(canonical, 2, headers[2].hash(), None, None)
            .await
            .expect("canonical chain");
        let hash = headers[1].hash();
        assert!(matches!(
            canonical_header(&store, 1).await.expect("read"),
            Ok((found, _)) if found == hash
        ));

        for altered in [
            BlockHeader {
                timestamp: headers[1].timestamp + 1,
                ..headers[1].clone()
            },
            BlockHeader {
                extra_data: vec![0xee].into(),
                ..headers[1].clone()
            },
        ] {
            store
                .write(HEADERS, hash.encode_to_vec(), altered.encode_to_vec())
                .expect("overwrite the header");
            let report = verify_archive(
                &store,
                &VerifyOptions {
                    from: 1,
                    to: 1,
                    sample: 0,
                    full_trie: false,
                },
            )
            .await
            .expect("verify");
            let expected = format!(
                "the header stored under {hash:#x} is block 1 with hash {:#x}",
                altered.compute_block_hash(&NativeCrypto)
            );
            assert_eq!(report.failures, vec![(1, expected)]);
        }
    }

    #[test]
    fn samples_spread_over_the_range_with_both_ends() {
        assert_eq!(sample_blocks(0, 10, 0), (0..=10).collect::<Vec<_>>());
        assert_eq!(sample_blocks(0, 10, 11), (0..=10).collect::<Vec<_>>());
        assert_eq!(sample_blocks(0, 10, 50), (0..=10).collect::<Vec<_>>());
        assert_eq!(sample_blocks(0, 10, 3), vec![0, 5, 10]);
        assert_eq!(sample_blocks(5, 5, 3), vec![5]);
        assert_eq!(sample_blocks(7, 100, 1), vec![7]);
        assert_eq!(sample_blocks(10, 5, 3), Vec::<u64>::new());
        let wide = sample_blocks(0, u64::MAX, 4);
        assert_eq!(wide.first(), Some(&0));
        assert_eq!(wide.last(), Some(&u64::MAX));
        assert_eq!(wide.len(), 4);
        let blocks = sample_blocks(100, 1_000, 10);
        assert_eq!(blocks.len(), 10);
        assert!(blocks.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
