//! The witness-backed pre-state (execution-specs `witness_state.py:WitnessState`): account,
//! storage and code reads at the spec's decode points.
//!
//! The state trie is decoded from the parent's state root on the first account read, and a
//! storage trie on the first storage read of an account with that non-empty storage root;
//! each is decoded once, its nodes shared with every other trie that reaches them. Accounts
//! are cached per address with their storage root (the spec caches the root), and the secured
//! key of each slot per slot.

use alloc::boxed::Box;

use crypto::{Crypto, KECCAK_EMPTY};
use primitives::rlp::{Decoder, Item};
use primitives::{Address, B256, HashTable, U256};

use crate::decode::{DecodeError, TrieKind, Tries};
use crate::node::{Child, ReadError};
use crate::post_state::{
    BlockDiff, Dispatch, Key, Mutation, encode_account, encode_storage_value, value_buffer,
};
use crate::root_builder::EMPTY_TRIE_ROOT;
use crate::witness::WitnessIndex;

/// An account as `_decode_account_from_leaf` reads it; the storage root is kept apart, as the
/// spec keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    pub nonce: U256,
    pub balance: U256,
    pub code_hash: B256,
}

/// Why a read cannot be answered; every one makes the input false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateError {
    /// The state trie's root node is not in the witness.
    MissingStateRoot,
    /// A storage trie's root node is not in the witness: `decode_witness_to_mpt` fails at its
    /// first read.
    MissingStorageRoot,
    /// A decoded trie holds a malformed node.
    MalformedNode,
    /// The read walked into a node the witness does not hold.
    Placeholder,
    /// The account leaf does not decode.
    MalformedAccount,
    /// The storage leaf is not a canonical integer of at most 32 bytes.
    MalformedStorage,
    /// No witness code has this hash.
    MissingCode,
}

#[derive(Clone, Copy)]
struct CachedAccount {
    account: Option<Account>,
    storage_root: B256,
    /// `keccak256(address)`, the account's key in the state trie.
    key: B256,
}

pub struct WitnessState<'a> {
    tries: Tries<'a>,
    /// Read once, by the first account read. Boxed: in line its 24 more bytes would push the
    /// per-transaction fields of the `State` holding this past a 12-bit offset of its frame.
    state_root: Box<B256>,
    state_trie: Option<Child>,
    accounts: HashTable<Address, CachedAccount>,
    slot_keys: HashTable<B256, B256>,
}

impl<'a> WitnessState<'a> {
    /// Where the empty-trie root that the storage reads compare with ends inside a
    /// `WitnessState`: a struct that holds one checks that it stays within a 12-bit offset.
    pub const EMPTY_ROOT_END: usize =
        core::mem::offset_of!(WitnessState<'static>, tries.empty_root)
            + core::mem::size_of::<B256>();

    pub fn new(index: WitnessIndex<'a>, state_root: B256) -> Self {
        Self::with_capacity(index, state_root, 0, 0)
    }

    /// A state whose account and slot-key caches hold `accounts` and `slots` entries without
    /// growing: a block's execution reads the accounts and slots its access list names.
    pub fn with_capacity(
        index: WitnessIndex<'a>,
        state_root: B256,
        accounts: usize,
        slots: usize,
    ) -> Self {
        Self {
            tries: Tries::new(index, TrieKind::Secured),
            state_root: Box::new(state_root),
            state_trie: None,
            accounts: HashTable::with_capacity(accounts),
            slot_keys: HashTable::with_capacity(slots),
        }
    }

    pub fn tries(&self) -> &Tries<'a> {
        &self.tries
    }

