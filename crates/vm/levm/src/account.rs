use ethrex_common::H256;
use ethrex_common::constants::EMPTY_TRIE_HASH;
use ethrex_common::seeded_hash::{SeededHashMap, SeededState};
use ethrex_common::types::{AccountState, GenesisAccount};
use ethrex_common::utils::keccak;
use ethrex_common::{U256, constants::EMPTY_KECCAK_HASH, types::AccountInfo};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// EIP-2929 warmth flag (valid iff `SlotEntry::tx_epoch == current_tx_epoch`).
pub const SLOT_FLAG_WARM: u32 = 1 << 0;
/// EIP-2200/3529 tx-start original value captured flag (valid iff `tx_epoch == current_tx_epoch`).
pub const SLOT_FLAG_HAS_ORIGINAL: u32 = 1 << 1;
/// Speculative `TxReads` recorded flag (valid iff `tx_epoch == current_tx_epoch`).
pub const SLOT_FLAG_READ_RECORDED: u32 = 1 << 2;
/// Streaming-flush dirty flag (flush-scoped: persists across txs until drained by
/// `get_state_transitions_tx` / `get_state_transitions`).
pub const SLOT_FLAG_DIRTY: u32 = 1 << 3;

/// Unified per-slot record co-locating current value, tx-local EIP-2929 warmth,
/// EIP-2200/3529 original-value index, speculative read-recording guard, `StateJournal`
/// dedup epoch, and streaming-flush dirty bit in a compact 48-byte entry (80-byte map bucket).
///
/// Transaction-start original values are stored out-of-line in `Substate::tx_originals`
/// (indexed by `original_idx` when `SLOT_FLAG_HAS_ORIGINAL` is set) so the >85% of slots
/// that are read-only do not pay 32 bytes of dead space per hash bucket.
#[derive(Clone, Copy, Debug)]
pub struct SlotEntry {
    pub current: U256,
    pub tx_epoch: u32,
    pub flags: u32,
    pub journal_epoch: u32,
    pub original_idx: u32,
}

const _: () = assert!(size_of::<SlotEntry>() == 48);

impl SlotEntry {
    #[inline(always)]
    pub const fn new(current: U256) -> Self {
        Self {
            current,
            tx_epoch: 0,
            flags: 0,
            journal_epoch: 0,
            original_idx: 0,
        }
    }

    #[inline(always)]
    pub const fn new_dirty(current: U256) -> Self {
        Self {
            current,
            tx_epoch: 0,
            flags: SLOT_FLAG_DIRTY,
            journal_epoch: 0,
            original_idx: 0,
        }
    }

    #[inline(always)]
    pub const fn new_warm(current: U256, tx_epoch: u32, read_recorded: bool) -> Self {
        let mut flags = SLOT_FLAG_WARM;
        if read_recorded {
            flags |= SLOT_FLAG_READ_RECORDED;
        }
        Self {
            current,
            tx_epoch,
            flags,
            journal_epoch: 0,
            original_idx: 0,
        }
    }

    /// Synchronizes tx-local flags and `journal_epoch` to `tx_epoch` in O(1),
    /// preserving only the flush-scoped [`SLOT_FLAG_DIRTY`] bit.
    #[inline(always)]
    pub fn sync_epoch(&mut self, tx_epoch: u32) {
        if self.tx_epoch != tx_epoch {
            self.tx_epoch = tx_epoch;
            self.flags &= SLOT_FLAG_DIRTY;
            self.journal_epoch = 0;
        }
    }

    #[inline(always)]
    pub const fn is_warm(&self, tx_epoch: u32) -> bool {
        self.tx_epoch == tx_epoch && (self.flags & SLOT_FLAG_WARM) != 0
    }

    #[inline(always)]
    pub const fn has_original(&self, tx_epoch: u32) -> bool {
        self.tx_epoch == tx_epoch && (self.flags & SLOT_FLAG_HAS_ORIGINAL) != 0
    }

    #[inline(always)]
    pub const fn is_read_recorded(&self, tx_epoch: u32) -> bool {
        self.tx_epoch == tx_epoch && (self.flags & SLOT_FLAG_READ_RECORDED) != 0
    }

