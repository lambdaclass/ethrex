//! A state that answers snap range requests the way a compliant server does,
//! proofs included, so the snap/2 download and its verification can be tested
//! against real tries instead of hand-made answers.

use std::collections::BTreeMap;

use bytes::Bytes;
use ethrex_common::{H256, U256, constants::EMPTY_TRIE_HASH, types::AccountState};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_trie::Trie;

use crate::{
    rlpx::snap::{AccountRange, AccountRangeUnit, StorageRanges, StorageSlot},
    snap::constants::HASH_MAX,
};

/// How a server says a contract has no slot at or after the requested one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmptyShape {
    /// No slot list at all.
    NoList,
    /// One empty slot list for the contract.
    EmptyList,
}

/// Accounts and the slots of each contract, keyed by hash.
#[derive(Clone, Debug, Default)]
pub(crate) struct State {
    pub accounts: BTreeMap<H256, AccountState>,
    pub slots: BTreeMap<H256, BTreeMap<H256, U256>>,
}

pub(crate) fn trie_of(entries: impl IntoIterator<Item = (H256, Vec<u8>)>) -> Trie {
    let mut trie = Trie::new_temp();
    for (key, value) in entries {
        trie.insert(key.0.to_vec(), value).expect("insert");
    }
    trie
}

fn proof_for(trie: &Trie, keys: &[H256]) -> Vec<Bytes> {
    let mut proof = Vec::new();
    for key in keys {
        proof.extend(trie.get_proof(&key.0).expect("proof"));
    }
    proof.dedup();
    proof.into_iter().map(Bytes::from).collect()
}

impl State {
    /// Add an account without storage.
    pub fn with_account(mut self, hash: H256, balance: u64) -> Self {
        self.accounts.insert(
            hash,
            AccountState {
                nonce: 1,
                balance: U256::from(balance),
                ..Default::default()
            },
        );
        self.sealed()
    }

    /// Add a contract holding `slots`.
    pub fn with_contract(
        mut self,
        hash: H256,
        slots: impl IntoIterator<Item = (H256, U256)>,
    ) -> Self {
        self.accounts.insert(
            hash,
            AccountState {
                nonce: 1,
                ..Default::default()
            },
        );
        self.slots.insert(hash, slots.into_iter().collect());
        self.sealed()
    }

    /// Point every account at the root of its current slots.
    pub fn sealed(mut self) -> Self {
        let roots: Vec<(H256, H256)> = self
            .accounts
            .keys()
            .map(|hash| (*hash, self.storage_root(*hash)))
            .collect();
        for (hash, root) in roots {
            if let Some(account) = self.accounts.get_mut(&hash) {
                account.storage_root = root;
            }
        }
        self
    }

    pub fn storage_root(&self, account: H256) -> H256 {
        match self.slots.get(&account) {
            Some(slots) if !slots.is_empty() => {
                self.storage_trie(account).hash_no_commit(&NativeCrypto)
            }
            _ => *EMPTY_TRIE_HASH,
        }
    }

    pub fn state_root(&self) -> H256 {
        self.account_trie().hash_no_commit(&NativeCrypto)
    }

    fn account_trie(&self) -> Trie {
        trie_of(
            self.accounts
                .iter()
                .map(|(hash, account)| (*hash, account.encode_to_vec())),
        )
    }

    fn storage_trie(&self, account: H256) -> Trie {
        trie_of(
            self.slots
                .get(&account)
                .into_iter()
                .flatten()
                .map(|(hash, value)| (*hash, value.encode_to_vec())),
        )
    }

    /// Answer `GetAccountRange` for `[start, end]` with at most `budget`
    /// accounts: everything from `start` up to and including the first account
    /// at or past `end`, with the proofs of both edges.
    pub fn serve_accounts(&self, start: H256, end: H256, budget: usize) -> AccountRange {
        let mut accounts = Vec::new();
        for (hash, account) in self.accounts.range(start..) {
            accounts.push(AccountRangeUnit {
                hash: *hash,
                account: *account,
            });
            if *hash >= end || accounts.len() >= budget {
                break;
            }
        }
        let mut edges = vec![start];
        edges.extend(accounts.last().map(|unit| unit.hash));
        AccountRange {
            id: 0,
            accounts,
            proof: proof_for(&self.account_trie(), &edges),
        }
    }

    /// Answer `GetStorageRanges` for `[start, limit]` of each of `accounts`
    /// with at most `budget` slots in total.
    ///
    /// A bounded request serves one contract with edge proofs, and reaches one
    /// slot past `limit` to prove the right edge. An unbounded one serves
    /// whole contracts without proofs, except the last one if the budget cuts
    /// it short. A contract with nothing at or after `start` is answered in
    /// `empty` shape.
    pub fn serve_storage(
        &self,
        accounts: &[H256],
        start: H256,
        limit: H256,
        budget: usize,
        empty: EmptyShape,
    ) -> StorageRanges {
        let bounded = !start.is_zero() || limit != HASH_MAX;
        let mut left = budget.max(1);
        let mut slots = Vec::new();
        let mut proof = Vec::new();
        for account in accounts {
            let mut served = Vec::new();
            let mut capped = false;
            for (hash, value) in self.slots.get(account).into_iter().flatten() {
                if *hash < start {
                    continue;
                }
                served.push(StorageSlot {
                    hash: *hash,
                    data: *value,
                });
                left = left.saturating_sub(1);
                if left == 0 {
                    capped = true;
                }
                if *hash >= limit || capped {
                    break;
                }
            }
            if bounded || (capped && !served.is_empty()) {
                let mut edges = vec![start];
                edges.extend(served.last().map(|slot| slot.hash));
                proof = proof_for(&self.storage_trie(*account), &edges);
            }
            if !served.is_empty() {
                slots.push(served);
            } else if empty == EmptyShape::EmptyList {
                slots.push(Vec::new());
            }
            if bounded || capped {
                break;
            }
        }
        StorageRanges {
            id: 0,
            slots,
            proof,
        }
    }
}