    /// The tries, for a test's own reads. Test builds and `test-hooks` only.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn tries_mut(&mut self) -> &mut Tries<'a> {
        &mut self.tries
    }

    /// Decodes the state trie, once. Account reads call it; validation calls it where the
    /// spec's first account read would.
    pub fn decode_state_trie(&mut self) -> Result<Child, StateError> {
        if let Some(root) = self.state_trie {
            return Ok(root);
        }
        // Past the cached root only: account reads, already in the tag, call this first.
        crypto::profile_scope!(WitnessReads);
        let root = self
            .tries
            .decode(&self.state_root)
            .map_err(|error| match error {
                DecodeError::MissingRoot => StateError::MissingStateRoot,
                DecodeError::Malformed => StateError::MalformedNode,
            })?;
        self.state_trie = Some(root);
        Ok(root)
    }

    /// `get_account_optional`: `None` when the state trie has no account at `address`.
    pub fn account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.cached_account(address, crypto)?.account)
    }

    /// [`Self::account`] that caches nothing: the cache's account, else the trie's, which a
    /// later read walks to again. For a read made before a charge that may fail, which must
    /// leave nothing behind.
    pub fn account_uncached<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError> {
        if let Some(cached) = self.accounts.get(address) {
            return Ok(cached.account);
        }
        Ok(self.read_account(address, crypto)?.account)
    }

    /// `get_storage`: zero for an absent account, an empty storage root or an absent slot.
    pub fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        slot: &B256,
        crypto: &C,
    ) -> Result<U256, StateError> {
        crypto::profile_scope!(WitnessReads);
        let storage_root = self.cached_account(address, crypto)?.storage_root;
        if storage_root == self.tries.empty_root {
            return Ok(U256::ZERO);
        }
        let root = self
            .tries
            .decode(&storage_root)
            .map_err(|error| match error {
                DecodeError::MissingRoot => StateError::MissingStorageRoot,
                DecodeError::Malformed => StateError::MalformedNode,
            })?;
        let key = self.slot_key(slot, crypto);
        match self.tries.read(root, &key.0) {
            Err(ReadError::Placeholder) => Err(StateError::Placeholder),
            Err(ReadError::Malformed) => Err(StateError::MalformedNode),
            Ok(None) => Ok(U256::ZERO),
            Ok(Some(leaf)) => decode_storage_value(leaf).ok_or(StateError::MalformedStorage),
        }
    }

    /// The storage root `get_account_optional` caches for `address`: the empty-trie root for
    /// an absent account.
    pub fn storage_root<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<B256, StateError> {
        Ok(self.cached_account(address, crypto)?.storage_root)
    }

    /// `get_code`: the empty code needs no witness entry.
    pub fn code(&self, code_hash: &B256) -> Result<&'a [u8], StateError> {
        if *code_hash == KECCAK_EMPTY {
            return Ok(&[]);
        }
        self.nonempty_code(code_hash)
    }

    /// [`WitnessState::code`] for a hash the caller knows is not the empty code's: the
    /// overlay above asks only for those, and checks the empty code against its own copy.
    pub fn nonempty_code(&self, code_hash: &B256) -> Result<&'a [u8], StateError> {
        crypto::profile_scope!(WitnessReads);
        self.tries
            .index()
            .code(code_hash)
            .ok_or(StateError::MissingCode)
    }

    fn cached_account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<CachedAccount, StateError> {
        if let Some(cached) = self.accounts.get(address) {
            return Ok(*cached);
        }
        let cached = self.read_account(address, crypto)?;
        self.accounts.insert(*address, cached);
        Ok(cached)
    }

    /// The account at `address` in the state trie, read past the cache.
    fn read_account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<CachedAccount, StateError> {
        // Past the cache only: storage reads, already in the tag, look an account up here.
        crypto::profile_scope!(WitnessReads);
        let root = self.decode_state_trie()?;
        let key = crypto.keccak256(&address.0);
        let cached = match self.tries.read(root, &key.0) {
            Err(ReadError::Placeholder) => return Err(StateError::Placeholder),
            Err(ReadError::Malformed) => return Err(StateError::MalformedNode),
            Ok(None) => CachedAccount {
                account: None,
                storage_root: self.tries.empty_root,
                key,
            },
            Ok(Some(leaf)) => {
                let (account, storage_root) =
                    decode_account(leaf).ok_or(StateError::MalformedAccount)?;
                CachedAccount {
                    account: Some(account),
                    storage_root,
                    key,
                }
            }
        };
        Ok(cached)
    }

    /// `compute_state_root(block_diff)` (`witness_state.py`): each address's storage trie with its
    /// slots written, non-zero values first and zeros (deletions) after, each group in replay
    /// order, from the empty trie if the block cleared it; then the state trie with the new
    /// storage root of every account the diff does not change but whose storage it does, and
    /// then the diff's accounts in replay order, `None` deleting. Every write walks the trie
    /// and re-encodes its path whatever the value (`post_state`).
    ///
    /// The spec reads an account here only where its `get_account_optional` does: for the
    /// storage root of a storage address not cleared and not yet read, and for the accounts
    /// whose storage root alone changes. An account the diff changes takes the storage root
    /// the reads cached, the empty root if none did.
    pub fn post_state_root<D: BlockDiff, C: Crypto>(
        &mut self,
        diff: &D,
        crypto: &C,
    ) -> Result<B256, StateError> {
        crypto::profile_scope!(PostStateRoot);
        let mut mutation = Mutation::new();
        let mut value = value_buffer();
        let mut storage_roots: HashTable<Address, B256> =
            HashTable::with_capacity(diff.storage_addresses().count());
        for address in diff.storage_addresses() {
            let old_root = if diff.is_cleared(&address) {
                EMPTY_TRIE_ROOT
            } else {
                self.cached_account(&address, crypto)?.storage_root
            };
            let decoded = self.tries.decode(&old_root).map_err(|error| match error {
                DecodeError::MissingRoot => StateError::MissingStorageRoot,
                DecodeError::Malformed => StateError::MalformedNode,
            })?;
            mutation.reset();
            // mpt_set_storage_slots: insertions and updates, then deletions, each slot once, so
            // a batch fails exactly where the spec's one-by-one writes fail and the dispatcher
            // always batches.
            for deletions in [false, true] {
                for (slot, slot_value, maybe_same) in diff.slot_changes(&address) {
                    if slot_value.is_zero() != deletions {
                        continue;
                    }
                    let key = Key::secured(self.slot_key(&slot, crypto));
                    encode_storage_value(&slot_value, &mut value);
                    mutation.stage(&key, &value, maybe_same)?;
                }
            }
            let (new_root, _) =
                mutation.staged_root(self.tries.arena_mut(), decoded, Dispatch::Auto, crypto);
            let new_root = new_root?;
            storage_roots.insert(address, new_root);
        }

        let state_trie = self.decode_state_trie()?;
        mutation.reset();
        let storage_touched = diff.storage_addresses().chain(
            diff.cleared()
                .filter(|address| !diff.has_storage_changes(address)),
        );
        for address in storage_touched {
            if diff.has_account_change(&address) {
                continue;
            }
            let cached = self.cached_account(&address, crypto)?;
            let Some(account) = cached.account else {
                continue;
            };
            let storage_root = storage_roots
                .get(&address)
                .copied()
                .unwrap_or(EMPTY_TRIE_ROOT);
            encode_account(&account, &storage_root, &mut value);
            let key = Key::secured(cached.key);
            mutation.stage(&key, &value, storage_root == cached.storage_root)?;
        }
        for (address, account) in diff.accounts() {
            let cached = self.accounts.get(&address).copied();
            let key = Key::secured(match cached {
                Some(cached) => cached.key,
                None => crypto.keccak256(&address.0),
            });
            // An account read before the block is the trie's unless the read said otherwise.
            let maybe_same = match account {
                None => {
                    value.clear();
                    true
                }
                Some(account) => {
                    let storage_root = match storage_roots.get(&address) {
                        Some(root) => *root,
                        None if diff.is_cleared(&address) => EMPTY_TRIE_ROOT,
                        None => cached.map_or(EMPTY_TRIE_ROOT, |cached| cached.storage_root),
                    };
                    encode_account(&account, &storage_root, &mut value);
                    cached.is_none_or(|cached| {
                        cached.account == Some(account) && cached.storage_root == storage_root
                    })
                }
            };
            mutation.stage(&key, &value, maybe_same)?;
        }
        // A deletion of a key the state trie holds, before an insert, is where a batch may
        // differ from the spec's replay order; the dispatcher then applies the writes one by one.
        mutation
            .staged_root(self.tries.arena_mut(), state_trie, Dispatch::Auto, crypto)
            .0
    }

    fn slot_key<C: Crypto>(&mut self, slot: &B256, crypto: &C) -> B256 {
        if let Some(key) = self.slot_keys.get(slot) {
            return *key;
        }
        let key = crypto.keccak256(&slot.0);
        self.slot_keys.insert(*slot, key);
        key
    }
}