    #[inline(always)]
    pub const fn is_dirty(&self) -> bool {
        (self.flags & SLOT_FLAG_DIRTY) != 0
    }

    #[inline(always)]
    pub fn clear_warm(&mut self, tx_epoch: u32) {
        if self.tx_epoch == tx_epoch {
            self.flags &= !SLOT_FLAG_WARM;
        }
    }

    #[inline(always)]
    pub fn clear_original(&mut self, tx_epoch: u32) {
        if self.tx_epoch == tx_epoch {
            self.flags &= !SLOT_FLAG_HAS_ORIGINAL;
        }
    }
}

/// Per-account unified storage table combining live [`SlotEntry`] records with a
/// deduplicated `(key, baseline)` dirty log for O(dirty) streaming state-transition diffs.
#[derive(Clone, Debug, Default)]
pub struct AccountStorage {
    /// Seeded: contracts choose the slot keys.
    pub(crate) entries: SeededHashMap<H256, SlotEntry>,
    /// Deduplicated `(key, pre_flush_baseline)` pairs for slots modified since the last
    /// `get_state_transitions_tx` / `get_state_transitions` flush. Each key is pushed at
    /// most once per flush (guarded by [`SLOT_FLAG_DIRTY`]).
    pub(crate) dirty_slots: Vec<(H256, U256)>,
}

impl AccountStorage {
    #[inline(always)]
    pub fn hasher(&self) -> &SeededState {
        self.entries.hasher()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.entries.capacity()
    }