/// `_decode_account_from_leaf` (`witness_state.py`): a strict 4-item RLP list. Nonce and
/// balance are big-endian with leading zeros allowed (`int.from_bytes`); an empty string or an
/// empty list in any field is its default; a non-empty list, a root or code hash that is not 32
/// bytes, or a balance of 2^256 or more fails. The spec's nonce is unbounded; one past 256 bits
/// fails here, a deliberate divergence: no real chain or fixture has such a nonce.
pub fn decode_account(leaf: &[u8]) -> Option<(Account, B256)> {
    let mut outer = Decoder::new(leaf);
    let mut fields = outer.list().ok()?;
    outer.finish().ok()?;
    let nonce = integer_field(fields.item().ok()?)?;
    let balance = integer_field(fields.item().ok()?)?;
    let storage_root = hash_field(fields.item().ok()?, EMPTY_TRIE_ROOT)?;
    let code_hash = hash_field(fields.item().ok()?, KECCAK_EMPTY)?;
    fields.finish().ok()?;
    let account = Account {
        nonce,
        balance,
        code_hash,
    };
    Some((account, storage_root))
}

/// `rlp.decode_to(U256, leaf)` (`witness_state.py:get_storage`): one canonical integer of at
/// most 32 bytes. An empty leaf value is no RLP item at all and fails.
pub fn decode_storage_value(leaf: &[u8]) -> Option<U256> {
    let mut decoder = Decoder::new(leaf);
    let value = decoder.u256().ok()?;
    decoder.finish().ok()?;
    Some(value)
}