    #[inline(always)]
    pub fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
    }

    #[inline(always)]
    pub fn contains_key(&self, key: &H256) -> bool {
        self.entries.contains_key(key)
    }

    #[inline(always)]
    pub fn get(&self, key: &H256) -> Option<&U256> {
        self.entries.get(key).map(|e| &e.current)
    }

    #[inline(always)]
    pub fn get_entry(&self, key: &H256) -> Option<&SlotEntry> {
        self.entries.get(key)
    }

    #[inline(always)]
    pub fn get_entry_mut(&mut self, key: &H256) -> Option<&mut SlotEntry> {
        self.entries.get_mut(key)
    }

    /// Inserts a slot value (clean cache fill on `None`; preserves the pre-flush baseline in
    /// `dirty_slots` if overwriting an already-resident slot with a different value).
    #[inline(always)]
    pub fn insert(&mut self, key: H256, value: U256) -> Option<U256> {
        match self.entries.get_mut(&key) {
            Some(entry) => {
                let prev = entry.current;
                if prev != value && (entry.flags & SLOT_FLAG_DIRTY) == 0 {
                    entry.flags |= SLOT_FLAG_DIRTY;
                    self.dirty_slots.push((key, prev));
                }
                entry.current = value;
                Some(prev)
            }
            None => {
                self.entries.insert(key, SlotEntry::new(value));
                None
            }
        }
    }

    /// Writes `new_value` to `key`, recording `(key, baseline)` into `dirty_slots` on the
    /// first mutation since the last flush (guarded by [`SLOT_FLAG_DIRTY`]).
    #[inline(always)]
    pub fn write_slot(&mut self, key: H256, new_value: U256, baseline: U256) {
        match self.entries.get_mut(&key) {
            Some(entry) => {
                if (entry.flags & SLOT_FLAG_DIRTY) == 0 {
                    entry.flags |= SLOT_FLAG_DIRTY;
                    self.dirty_slots.push((key, entry.current));
                }
                entry.current = new_value;
            }
            None => {
                self.entries.insert(key, SlotEntry::new_dirty(new_value));
                self.dirty_slots.push((key, baseline));
            }
        }
    }

    /// Returns the pre-flush baseline value of `key` if present in this storage table:
    /// if the slot was modified since the last flush, returns its recorded pre-flush baseline;
    /// otherwise returns its current (unmodified) value.
    pub fn pre_flush_value(&self, key: &H256) -> Option<U256> {
        let entry = self.entries.get(key)?;
        if entry.is_dirty()
            && let Some(&(_, baseline)) = self.dirty_slots.iter().find(|&&(k, _)| k == *key)
        {
            return Some(baseline);
        }
        Some(entry.current)
    }

    /// Returns `true` iff `key` in this account differs from its pre-flush baseline (via
    /// `dirty_slots`) or, if `initial_storage` is non-empty, from `initial_storage.get(key)`.
    #[inline]
    pub fn is_slot_changed(&self, key: &H256, initial_storage: Option<&AccountStorage>) -> bool {
        let Some(entry) = self.entries.get(key) else {
            return false;
        };
        if entry.is_dirty()
            && let Some(&(_, baseline)) = self.dirty_slots.iter().find(|&&(k, _)| k == *key)
        {
            return entry.current != baseline;
        }
        if let Some(init) = initial_storage
            && !init.is_empty()
        {
            return init.get(key) != Some(&entry.current);
        }
        false
    }

    #[inline(always)]
    pub fn dirty_slots(&self) -> &[(H256, U256)] {
        &self.dirty_slots
    }

    /// Clears all transaction-local metadata (`tx_epoch`, tx flags, `journal_epoch`,
    /// `original_idx`) while preserving flush-scoped `SLOT_FLAG_DIRTY` and `dirty_slots`.
    /// Used at account-import and displaced-storage restoration boundaries so imported or
    /// restored entries can never alias another VM's `tx_epoch` or `Substate::tx_originals`.
    pub fn scrub_tx_flags_preserving_dirty(&mut self) {
        for entry in self.entries.values_mut() {
            entry.tx_epoch = 0;
            entry.flags &= SLOT_FLAG_DIRTY;
            entry.journal_epoch = 0;
            entry.original_idx = 0;
        }
    }

    /// Clears all transaction-local metadata (`tx_epoch`, tx flags, `journal_epoch`,
    /// `original_idx`) and `dirty_slots`, leaving only committed `current` values.
    /// Must be called before moving or publishing an account into a shared/baseline cache
    /// (`system_seed`, `initial_accounts_state`) so imported entries can never alias a
    /// different database's `tx_epoch` or `Substate::tx_originals`.
    pub fn scrub_tx_metadata(&mut self) {
        self.dirty_slots.clear();
        for entry in self.entries.values_mut() {
            entry.tx_epoch = 0;
            entry.flags = 0;
            entry.journal_epoch = 0;
            entry.original_idx = 0;
        }
    }

    /// Drains `dirty_slots`, clears `SLOT_FLAG_DIRTY` on each referenced entry, and caps
    /// retained `dirty_slots` capacity after spikes.
    pub fn drain_dirty_and_cap(&mut self) {
        const MAX_RETAINED_DIRTY_SLOTS_CAP: usize = 512;
        for (key, _) in self.dirty_slots.drain(..) {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.flags &= !SLOT_FLAG_DIRTY;
            }
        }
        if self.dirty_slots.capacity() > MAX_RETAINED_DIRTY_SLOTS_CAP {
            self.dirty_slots = Vec::new();
        }
    }

    #[inline(always)]
    pub fn clear(&mut self) {
        self.entries.clear();
        self.dirty_slots.clear();
    }

    #[inline(always)]
    pub fn keys(&self) -> impl Iterator<Item = &H256> {
        self.entries.keys()
    }

    #[inline(always)]
    pub fn iter(&self) -> impl Iterator<Item = (&H256, &U256)> {
        self.entries.iter().map(|(k, e)| (k, &e.current))
    }

    #[inline]
    pub fn into_map(self) -> SeededHashMap<H256, SlotEntry> {
        self.entries
    }
}

impl std::ops::Index<&H256> for AccountStorage {
    type Output = U256;

    #[inline]
    #[expect(
        clippy::indexing_slicing,
        reason = "Index trait contract delegates directly to HashMap::index"
    )]
    fn index(&self, key: &H256) -> &Self::Output {
        &self.entries[key].current
    }
}

impl PartialEq for AccountStorage {
    fn eq(&self, other: &Self) -> bool {
        if self.entries.len() != other.entries.len() {
            return false;
        }
        self.entries
            .iter()
            .all(|(k, e)| other.entries.get(k).is_some_and(|o| o.current == e.current))
    }
}