fn integer_field(item: Item<'_>) -> Option<U256> {
    match item {
        Item::Bytes(digits) => {
            let start = digits
                .iter()
                .position(|digit| *digit != 0)
                .unwrap_or(digits.len());
            U256::from_be_slice(digits.get(start..)?)
        }
        Item::List([]) => Some(U256::ZERO),
        Item::List(_) => None,
    }
}

fn hash_field(item: Item<'_>, default: B256) -> Option<B256> {
    match item {
        Item::Bytes([]) | Item::List([]) => Some(default),
        Item::Bytes(bytes) => B256::from_slice(bytes),
        Item::List(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use primitives::rlp::{write_bytes, write_list_header};

    enum Field<'a> {
        Bytes(&'a [u8]),
        List(&'a [u8]),
    }

    fn leaf(fields: &[Field<'_>]) -> Vec<u8> {
        let mut payload = Vec::new();
        for field in fields {
            match field {
                Field::Bytes(bytes) => write_bytes(&mut payload, bytes),
                Field::List(items) => {
                    write_list_header(&mut payload, items.len());
                    payload.extend_from_slice(items);
                }
            }
        }
        let mut out = Vec::new();
        write_list_header(&mut out, payload.len());
        out.extend(payload);
        out
    }

    #[test]
    fn account_fields_take_leading_zeros_and_empty_defaults() {
        let (account, storage_root) = decode_account(&leaf(&[
            Field::Bytes(&[0x00, 0x01]),
            Field::Bytes(&[0x00]),
            Field::Bytes(&[]),
            Field::List(&[]),
        ]))
        .unwrap();
        assert_eq!(account.nonce, U256::ONE);
        assert_eq!(account.balance, U256::ZERO);
        assert_eq!(account.code_hash, KECCAK_EMPTY);
        assert_eq!(storage_root, EMPTY_TRIE_ROOT);
        // 33 bytes whose first is zero fit 256 bits.
        let mut balance = vec![0x00];
        balance.extend([0xff; 32]);
        let (account, _) = decode_account(&leaf(&[
            Field::List(&[]),
            Field::Bytes(&balance),
            Field::Bytes(&[0x11; 32]),
            Field::Bytes(&[0x22; 32]),
        ]))
        .unwrap();
        assert_eq!(account.balance, U256::MAX);
        assert_eq!(account.nonce, U256::ZERO);
        assert_eq!(account.code_hash, B256([0x22; 32]));
    }

    #[test]
    fn account_fields_that_still_fail() {
        let empty = Field::Bytes(&[]);
        let mut over = vec![0x01];
        over.extend([0x00; 32]);
        for (name, encoded) in [
            (
                "three fields",
                leaf(&[Field::Bytes(&[]), Field::Bytes(&[]), Field::Bytes(&[])]),
            ),
            (
                "five fields",
                leaf(&[
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                ]),
            ),
            (
                "a non-empty list",
                leaf(&[
                    Field::List(&[0x80]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                ]),
            ),
            (
                "a 31-byte storage root",
                leaf(&[
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[0x11; 31]),
                    Field::Bytes(&[]),
                ]),
            ),
            (
                "a 33-byte code hash",
                leaf(&[
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[0x11; 33]),
                ]),
            ),
            (
                "a balance of 2^256",
                leaf(&[
                    Field::Bytes(&[]),
                    Field::Bytes(&over),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                ]),
            ),
            (
                "a nonce of 2^256 (a deliberate divergence)",
                leaf(&[
                    Field::Bytes(&over),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                    Field::Bytes(&[]),
                ]),
            ),
            ("not a list", vec![0x80]),
            ("empty", vec![]),
        ] {
            assert!(decode_account(&encoded).is_none(), "{name}");
        }
        let mut trailing = leaf(&[
            empty,
            Field::Bytes(&[]),
            Field::Bytes(&[]),
            Field::Bytes(&[]),
        ]);
        assert!(decode_account(&trailing).is_some());
        trailing.push(0x00);
        assert!(decode_account(&trailing).is_none());
    }

    #[test]
    fn presized_caches_answer_like_empty_ones() {
        let index = || WitnessIndex::build(core::iter::empty(), core::iter::empty(), &HostCrypto);
        let mut sized = WitnessState::with_capacity(index(), EMPTY_TRIE_ROOT, 64, 256);
        let mut plain = WitnessState::new(index(), EMPTY_TRIE_ROOT);
        assert_eq!(sized.accounts.len(), 0);
        for byte in 0..100u8 {
            let address = Address([byte; 20]);
            let slot = B256([byte; 32]);
            assert_eq!(sized.account(&address, &HostCrypto), Ok(None));
            assert_eq!(
                sized.storage(&address, &slot, &HostCrypto),
                plain.storage(&address, &slot, &HostCrypto)
            );
        }
        assert_eq!(sized.accounts.len(), 100);
    }

    /// An uncached read leaves the cache as it was: the account is cached by a read that
    /// caches, and answered from the cache after.
    #[test]
    fn an_uncached_read_leaves_the_cache_as_it_was() {
        let index = WitnessIndex::build(core::iter::empty(), core::iter::empty(), &HostCrypto);
        let mut state = WitnessState::new(index, EMPTY_TRIE_ROOT);
        let address = Address([1; 20]);
        assert_eq!(state.account_uncached(&address, &HostCrypto), Ok(None));
        assert_eq!(state.accounts.len(), 0);
        assert_eq!(state.account(&address, &HostCrypto), Ok(None));
        assert_eq!(state.accounts.len(), 1);
        assert_eq!(state.account_uncached(&address, &HostCrypto), Ok(None));
        assert_eq!(state.accounts.len(), 1);
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_in_the_slot_key_cache() {
        const SLOTS: usize = 1 << 18;
        let with_fold = |fold: u64, salt: u64| {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&fold.to_le_bytes());
            bytes[8..16].copy_from_slice(&salt.to_le_bytes());
            bytes[16..24].copy_from_slice(&salt.to_le_bytes());
            B256(bytes)
        };
        // Slots with home slots of their own at every size, then the same after slots of one
        // fold, which one probe window holds 32 of at every size.
        let spread = |i: u64| with_fold(primitives::testing::unmix(i), 0);
        let natural: Vec<B256> = (0..(SLOTS / 2) as u64).map(spread).collect();
        let mut colliding: Vec<B256> = (1..=1000u64).map(|salt| with_fold(0x5eed, salt)).collect();
        colliding.extend((0..(SLOTS / 2 - 1000) as u64).map(spread));
        let absent: Vec<B256> = (0..64u64).map(|i| B256([i as u8 + 1; 32])).collect();
        for keys in [natural, colliding] {
            // The cache's own table: a slot's secured key by slot.
            let leftover = primitives::testing::grown_out_slots::<B256, B256, u64>(
                &keys,
                |i| B256(U256::from_u64(!(i as u64)).to_be_bytes()),
                &absent,
                SLOTS,
            );
            assert!(leftover.left <= leftover.bound, "{leftover:?}");
        }
    }

    #[test]
    fn an_absent_account_has_the_empty_storage_root_and_reads_zero() {
        let index = WitnessIndex::build(core::iter::empty(), core::iter::empty(), &HostCrypto);
        let mut state = WitnessState::new(index, EMPTY_TRIE_ROOT);
        assert_eq!(state.tries.empty_root, EMPTY_TRIE_ROOT);
        let address = Address([7; 20]);
        assert_eq!(
            state.storage_root(&address, &HostCrypto),
            Ok(EMPTY_TRIE_ROOT)
        );
        assert_eq!(
            state.storage(&address, &B256([1; 32]), &HostCrypto),
            Ok(U256::ZERO)
        );
    }

    #[test]
    fn the_empty_code_needs_no_witness_entry_unless_the_caller_ruled_it_out() {
        let code: &[u8] = &[0x60, 0x00, 0x56];
        let codes = [code];
        let index = WitnessIndex::build([].iter().copied(), codes.iter().copied(), &HostCrypto);
        let state = WitnessState::new(index, EMPTY_TRIE_ROOT);
        let hash = HostCrypto.keccak256(code);
        assert_eq!(state.code(&hash), Ok(code));
        assert_eq!(state.nonempty_code(&hash), Ok(code));
        assert_eq!(state.code(&KECCAK_EMPTY), Ok(&[][..]));
        // Past the check, the empty code is a witness code like any other, and this one has none.
        assert_eq!(
            state.nonempty_code(&KECCAK_EMPTY),
            Err(StateError::MissingCode)
        );
        assert_eq!(state.code(&B256([1; 32])), Err(StateError::MissingCode));
    }

    #[test]
    fn storage_values_are_canonical_integers() {
        let value_of = |bytes: &[u8]| decode_storage_value(bytes);
        assert_eq!(value_of(&[0x05]), Some(U256::from_u64(5)));
        assert_eq!(value_of(&[0x80]), Some(U256::ZERO));
        assert_eq!(value_of(&[]), None);
        assert_eq!(value_of(&[0x82, 0x00, 0x05]), None);
        assert_eq!(value_of(&[0xc0]), None);
        assert_eq!(value_of(&[0x05, 0x05]), None);
    }
}