impl Eq for AccountStorage {}

impl From<SeededHashMap<H256, U256>> for AccountStorage {
    fn from(map: SeededHashMap<H256, U256>) -> Self {
        let entries = map
            .into_iter()
            .map(|(k, v)| (k, SlotEntry::new(v)))
            .collect();
        Self {
            entries,
            dirty_slots: Vec::new(),
        }
    }
}

impl FromIterator<(H256, U256)> for AccountStorage {
    fn from_iter<T: IntoIterator<Item = (H256, U256)>>(iter: T) -> Self {
        let entries = iter
            .into_iter()
            .map(|(k, v)| (k, SlotEntry::new(v)))
            .collect();
        Self {
            entries,
            dirty_slots: Vec::new(),
        }
    }
}

impl Extend<(H256, U256)> for AccountStorage {
    fn extend<T: IntoIterator<Item = (H256, U256)>>(&mut self, iter: T) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<'a> IntoIterator for &'a AccountStorage {
    type Item = (&'a H256, &'a U256);
    type IntoIter = std::iter::Map<
        std::collections::hash_map::Iter<'a, H256, SlotEntry>,
        fn((&'a H256, &'a SlotEntry)) -> (&'a H256, &'a U256),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(k, e)| (k, &e.current))
    }
}

impl IntoIterator for AccountStorage {
    type Item = (H256, U256);
    type IntoIter = std::iter::Map<
        std::collections::hash_map::IntoIter<H256, SlotEntry>,
        fn((H256, SlotEntry)) -> (H256, U256),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter().map(|(k, e)| (k, e.current))
    }
}

impl Serialize for AccountStorage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (k, e) in &self.entries {
            map.serialize_entry(k, &e.current)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for AccountStorage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = SeededHashMap::<H256, U256>::deserialize(deserializer)?;
        Ok(Self::from(map))
    }
}

/// Similar to `Account` struct but suited for LEVM implementation.
/// Difference is this doesn't have code and it contains an additional `status` field for decision-making.
/// The code is stored in the `GeneralizedDatabase` and can be accessed with its hash.\
/// **Some advantages:**
/// - We'll fetch the code only if we need to, this means less accesses to the database.
/// - If there's duplicate code between accounts (which is pretty common) we'll store it in memory only once.
/// - We'll be able to make better decisions without relying on external structures, based on the current status of an Account. e.g. If it was untouched we skip processing it when calculating Account Updates, or if the account has been destroyed and re-created with same address we know that the storage on the Database is not valid and we shouldn't access it, etc.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevmAccount {
    pub info: AccountInfo,
    /// Unified per-account storage table (seeded: contracts choose the slot keys).
    pub storage: AccountStorage,
    /// If true it means that attempting to create an account with this address it would at least collide because of storage.
    /// We just care about this kind of collision if the account doesn't have code or nonce. Otherwise its value doesn't matter.
    /// For more information see EIP-7610: https://eips.ethereum.org/EIPS/eip-7610
    /// Warning: This attribute should only be used for handling create collisions as it's not necessary appropriate for every scenario. Read the caveat below.
    ///
    /// How this works:
    /// - When getting an account from the DB this is set to true if the account has non-empty storage root.
    /// - Upon destruction of an account this is set to false because storage is emptied for sure.
    ///
    /// **Important Caveat**
    /// This only works for accounts of these characteristics that have been created in the past, we consider that accounts with storage
    /// but no nonce or code cannot be created anymore, otherwise the fix would need to be more complex because we should keep track of the
    /// storage root of an account during execution instead of just keeping track of it when fetching it from the Database or updating it when
    /// destroying it. The EIP that adds to the spec this check did it because there are 28 accounts with these characteristics already deployed
    /// in mainnet (back when they were deployed with nonce 0), but they cannot be created intentionally anymore.
    pub has_storage: bool,
    /// Current status of the account.
    pub status: AccountStatus,
    /// Whether this account exists in the state trie.
    /// Used for EIP-7702 auth refund: `account_exists` (EELS) differs from `!is_empty()`.
    /// An account can exist but be empty (e.g., has non-empty storage root only).
    /// Default is `false` (non-existent); set to `true` when loaded from DB with actual state.
    pub exists: bool,
}

// This is used only in state_v2 runner, storage is already fully filled in the genesis account.
impl From<GenesisAccount> for LevmAccount {
    fn from(genesis: GenesisAccount) -> Self {
        let storage: AccountStorage = genesis
            .storage
            .into_iter()
            .map(|(key, value)| (H256::from(key.to_big_endian()), value))
            .collect();

        LevmAccount {
            info: AccountInfo {
                code_hash: keccak(genesis.code),
                balance: genesis.balance,
                nonce: genesis.nonce,
            },
            has_storage: !storage.is_empty(),
            storage,
            status: AccountStatus::Unmodified,
            exists: true,
        }
    }
}
impl From<AccountState> for LevmAccount {
    fn from(state: AccountState) -> Self {
        let is_default = state == AccountState::default();
        LevmAccount {
            info: AccountInfo {
                code_hash: state.code_hash,
                balance: state.balance,
                nonce: state.nonce,
            },
            storage: Default::default(),
            status: AccountStatus::Unmodified,
            has_storage: state.storage_root != *EMPTY_TRIE_HASH,
            // An account with all default fields was not found in the DB.
            // Post-EIP-161, truly empty accounts are pruned from the trie,
            // so default == non-existent. Accounts with non-empty storage root
            // but empty balance/nonce/code DO exist (state != default).
            exists: !is_default,
        }
    }
}

impl LevmAccount {
    pub fn mark_destroyed(&mut self) {
        self.status = AccountStatus::Destroyed;
    }

    pub fn mark_modified(&mut self) {
        if self.status == AccountStatus::Unmodified {
            self.status = AccountStatus::Modified;
        }
        if self.status == AccountStatus::Destroyed {
            self.status = AccountStatus::DestroyedModified;
        }
        // A modified account exists in the current state
        // (even if it didn't exist in the trie before this tx).
        self.exists = true;
    }

    pub fn has_nonce(&self) -> bool {
        self.info.nonce != 0
    }

    pub fn has_code(&self) -> bool {
        self.info.code_hash != *EMPTY_KECCAK_HASH
    }

    pub fn create_would_collide(&self) -> bool {
        self.has_code() || self.has_nonce() || self.has_storage
    }

    pub fn is_empty(&self) -> bool {
        self.info.is_empty()
    }

    /// Checks if the account is unmodified.
    pub fn is_unmodified(&self) -> bool {
        matches!(self.status, AccountStatus::Unmodified)
    }

    /// Clones the account's metadata (info + flags) but leaves `storage` empty.
    ///
    /// Used on the streaming-executor read-fault path (`load_account`): when the streaming
    /// merkleizer drains `current_accounts_state`, a hot account re-faulted on the next tx would
    /// otherwise deep-copy its entire accumulated storage map (hundreds–thousands of slots) just
    /// so the tx can read the ~3 it touches. Cloning info/flags only and faulting those slots in
    /// lazily avoids that copy. Correctness relies on `get_storage_value` resolving a `current`
    /// miss against `initial_accounts_state` (the committed in-block baseline) before the
    /// pre-block store, which keeps the diff invariant "every key in `current.storage` is also in
    /// `initial.storage`" intact.
    ///
    /// Destructured (not `..`) so adding a field to `LevmAccount` fails to compile here until it
    /// is explicitly carried — a missing flag would silently corrupt the state-transition diff.
    #[inline]
    pub fn clone_without_storage(&self) -> Self {
        let Self {
            info,
            storage: _,
            has_storage,
            status,
            exists,
        } = self;
        Self {
            info: info.clone(),
            storage: Default::default(),
            has_storage: *has_storage,
            status: status.clone(),
            exists: *exists,
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountStatus {
    #[default]
    /// Account was only read and not mutated at all.
    Unmodified,
    /// Account accessed mutably, doesn't necessarily mean that its state has changed though but it could
    Modified,
    /// Contract executed a SELFDESTRUCT
    Destroyed,
    /// Contract has been destroyed and then modified
    /// This is a particular state because we'll still have in the Database the storage (trie) values but they are actually invalid.
    DestroyedModified,
}
