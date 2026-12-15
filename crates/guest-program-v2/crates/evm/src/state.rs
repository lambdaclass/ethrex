//! The state overlay (`state_tracker.py`): one table of accounts keyed by address and one of
//! slots keyed by (address, slot), in the bounded hash table, over a read-only [`StateSource`]
//! that a miss reaches once.
//!
//! The spec layers three dictionaries (transaction writes over block writes over the pre-state)
//! and copies the transaction's on every frame snapshot. Here each entry holds its current value
//! and its value at the start of the transaction, and a journal of reversible changes undoes a
//! frame: a snapshot is the journal's length. Committing a transaction folds its journaled
//! changes into the start-of-transaction values, the spec's `incorporate_tx_into_block`.
//!
//! A storage clear (`destroy_storage`) cannot enumerate the slots it hides, so it bumps the
//! account's clear count instead: a slot write is live only while it carries the account's
//! current count, and once the count is not zero the source's slots read as zero. The count at
//! the start of the transaction plays the same part for `get_storage_original`.
//!
//! Warm marks and `created_accounts` are tagged with the transaction they belong to, so a new
//! transaction starts with both empty without touching an entry. `created_accounts` is never
//! journaled: the spec does not roll it back (`copy_tx_state`). The frames' `accounts_to_delete` is
//! one list for the transaction, journaled, so a failed frame's self-destructs leave with its other
//! changes and what remains at the end is the top frame's set. Transient storage is one table of
//! [`TRANSIENT_KEYS`] keys' slots, made at the block's first TSTORE, emptied at each transaction's
//! start at the cost of the keys the last one stored, and never grown or sized from a gas limit: a
//! table sized from each transaction's gas would leave one behind for each larger limit of a ladder
//! of cheap transactions, and one that grew would leave its slot array behind at every doubling.
//! Past the table's keys, a key whose probe window has a vacant slot takes it and one whose window
//! is full goes to the overflow map. The entries, about 88 bytes a key, and the overflow's nodes,
//! 16 bytes a key, stay allocated when the table is emptied (`primitives::hash_table`), so a block
//! spends at most one transaction's worth (about 17 MB for a 2^24-gas transaction's 167,773 keys),
//! where memory freed at each transaction's end would have added up over a 200,000,000-gas block.
//!
//! A deployment's code is kept in one byte buffer in the order of the deployments, and a revert
//! that undoes one truncates the buffer to where it began: ZisK's allocator never frees, and a
//! block can deploy and revert a 64 KiB code for about 40,000 gas, so a copy per deployment
//! would grow without bound while the live deployments stay within what state gas pays for
//! (1,530 a byte).
//!
//! Account, storage and code reads go through the spec's functions here (`get_account_optional`,
//! `get_pre_state_account_optional`, `get_storage`, `get_code`).
//!
//! The block diff (`extract_block_diff`) is every write that survived, unchanged values included,
//! in the order of the spec's dicts: a key's first surviving write in the block. A commit's journal
//! is exactly the transaction's surviving changes in order, so the commit appends each account at
//! its first change there, and each slot written after its account's last surviving clear at the
//! first such write; a surviving clear first drops the account's slots, as
//! `incorporate_tx_into_block` pops them. An account's slots are a list linked through the diff's
//! slot records, appended in order. The diff costs 20 bytes per account written, and 56 per slot
//! written in a transaction, which a cold access pays for, plus 20 per account whose slots a
//! transaction writes.
//!
//! The overlay also keeps the block access list (EIP-7928). An account or slot passed to those
//! reads is flagged read on its entry for the rest of the block, so reads made in frames that fail
//! stay (`restore_tx_state` keeps them) and recording a read allocates nothing. Committing a
//! transaction first compares each account and slot it wrote with its value when its block access
//! index began and records the difference ([`crate::bal`]), as `update_builder_from_tx` does before
//! the transaction's writes merge.
//!
//! The list costs memory in two places. Every entry, warmed-only ones included, carries its
//! read flag, its index-start value and its latest record: about 110 more bytes per account
//! entry and 48 per slot entry, so the overlay's tables grow by that much per entry they are
//! sized for. And each index records at most one change per account or slot it changed, about
//! 100 bytes each, which gas bounds: a slot differs from its index's start only after an SSTORE
//! that moved it from its original value (10,000 gas plus the access), and an account only
//! after a write that some charge of at least 5,000 gas paid for (a value transfer, an
//! authorization, a self-destruct), or as the sender or coinbase of a transaction, which costs
//! 12,000. A block of `g` gas, plus the 30,000,000 each of its six system calls may spend (two
//! before the transactions, four after), holds fewer than `(g + 180,000,000) / 2,000` records,
//! plus one per withdrawal recipient, whose credit costs no gas.
//!
//! A storage clear needs no record of its own: SSTORE reads a slot before it writes it, so
//! every slot whose pending write `destroy_storage` turns into a read is flagged read already.
//!
//! Each account and slot flagged read is counted once, as an item of the list
//! (`validate_block_access_list_gas_limit`): every address passed to `get_account_optional` or
//! `get_pre_state_account_optional` is an account of the list and every slot passed to
//! `get_storage` one of its storage keys, SSTORE reads its slot before it writes it, and nothing
//! leaves the list: reads survive reverts, and a change undone at its index leaves its slot or
//! account behind as read. The count can fall short of the list's items (an address named only by
//! its slots is not counted) but never exceed them, so once it passes the limit a block sets
//! (`limit_access_list_items`), the spec's item check at the end of `apply_body` fails the block
//! whatever comes between, and the read that passes it fails the block at once. That keeps the
//! entries reads create here and in the witness caches within the item limit, `gas_limit // 2000`,
//! even for the system calls and withdrawals, which no block gas pays for.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crypto::{Crypto, KECCAK_EMPTY};
use primitives::chunks::{Chunks, Presized};
use primitives::hash_table::Entry;
use primitives::{Address, B256, HashTable, TableKey, U256};
pub use trie::{Account, StateError};

use crate::bal::{self, AccountChange, SlotChange};
use crate::bal_order::{self, AddressIds};

/// `EMPTY_ACCOUNT`.
pub const EMPTY_ACCOUNT: Account = Account {
    nonce: U256::ZERO,
    balance: U256::ZERO,
    code_hash: KECCAK_EMPTY,
};

/// [`EMPTY_ACCOUNT`] where [`State::empty_account`] and [`State::is_empty_code`] read it:
/// read-only data, which ZisK reads for less than a copy in RAM.
static EMPTY_ACCOUNT_HOME: Account = EMPTY_ACCOUNT;

/// The read-only state under the overlay: the witness for a block, the fixture's pre-state for
/// a state test. Every method is answered at most once per key; the overlay keeps the answer.
pub trait StateSource<'a> {
    /// `get_account_optional` on the pre-state.
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError>;

    /// `get_storage` on the pre-state: zero for an absent account or slot.
    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        crypto: &C,
    ) -> Result<U256, StateError>;

    /// `get_code` on the pre-state, for a hash other than `keccak256(b"")`.
    fn code(&mut self, code_hash: &B256) -> Result<&'a [u8], StateError>;

    /// [`Self::account`] that a source which caches keeps nothing of.
    fn account_uncached<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError> {
        self.account(address, crypto)
    }
}

impl<'a> StateSource<'a> for trie::WitnessState<'a> {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError> {
        trie::WitnessState::account(self, address, crypto)
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        crypto: &C,
    ) -> Result<U256, StateError> {
        trie::WitnessState::storage(self, address, key, crypto)
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'a [u8], StateError> {
        trie::WitnessState::nonempty_code(self, code_hash)
    }

    fn account_uncached<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError> {
        trie::WitnessState::account_uncached(self, address, crypto)
    }
}

/// Why execution cannot go on; each makes the block invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fatal {
    /// A read the witness cannot answer.
    State(StateError),
    /// A balance or nonce past its range, where the spec's integers raise.
    Arithmetic,
    /// BLOCKHASH asked for an ancestor within the last 256 blocks whose hash the block does not
    /// have, where the spec's `block_hashes[-age]` raises.
    UnknownAncestor,
    /// The block has read more accounts and storage keys than its access list may name
    /// (`validate_block_access_list_gas_limit`), which it can never take back.
    AccessListItems,
}

impl From<StateError> for Fatal {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

/// A storage slot of an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlotKey {
    pub address: Address,
    pub key: B256,
}

impl TableKey for SlotKey {
    fn fold(&self) -> u64 {
        self.address.fold() ^ self.key.fold().rotate_left(29)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AccountEntry {
    /// Whether the source was asked: the two values below are meaningful only then.
    loaded: bool,
    /// The account at the start of the transaction (`get_pre_state_account_optional`).
    tx_start: Option<Account>,
    current: Option<Account>,
    /// Storage clears of the block so far; a slot write is live only under this count.
    clears: u32,
    tx_start_clears: u32,
    /// The transaction that warmed the address, or 0.
    warm: u32,
    /// The transaction that created the account here, or 0.
    created: u32,
    /// Read in the block: an account of the block access list.
    read: bool,
    /// The account when the block access index `index_start_at` first wrote it
    /// (`_index_start_account`).
    index_start: Option<Account>,
    index_start_at: Option<u32>,
    /// 1 + the position of its latest change record, or 0.
    change: u32,
    /// In the block diff's `account_changes`: a write of the account survived.
    written: bool,
    /// 1 + its position in [`State::diff_storage`] while in `storage_changes`, or 0.
    storage_order: u32,
    /// 1 + the first and last of its slots in [`State::diff_slots`], or 0.
    slots_head: u32,
    slots_tail: u32,
}

const UNTOUCHED_ACCOUNT: AccountEntry = AccountEntry {
    loaded: false,
    tx_start: None,
    current: None,
    clears: 0,
    tx_start_clears: 0,
    warm: 0,
    created: 0,
    read: false,
    index_start: None,
    index_start_at: None,
    change: 0,
    written: false,
    storage_order: 0,
    slots_head: 0,
    slots_tail: 0,
};

/// One write of a slot, live under the clear count it carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Write {
    value: U256,
    clears: u32,
    written: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SlotEntry {
    /// The source's value, once asked.
    source: Option<U256>,
    /// The last write, in this transaction or before it.
    current: Write,
    /// The last write before this transaction.
    committed: Write,
    warm: u32,
    /// Passed to `get_storage` in the block: a read of the block access list.
    read: bool,
    /// The slot when the block access index `index_start_at` first wrote it
    /// (`_index_start_storage`).
    index_start: U256,
    index_start_at: Option<u32>,
    /// 1 + the position of its latest change record, or 0.
    change: u32,
    /// The commit that put it in its account's slots of the block diff, or 0.
    diff_commit: u32,
}

/// A storage slot [`State::slot`] looked up for the accesses of one SLOAD or SSTORE, which then
/// probe no table: its entry, and its account's clear counts and whether the running
/// transaction created it, which nothing within one opcode changes.
#[derive(Clone, Copy, Debug)]
pub struct SlotRef {
    key: SlotKey,
    /// Its entry of the slot table ([`HashTable::find`]), which never moves: the table is never
    /// emptied. `u32::MAX` for a key the table could not take.
    entry: u32,
    clears: u32,
    tx_start_clears: u32,
    created: bool,
}

#[derive(Clone, Copy)]
struct CodeEntry {
    /// Where the code begins in the code buffer, and its length.
    start: usize,
    len: usize,
    /// A deployment that a revert undid is no longer served.
    live: bool,
}

/// One reversible change: what undoing it restores. A `u32` is the changed key's entry in the
/// account or slot table ([`HashTable::find`]), which never moves, so undoing and committing
/// probe no table; `u32::MAX` for a key the table could not take, which no entry answers, as no
/// lookup of its key would.
#[derive(Clone, Copy)]
enum Change {
    Account {
        address: Address,
        entry: u32,
        previous: Option<Account>,
    },
    Clear(u32),
    Slot {
        key: SlotKey,
        entry: u32,
        previous: Write,
        /// The account's clear count when written: the write survives the transaction only
        /// when no later clear raised it.
        clears: u32,
    },
    WarmAccount(u32),
    WarmSlot(u32),
    Transient {
        key: SlotKey,
        previous: U256,
    },
    Code(B256),
    /// An address added to `accounts_to_delete`.
    Deletion,
}

/// A frame's snapshot: the journal's length when it began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint(usize);

/// The keys transient storage holds in its table's slots at load 1/2 (262,144 slots, 2 MiB): a
/// transaction under EIP-7825's cap stores at most 167,773 (2^24 gas of 100-gas TSTOREs), which
/// fill the slots to under 2/3, so only keys folded into one probe window reach the overflow,
/// at O(log n) each. At 32,768 slots, a transaction of 100,000 distinct keys would send most of
/// them through a full window into the overflow: 32 probes and a tree operation for each.
pub const TRANSIENT_KEYS: usize = 1 << 17;

/// The account and slot tables keep the entries they are presized for in one array
/// ([`Presized`]), and any past it in chunks: an access to an entry is then an index into the
/// array, where in chunks it first reads its chunk's address.
type Accounts = HashTable<Address, AccountEntry, u64, Presized<Entry<Address, AccountEntry>>>;
type Slots = HashTable<SlotKey, SlotEntry, u64, Presized<Entry<SlotKey, SlotEntry>>>;

pub struct State<'a, S> {
    source: S,
    accounts: Accounts,
    /// The entry of `accounts` the account looked up last was found in.
    account_hint: usize,
    slots: Slots,
    /// The entry of `slots` the slot looked up last was found in.
    slot_hint: usize,
    /// Made at the block's first TSTORE.
    transient: Option<HashTable<SlotKey, U256>>,
    codes: HashTable<B256, CodeEntry>,
    /// Boxed: only code deployments and their undoing touch it, and in line its 16 more bytes
    /// would push the per-transaction fields past a 12-bit offset of the frame holding a `State`.
    #[allow(clippy::box_collection)]
    code_bytes: Box<Vec<u8>>,
    /// The running transaction's `accounts_to_delete`, an address once for each SELFDESTRUCT
    /// that scheduled it.
    deletions: Chunks<Address>,
    journal: Chunks<Change>,
    /// Every address and slot with an entry, in the order they were first touched.
    touched_accounts: Chunks<Address>,
    touched_slots: Chunks<SlotKey>,
    /// The current transaction's tag; 0 tags nothing.
    tx: u32,
    /// The block access index of the transaction or system operation running.
    access_index: u32,
    account_changes: Chunks<AccountChange>,
    slot_changes: Chunks<SlotChange>,
    /// Accounts and slots read in the block so far, and the most the block access list may
    /// hold.
    items: usize,
    item_limit: usize,
    /// Whether commits record the block access list's changes.
    access_list: bool,
    /// Commits so far.
    commits: u32,
    /// The block diff's `account_changes`, in order.
    diff_accounts: Chunks<Address>,
    /// Each address as it joined `storage_changes`; one an account's clear dropped stays here,
    /// and only the position its entry holds counts.
    diff_storage: Chunks<Address>,
    /// Each slot as it joined its account's slots of `storage_changes`, by its entry of the slot
    /// table, and 1 + the next of that account's, or 0. The entry holds the key and the value,
    /// so the diff reads both without a probe.
    diff_slots: Chunks<(u32, u32)>,
    /// [`KECCAK_EMPTY`], which the per-frame and per-transaction code checks compare with
    /// ([`State::is_empty_code`]), and [`EMPTY_ACCOUNT`], which an absent account reads as
    /// ([`State::empty_account`]), both in [`EMPTY_ACCOUNT_HOME`]. Read through the `State`
    /// register, each address is one load on every build; a constant's own takes an `auipc`
    /// and an `addi` whose low part, and so ZisK's op for it, changes with where the code and
    /// the data land. Pointers rather than copies keep `State` small enough for the
    /// per-transaction fields to stay within a 12-bit offset of the frame holding it.
    empty_code_hash: &'static B256,
    empty_account: &'static Account,
    _source: core::marker::PhantomData<&'a ()>,
}

/// RISC-V loads, stores and `addi` reach at most 2047 bytes past a base register. A field past
/// that costs every function that touches it a second base and a saved register, 3 instructions
/// a call, so the fields the account and storage paths touch on every opcode, and those each
/// commit reads, end within it.
const _: () = {
    type Guest = State<'static, trie::WitnessState<'static>>;
    macro_rules! within_reach {
        ($($field:ident: $ty:ty),* $(,)?) => {
            $(assert!(
                core::mem::offset_of!(Guest, $field) + core::mem::size_of::<$ty>() <= 2048,
                concat!("State's `", stringify!($field), "` ends past a 12-bit offset")
            );)*
        };
    }
    within_reach!(
        source: trie::WitnessState<'static>,
        accounts: Accounts,
        account_hint: usize,
        slots: Slots,
        slot_hint: usize,
        transient: Option<HashTable<SlotKey, U256>>,
        codes: HashTable<B256, CodeEntry>,
        code_bytes: Box<Vec<u8>>,
        journal: Chunks<Change>,
        touched_accounts: Chunks<Address>,
        touched_slots: Chunks<SlotKey>,
        tx: u32,
        access_index: u32,
        items: usize,
        item_limit: usize,
        access_list: bool,
        commits: u32,
        deletions: Chunks<Address>,
        account_changes: Chunks<AccountChange>,
        slot_changes: Chunks<SlotChange>,
        diff_accounts: Chunks<Address>,
        diff_storage: Chunks<Address>,
        diff_slots: Chunks<(u32, u32)>,
        empty_code_hash: &'static B256,
        empty_account: &'static Account,
    );
    assert!(
        core::mem::offset_of!(Guest, source) + trie::WitnessState::EMPTY_ROOT_END <= 2048,
        "State's `source` holds its empty-trie root past a 12-bit offset"
    );
};

impl<'a, S: StateSource<'a>> State<'a, S> {
    /// An overlay whose tables hold `accounts` and `slots` entries without growing.
    pub fn new(source: S, accounts: usize, slots: usize) -> Self {
        Self {
            source,
            accounts: Accounts::with_capacity(accounts),
            account_hint: 0,
            slots: Slots::with_capacity(slots),
            slot_hint: 0,
            transient: None,
            codes: HashTable::with_capacity(0),
            code_bytes: Box::default(),
            deletions: Chunks::new(),
            journal: Chunks::new(),
            touched_accounts: Chunks::new(),
            touched_slots: Chunks::new(),
            tx: 0,
            access_index: 0,
            account_changes: Chunks::new(),
            slot_changes: Chunks::new(),
            items: 0,
            item_limit: usize::MAX,
            access_list: true,
            commits: 0,
            diff_accounts: Chunks::new(),
            diff_storage: Chunks::new(),
            diff_slots: Chunks::new(),
            empty_code_hash: &EMPTY_ACCOUNT_HOME.code_hash,
            empty_account: &EMPTY_ACCOUNT_HOME,
            _source: core::marker::PhantomData,
        }
    }

    /// Whether `code_hash` is the empty code's.
    #[inline(always)]
    pub(crate) fn is_empty_code(&self, code_hash: &B256) -> bool {
        *code_hash == *self.empty_code_hash
    }

    /// [`EMPTY_ACCOUNT`], for an absent account's reads.
    #[inline(always)]
    pub(crate) fn empty_account(&self) -> &'static Account {
        self.empty_account
    }

    /// `get_account`: [`EMPTY_ACCOUNT`] for an absent account.
    #[inline(always)]
    pub(crate) fn account_or_empty<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Account, Fatal> {
        crypto::profile_scope!(State);
        // Copied straight from the entry, and the empty account's address read only for an
        // absent one: copying the entry's `Option` out first, or `unwrap_or(*empty)`, adds
        // copies, and reading the address before the lookup holds one more register across
        // the lookup's call.
        Ok(match self.loaded_entry(address, crypto)?.current {
            Some(account) => account,
            None => *self.empty_account,
        })
    }

    /// Fails every read past `limit` accounts and slots read in the block with
    /// [`Fatal::AccessListItems`]: the block access list's item limit, `gas_limit // 2000`
    /// (`validate_block_access_list_gas_limit`). Without it reads are not limited.
    pub fn limit_access_list_items(&mut self, limit: usize) {
        self.item_limit = limit;
    }

    /// Commits record no block access list: a block of a fork without one (EIP-7928). Its
    /// records would read, at the commit, the starting value of a slot the transaction wrote
    /// without reading (one of an account it created), which BPO2 never reads.
    pub fn without_access_list(&mut self) {
        self.access_list = false;
    }

    /// Sets the block access index the next commits record their changes at: 0 for the system
    /// calls before the transactions, `i + 1` for transaction `i`, `n + 1` for the withdrawals
    /// and the system calls after them (`fork.py:apply_body`).
    pub fn set_access_index(&mut self, index: u32) {
        self.access_index = index;
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    /// Starts a transaction: no address or slot is warm, transient storage is empty and no
    /// account was created in it.
    pub fn begin_transaction(&mut self) {
        crypto::profile_scope!(State);
        self.tx = self.tx.wrapping_add(1).max(1);
        if let Some(transient) = &mut self.transient {
            transient.clear();
        }
        self.deletions.clear();
    }

    /// `incorporate_tx_into_block`: the block access list's records of the transaction's
    /// surviving changes, then those changes become the values the next transaction starts
    /// from. An error makes the block invalid: the index-start value of a slot the transaction
    /// wrote without reading it first (one of an account it created) is read here, from the
    /// source, as `_get_pre_tx_storage` reads it.
    pub fn commit_transaction<C: Crypto>(&mut self, crypto: &C) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        // Taken out for one walk that updates the tables through `self`; put back after it,
        // and emptied when the walk succeeds.
        let journal = core::mem::take(&mut self.journal);
        // A walk for each case, so a block without a list tests for one at no change.
        let folded = if self.access_list {
            self.fold_journal::<C, true>(&journal, crypto)
        } else {
            self.fold_journal::<C, false>(&journal, crypto)
        };
        self.journal = journal;
        folded?;
        self.journal.clear();
        Ok(())
    }

    /// One walk of the committing transaction's journal: each change is recorded in the block
    /// access list (`update_builder_from_tx`) when the block builds one, takes its place in the
    /// block diff's order (`incorporate_tx_into_block`'s merge of the transaction's writes into
    /// the block's), then becomes the value the next transaction starts from.
    ///
    /// A record reads the change's start-of-transaction value only at the first change of its
    /// key at this index, which comes before that key's value moves: a later one finds the
    /// index's start already taken (a record of an account this commit already made is not
    /// remade), and a slot whose write a clear dropped is skipped at every change alike.
    ///
    /// The order reads a slot's committed write and its account's start-of-transaction clear
    /// count, which tell whether the block's dict held the slot before this transaction. The
    /// clear counts move only after the walk, so every change reads the start count. A slot's
    /// committed write moves at its first change here, so a later change of the same slot reads
    /// the transaction's write instead of the start one, and gets the same answer. After a
    /// clear in the transaction, neither holds the slot: the change's count is not the start
    /// count. With no clear, a slot the first change found not held was appended then, and one
    /// it found held is held by the moved write too, which carries the start count.
    fn fold_journal<C: Crypto, const ACCESS_LIST: bool>(
        &mut self,
        journal: &Chunks<Change>,
        crypto: &C,
    ) -> Result<(), Fatal> {
        let commit = self.commits.checked_add(1).ok_or(Fatal::Arithmetic)?;
        self.commits = commit;
        let index = self.access_index;
        // The account change records this commit makes start here.
        let fresh = self.account_changes.len();
        let mut cleared = false;
        // The keys are read in place, in the journal: copied out, an address or a slot key
        // costs a copy at every change.
        for change in journal.iter() {
            match change {
                Change::Account { address, entry, .. } => {
                    let entry = *entry;
                    if ACCESS_LIST {
                        self.record_account_change(address, entry, index, fresh)?;
                    }
                    let Some(entry) = self.accounts.value_mut(entry) else {
                        continue;
                    };
                    entry.tx_start = entry.current;
                    if !entry.written {
                        entry.written = true;
                        self.diff_accounts
                            .push_with(|| *address)
                            .ok_or(Fatal::Arithmetic)?;
                    }
                }
                // block.storage_writes.pop(address): every clear precedes the writes that
                // survive it.
                Change::Clear(entry) => {
                    if let Some(entry) = self.accounts.value_mut(*entry) {
                        entry.storage_order = 0;
                        entry.slots_head = 0;
                        entry.slots_tail = 0;
                    }
                    cleared = true;
                }
                Change::Slot {
                    key, entry, clears, ..
                } => {
                    let (entry, clears) = (*entry, *clears);
                    if ACCESS_LIST {
                        self.record_slot_change(key, entry, index, crypto)?;
                    }
                    self.record_slot_order(key, entry, clears, commit)?;
                    if let Some(entry) = self.slots.value_mut(entry) {
                        entry.committed = entry.current;
                    }
                }
                Change::WarmAccount(_)
                | Change::WarmSlot(_)
                | Change::Transient { .. }
                | Change::Code(_)
                | Change::Deletion => {}
            }
        }
        if cleared {
            for change in journal.iter() {
                if let Change::Clear(entry) = *change
                    && let Some(entry) = self.accounts.value_mut(entry)
                {
                    entry.tx_start_clears = entry.clears;
                }
            }
        }
        Ok(())
    }

    /// A slot write of the committing transaction, in `entry` of the slot table, made under its
    /// account's clear count `clears`: one a later clear dropped is not in the diff; otherwise
    /// its account joins `storage_changes` if not there, and the slot joins the account's slots
    /// if the block's dict does not hold it yet.
    ///
    /// Always in line: each of the commit walk's two instances calls it at every slot write,
    /// and out of line every slot write would pay the call and the registers it saves.
    #[inline(always)]
    fn record_slot_order(
        &mut self,
        key: &SlotKey,
        entry: u32,
        clears: u32,
        commit: u32,
    ) -> Result<(), Fatal> {
        // A slot's account may have no entry yet: writing storage reads no account here.
        let account = self.account_entry(&key.address);
        if clears != account.clears {
            return Ok(());
        }
        let (tx_start_clears, mut storage_order) = (account.tx_start_clears, account.storage_order);
        let (mut head, mut tail) = (account.slots_head, account.slots_tail);
        let account_at = self.account_at();
        let Some(slot) = self.slots.value_mut(entry) else {
            return Ok(());
        };
        // Before this commit the block's dict held the slot when its committed write was live
        // and the transaction cleared nothing; or this commit appended it already.
        let held = clears == tx_start_clears
            && slot.committed.written
            && slot.committed.clears == tx_start_clears;
        let diff_commit = slot.diff_commit;
        if storage_order == 0 {
            let at = self
                .diff_storage
                .push_with(|| key.address)
                .ok_or(Fatal::Arithmetic)?;
            storage_order = at.checked_add(1).ok_or(Fatal::Arithmetic)?;
        }
        if !held && diff_commit != commit {
            let at = self
                .diff_slots
                .push_with(|| (entry, 0))
                .ok_or(Fatal::Arithmetic)?;
            let link = at.checked_add(1).ok_or(Fatal::Arithmetic)?;
            match tail.checked_sub(1) {
                Some(last) => {
                    if let Some((_, next)) = self.diff_slots.get_mut(last) {
                        *next = link;
                    }
                }
                None => head = link,
            }
            tail = link;
            if let Some(slot) = self.slots.value_mut(entry) {
                slot.diff_commit = commit;
            }
        }
        if let Some(account) = self.accounts.value_mut(account_at) {
            account.storage_order = storage_order;
            account.slots_head = head;
            account.slots_tail = tail;
        }
        Ok(())
    }

    /// The account's balance, nonce and code against the index's start: a field that differs
    /// is set at this index (`add_*_change`, which for the nonce keeps the higher of two at
    /// one index), one that does not is cleared (`remove_*_change`). An absent account counts
    /// as `EMPTY_ACCOUNT`.
    ///
    /// The record reads the entry's state at the commit, not the change's, so an account whose
    /// latest record this commit already made (at `fresh` or past it) has nothing new to record:
    /// a transaction changes its sender's account more than once. A record from an earlier commit
    /// at the same index, as the system calls share theirs, is made again.
    fn record_account_change(
        &mut self,
        address: &Address,
        at: u32,
        index: u32,
        fresh: usize,
    ) -> Result<(), Fatal> {
        let Some(entry) = self.accounts.value_mut(at) else {
            return Ok(());
        };
        if entry.change as usize > fresh {
            return Ok(());
        }
        if entry.index_start_at != Some(index) {
            entry.index_start = entry.tx_start;
            entry.index_start_at = Some(index);
        }
        let before = entry.index_start.unwrap_or(EMPTY_ACCOUNT);
        let after = entry.current.unwrap_or(EMPTY_ACCOUNT);
        let latest = entry.change;
        let nonce = if before.nonce == after.nonce {
            None
        } else {
            // `U64(post_nonce)`.
            Some(after.nonce.to_u64().ok_or(Fatal::Arithmetic)?)
        };
        let fields = AccountChange {
            address: *address,
            entry: at,
            index,
            balance: (before.balance != after.balance).then_some(after.balance),
            nonce,
            code: (before.code_hash != after.code_hash).then_some(after.code_hash),
        };
        match latest
            .checked_sub(1)
            .and_then(|at| self.account_changes.get_mut(at))
        {
            Some(record) if record.index == index => {
                record.balance = fields.balance;
                record.code = fields.code;
                record.nonce = match (record.nonce, fields.nonce) {
                    (Some(kept), Some(new)) => Some(kept.max(new)),
                    (_, new) => new,
                };
            }
            _ if fields.is_empty() => {}
            _ => {
                let record = self.account_changes.push(fields).ok_or(Fatal::Arithmetic)?;
                if let Some(entry) = self.accounts.value_mut(at) {
                    entry.change = record + 1;
                }
            }
        }
        Ok(())
    }

    /// The slot's value against the index's start, if the transaction's write survived its
    /// account's storage clears: set at this index when it differs (`add_storage_write`),
    /// cleared when it does not (`remove_storage_write`).
    fn record_slot_change<C: Crypto>(
        &mut self,
        key: &SlotKey,
        at: u32,
        index: u32,
        crypto: &C,
    ) -> Result<(), Fatal> {
        let (clears, _) = self.clears(&key.address);
        let Some(entry) = self.slots.value_mut(at) else {
            return Ok(());
        };
        let current = entry.current;
        if !current.written || current.clears != clears {
            return Ok(());
        }
        let (start, latest) = if entry.index_start_at == Some(index) {
            (entry.index_start, entry.change)
        } else {
            let value = self.committed_storage(key, crypto)?;
            let Some(entry) = self.slots.value_mut(at) else {
                return Ok(());
            };
            entry.index_start = value;
            entry.index_start_at = Some(index);
            (value, entry.change)
        };
        let value = (start != current.value).then_some(current.value);
        match latest
            .checked_sub(1)
            .and_then(|at| self.slot_changes.get_mut(at))
        {
            Some(record) if record.index == index => record.value = value,
            _ if value.is_none() => {}
            _ => {
                let record = self
                    .slot_changes
                    .push(SlotChange {
                        key: *key,
                        index,
                        value,
                    })
                    .ok_or(Fatal::Arithmetic)?;
                if let Some(entry) = self.slots.value_mut(at) {
                    entry.change = record + 1;
                }
            }
        }
        Ok(())
    }

    /// `copy_tx_state`.
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint(self.journal.len())
    }

    /// `restore_tx_state`: undoes every change since `checkpoint`. Reads and `created_accounts`
    /// are kept.
    pub fn revert(&mut self, checkpoint: Checkpoint) {
        crypto::profile_scope!(State);
        while self.journal.len() > checkpoint.0 {
            let Some(change) = self.journal.pop() else {
                return;
            };
            match change {
                Change::Account {
                    entry, previous, ..
                } => {
                    if let Some(entry) = self.accounts.value_mut(entry) {
                        entry.current = previous;
                    }
                }
                Change::Clear(entry) => {
                    if let Some(entry) = self.accounts.value_mut(entry) {
                        entry.clears = entry.clears.saturating_sub(1);
                    }
                }
                Change::Slot {
                    entry, previous, ..
                } => {
                    if let Some(entry) = self.slots.value_mut(entry) {
                        entry.current = previous;
                    }
                }
                Change::WarmAccount(entry) => {
                    if let Some(entry) = self.accounts.value_mut(entry) {
                        entry.warm = 0;
                    }
                }
                Change::WarmSlot(entry) => {
                    if let Some(entry) = self.slots.value_mut(entry) {
                        entry.warm = 0;
                    }
                }
                Change::Transient { key, previous } => {
                    if let Some(value) = self
                        .transient
                        .as_mut()
                        .and_then(|transient| transient.get_mut(&key))
                    {
                        *value = previous;
                    }
                }
                Change::Code(hash) => {
                    if let Some(entry) = self.codes.get_mut(&hash) {
                        entry.live = false;
                        // Deployments are undone newest first, so this one ends the buffer.
                        self.code_bytes.truncate(entry.start);
                    }
                }
                Change::Deletion => {
                    self.deletions.pop();
                }
            }
        }
    }

    fn record(&mut self, make: impl FnOnce() -> Change) {
        record_in(&mut self.journal, make);
    }

    fn account_entry(&mut self, address: &Address) -> &mut AccountEntry {
        entry_in(
            &mut self.accounts,
            &mut self.account_hint,
            &mut self.touched_accounts,
            address,
        )
    }

    /// The entry the last account lookup found or placed its key in: `entry_in` leaves it in
    /// the hint, `usize::MAX` for a key the table could not take.
    fn account_at(&self) -> u32 {
        hinted_entry(self.account_hint)
    }

    /// Out of line: inlined into [`Self::slot`], its only caller, it makes `slot` too large to
    /// inline into the access-list and storage paths, which then call the account lookup out of
    /// line, a call at every access-list slot.
    #[inline(never)]
    fn slot_entry(&mut self, key: &SlotKey) -> &mut SlotEntry {
        let (entry, inserted) =
            self.slots
                .get_or_insert_with_hint(&mut self.slot_hint, *key, SlotEntry::default);
        if inserted {
            let _ = self.touched_slots.push_with(|| *key);
        }
        entry
    }

    /// Looks up the slot of `address` at `key`, adding its entry, for the accesses of one SLOAD
    /// or SSTORE that follow (the `*_at` methods), so that only this lookup probes the slot and
    /// account tables. Reads no state.
    pub fn slot(&mut self, address: &Address, key: &B256) -> SlotRef {
        crypto::profile_scope!(State);
        let tx = self.tx;
        // Leaves the account in the hint: a run of accesses to one account's storage then finds
        // it there instead of probing at every access.
        let account = self
            .accounts
            .get_with_hint(&mut self.account_hint, address)
            .map_or((0, 0, false), |entry| {
                (entry.clears, entry.tx_start_clears, entry.created == tx)
            });
        self.slot_of(address, key, account)
    }

    /// [`Self::slot`] that leaves the account hint as it was, for the access list's slots:
    /// the transaction's preparation, which warms them, inlines it, and the hint's write there
    /// grows a frame that every transaction pays for and that moves every frame below it.
    fn slot_keeping_hint(&mut self, address: &Address, key: &B256) -> SlotRef {
        let tx = self.tx;
        let account = self
            .accounts
            .get_hinted(self.account_hint, address)
            .map_or((0, 0, false), |entry| {
                (entry.clears, entry.tx_start_clears, entry.created == tx)
            });
        self.slot_of(address, key, account)
    }

    /// The slot of `address` at `key` whose account's clear counts and creation in the running
    /// transaction are `account`, its entry added.
    fn slot_of(
        &mut self,
        address: &Address,
        key: &B256,
        (clears, tx_start_clears, created): (u32, u32, bool),
    ) -> SlotRef {
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        self.slot_entry(&key);
        SlotRef {
            key,
            // `slot_entry` leaves in the hint the entry it found or placed the key in.
            entry: u32::try_from(self.slot_hint).unwrap_or(u32::MAX),
            clears,
            tx_start_clears,
            created,
        }
    }

    /// The entry of a slot [`Self::slot`] looked up, without a probe.
    fn slot_at(&mut self, slot: &SlotRef) -> &mut SlotEntry {
        self.slots.value_or(slot.entry, SlotEntry::default)
    }

    /// The account's entry, read. The entry is looked up once and the source and the count are
    /// reached through their own fields, so a read probes the table at most once. An entry
    /// flagged read was loaded when it was flagged, so only a first read goes to the source, if
    /// the entry was not loaded, and then to the count of items of the block access list. The
    /// source is read before the count, so a read that fails fails as the spec's does.
    fn loaded_entry<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<&mut AccountEntry, Fatal> {
        Ok(self.loaded_entry_journaled(address, crypto)?.0)
    }

    /// [`Self::loaded_entry`], with its place in the table ([`Self::account_at`]) and the
    /// journal, which a caller can then write together.
    fn loaded_entry_journaled<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<(&mut AccountEntry, u32, &mut Chunks<Change>), Fatal> {
        let entry = entry_in(
            &mut self.accounts,
            &mut self.account_hint,
            &mut self.touched_accounts,
            address,
        );
        let at = hinted_entry(self.account_hint);
        if !entry.read {
            if !entry.loaded {
                let value = self.source.account(address, crypto)?;
                entry.loaded = true;
                entry.tx_start = value;
                entry.current = value;
            }
            count_item(&mut self.items, self.item_limit)?;
            entry.read = true;
        }
        Ok((entry, at, &mut self.journal))
    }

    /// `get_account_optional`.
    pub fn account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, Fatal> {
        crypto::profile_scope!(State);
        self.current(address, crypto)
    }

    /// `get_account_optional` that adds no entry and counts no item: the overlay's account if
    /// it holds one, else the source's, uncached. For BPO2's reads before a charge their frame
    /// cannot pay, which fails and must leave nothing behind (BPO2 keeps no access list).
    pub fn account_uncached<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, Fatal> {
        crypto::profile_scope!(State);
        if let Some(entry) = self
            .accounts
            .get_hinted(self.account_hint, address)
            .filter(|entry| entry.loaded)
        {
            return Ok(entry.current);
        }
        Ok(self.source.account_uncached(address, crypto)?)
    }

    /// As [`Self::account_warm`], for the account.
    fn current<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, Fatal> {
        Ok(self.loaded_entry(address, crypto)?.current)
    }

    /// `get_pre_state_account_optional`: the account as the transaction found it.
    pub fn pre_transaction_account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, Fatal> {
        crypto::profile_scope!(State);
        Ok(self.loaded_entry(address, crypto)?.tx_start)
    }

    /// `is_account_alive`: present and not `EMPTY_ACCOUNT`.
    pub fn is_alive<C: Crypto>(&mut self, address: &Address, crypto: &C) -> Result<bool, Fatal> {
        crypto::profile_scope!(State);
        Ok(self
            .current(address, crypto)?
            .is_some_and(|account| account != *self.empty_account))
    }

    fn set_account(&mut self, address: &Address, account: Option<Account>) {
        let entry = entry_in(
            &mut self.accounts,
            &mut self.account_hint,
            &mut self.touched_accounts,
            address,
        );
        let at = hinted_entry(self.account_hint);
        // Journaled before it moves, its previous value read in place: copied out first, it
        // costs a copy more.
        record_in(&mut self.journal, || Change::Account {
            address: *address,
            entry: at,
            previous: entry.current,
        });
        entry.current = account;
    }

    /// `modify_state`: `change` applied to the account (`EMPTY_ACCOUNT` when absent), which is
    /// then destroyed, storage and all, if it is left empty (EIP-161). `change` returns
    /// `None` where the spec's arithmetic raises.
    pub fn modify<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
        change: impl FnOnce(&mut Account) -> Option<()>,
    ) -> Result<(), Fatal> {
        let empty = self.empty_account;
        // Changed in place, after its previous value is journaled (`set_account`'s record):
        // changed in a copy, it costs two copies more. A change that fails leaves the account
        // changed, which nothing reads: the failure is `Fatal`, which fails the block.
        let (entry, at, journal) = self.loaded_entry_journaled(address, crypto)?;
        record_in(journal, || Change::Account {
            address: *address,
            entry: at,
            previous: entry.current,
        });
        let account = entry.current.get_or_insert(*empty);
        change(account).ok_or(Fatal::Arithmetic)?;
        if *account == *empty {
            self.destroy_storage(address);
            self.set_account(address, None);
        }
        Ok(())
    }

    /// `move_ether`: callers have checked the sender's balance, which the spec asserts.
    pub fn move_ether<C: Crypto>(
        &mut self,
        from: &Address,
        to: &Address,
        amount: U256,
        crypto: &C,
    ) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        self.modify(from, crypto, |sender| {
            sender.balance = sender.balance.checked_sub(amount)?;
            Some(())
        })?;
        self.create_ether(to, amount, crypto)
    }

    /// `create_ether`.
    pub fn create_ether<C: Crypto>(
        &mut self,
        address: &Address,
        amount: U256,
        crypto: &C,
    ) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        self.modify(address, crypto, |account| {
            account.balance = account.balance.checked_add(amount)?;
            Some(())
        })
    }

    /// `set_account_balance`.
    pub fn set_balance<C: Crypto>(
        &mut self,
        address: &Address,
        amount: U256,
        crypto: &C,
    ) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        self.modify(address, crypto, |account| {
            account.balance = amount;
            Some(())
        })
    }

    /// `increment_nonce`.
    pub fn increment_nonce<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        self.modify(address, crypto, |account| {
            account.nonce = account.nonce.checked_add(U256::ONE)?;
            Some(())
        })
    }

    /// `set_code`: the code is kept under its hash for `get_code`, and the account points at it.
    pub fn set_code<C: Crypto>(
        &mut self,
        address: &Address,
        code: &[u8],
        crypto: &C,
    ) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        let code_hash = crypto.keccak256(code);
        if code_hash != KECCAK_EMPTY && !self.codes.get(&code_hash).is_some_and(|entry| entry.live)
        {
            let entry = CodeEntry {
                start: self.code_bytes.len(),
                len: code.len(),
                live: true,
            };
            self.code_bytes.extend_from_slice(code);
            self.codes.insert(code_hash, entry);
            self.record(|| Change::Code(code_hash));
        }
        self.modify(address, crypto, |account| {
            account.code_hash = code_hash;
            Some(())
        })
    }

    /// `get_code`: a deployment of this transaction or block, then the source. The empty
    /// code's check is in line in the caller: a call to a precompile or an account without code
    /// asks for it, and out of line it would pay the whole function's register saves.
    #[inline(always)]
    pub fn code(&mut self, code_hash: &B256) -> Result<&[u8], StateError> {
        if self.is_empty_code(code_hash) {
            return Ok(&[]);
        }
        self.nonempty_code(code_hash)
    }

    #[inline(never)]
    fn nonempty_code(&mut self, code_hash: &B256) -> Result<&[u8], StateError> {
        crypto::profile_scope!(State);
        // Only a block that deployed code has any here: most reads skip the table's probe.
        if !self.codes.is_empty()
            && let Some(entry) = self.codes.get(code_hash).filter(|entry| entry.live)
        {
            return Ok(self
                .code_bytes
                .get(entry.start..entry.start.saturating_add(entry.len))
                .unwrap_or_default());
        }
        self.source.code(code_hash)
    }

    /// `destroy_storage`: every slot of `address` reads as zero until written again.
    pub fn destroy_storage(&mut self, address: &Address) {
        crypto::profile_scope!(State);
        let entry = self.account_entry(address);
        entry.clears = entry.clears.saturating_add(1);
        let at = self.account_at();
        self.record(|| Change::Clear(at));
    }

    /// `mark_account_created`.
    pub fn mark_created(&mut self, address: &Address) {
        crypto::profile_scope!(State);
        let tx = self.tx;
        self.account_entry(address).created = tx;
    }

    /// Whether `address` is in `created_accounts`.
    pub fn is_created(&self, address: &Address) -> bool {
        crypto::profile_scope!(State);
        self.accounts
            .get(address)
            .is_some_and(|entry| entry.created == self.tx)
    }

    /// Adds `address` to `accounts_to_delete`; a revert past this point takes it out again.
    pub fn schedule_deletion(&mut self, address: &Address) {
        crypto::profile_scope!(State);
        // u32::MAX self-destructs in one transaction would take far more gas than a block
        // holds.
        if self.deletions.push(*address).is_some() {
            self.record(|| Change::Deletion);
        }
    }

    /// `process_transaction`'s last step before the commit: each account in
    /// `accounts_to_delete` loses its storage, nonce and code and keeps its balance
    /// (`clear_account_preserving_balance`, EIP-6780 and EIP-8246), and is deleted if that
    /// leaves it empty. An account scheduled twice is cleared twice, to the same result.
    pub fn delete_scheduled<C: Crypto>(&mut self, crypto: &C) -> Result<(), Fatal> {
        crypto::profile_scope!(State);
        let mut index = 0;
        while let Some(address) = self.deletions.get(index).copied() {
            self.destroy_storage(&address);
            self.modify(&address, crypto, |account| {
                account.nonce = U256::ZERO;
                account.code_hash = KECCAK_EMPTY;
                Some(())
            })?;
            index += 1;
        }
        Ok(())
    }

    /// BPO2's `destroy_account` of each account in `accounts_to_delete` (before EIP-8246): its
    /// storage and the account itself are gone, a balance it received after its SELFDESTRUCT
    /// burned with it.
    pub fn destroy_scheduled(&mut self) {
        crypto::profile_scope!(State);
        let mut index = 0;
        while let Some(address) = self.deletions.get(index).copied() {
            self.destroy_storage(&address);
            self.set_account(&address, None);
            index += 1;
        }
    }

    fn clears(&self, address: &Address) -> (u32, u32) {
        self.accounts
            .get_hinted(self.account_hint, address)
            .map_or((0, 0), |entry| (entry.clears, entry.tx_start_clears))
    }

    /// The source's value of a slot [`Self::slot`] looked up whose entry holds none yet, kept
    /// in its entry. Out of line: the source is read once a slot, so the reads its entry answers
    /// save no registers for it.
    #[inline(never)]
    fn read_source<C: Crypto>(&mut self, slot: &SlotRef, crypto: &C) -> Result<U256, StateError> {
        let value = self
            .source
            .storage(&slot.key.address, &slot.key.key, crypto)?;
        self.slot_at(slot).source = Some(value);
        Ok(value)
    }

    /// `get_storage`.
    pub fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        crypto: &C,
    ) -> Result<U256, Fatal> {
        let slot = self.slot(address, key);
        self.storage_at(&slot, crypto)
    }

    /// `get_storage` of a slot [`Self::slot`] looked up: its last write while it is live, zero
    /// under a later storage clear, else the source's. The slot is counted as an item of the
    /// block access list the first time, after the source is read.
    pub fn storage_at<C: Crypto>(&mut self, slot: &SlotRef, crypto: &C) -> Result<U256, Fatal> {
        crypto::profile_scope!(State);
        let entry = self.slot_at(slot);
        let first_read = !entry.read;
        entry.read = true;
        let (current, source) = (entry.current, entry.source);
        let value = if current.written && current.clears == slot.clears {
            current.value
        } else if slot.clears > 0 {
            U256::ZERO
        } else if let Some(value) = source {
            value
        } else {
            self.read_source(slot, crypto)?
        };
        if first_read {
            count_item(&mut self.items, self.item_limit)?;
        }
        Ok(value)
    }

    /// `get_storage_original`: the slot as the transaction found it, zero in an account it
    /// created.
    pub fn storage_original<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        crypto: &C,
    ) -> Result<U256, StateError> {
        crypto::profile_scope!(State);
        if self
            .accounts
            .get_hinted(self.account_hint, address)
            .is_some_and(|entry| entry.created == self.tx)
        {
            return Ok(U256::ZERO);
        }
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        self.committed_storage(&key, crypto)
    }

    /// `get_storage_original` of a slot [`Self::slot`] looked up.
    pub fn storage_original_at<C: Crypto>(
        &mut self,
        slot: &SlotRef,
        crypto: &C,
    ) -> Result<U256, StateError> {
        crypto::profile_scope!(State);
        if slot.created {
            return Ok(U256::ZERO);
        }
        self.committed_at(slot, crypto)
    }

    /// The slot as the transaction found it, its account's committed clears included
    /// (`block_access_lists.py:_get_pre_tx_storage`). Out of line: inlined, the lookup's
    /// registers grow the frame of `commit_transaction`, which every transaction pays.
    #[inline(never)]
    fn committed_storage<C: Crypto>(
        &mut self,
        key: &SlotKey,
        crypto: &C,
    ) -> Result<U256, StateError> {
        let slot = self.slot(&key.address, &key.key);
        self.committed_at(&slot, crypto)
    }

    /// [`Self::committed_storage`] of a slot [`Self::slot`] looked up.
    fn committed_at<C: Crypto>(&mut self, slot: &SlotRef, crypto: &C) -> Result<U256, StateError> {
        let entry = self.slot_at(slot);
        let (committed, source) = (entry.committed, entry.source);
        if committed.written && committed.clears == slot.tx_start_clears {
            return Ok(committed.value);
        }
        if slot.tx_start_clears > 0 {
            return Ok(U256::ZERO);
        }
        match source {
            Some(value) => Ok(value),
            None => self.read_source(slot, crypto),
        }
    }

    /// `set_storage`.
    pub fn set_storage(&mut self, address: &Address, key: &B256, value: U256) {
        let slot = self.slot(address, key);
        self.set_storage_at(&slot, value);
    }

    /// `set_storage` of a slot [`Self::slot`] looked up.
    pub fn set_storage_at(&mut self, slot: &SlotRef, value: U256) {
        crypto::profile_scope!(State);
        // As in `set_account`: journaled before it moves, read in place.
        let entry = self.slots.value_or(slot.entry, SlotEntry::default);
        record_in(&mut self.journal, || Change::Slot {
            key: slot.key,
            entry: slot.entry,
            previous: entry.current,
            clears: slot.clears,
        });
        entry.current = Write {
            value,
            clears: slot.clears,
            written: true,
        };
    }

    /// `get_transient_storage`.
    pub fn transient(&self, address: &Address, key: &B256) -> U256 {
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        self.transient
            .as_ref()
            .and_then(|transient| transient.get(&key))
            .copied()
            .unwrap_or(U256::ZERO)
    }

    /// `set_transient_storage`.
    pub fn set_transient(&mut self, address: &Address, key: &B256, value: U256) {
        crypto::profile_scope!(State);
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        let transient = self
            .transient
            .get_or_insert_with(|| HashTable::fixed(TRANSIENT_KEYS));
        // One probe: a key not stored yet reads as zero, which is what the journal restores.
        let (slot, _) = transient.get_or_insert_with(key, || U256::ZERO);
        let previous = core::mem::replace(slot, value);
        self.record(|| Change::Transient { key, previous });
    }

    pub fn is_account_warm(&self, address: &Address) -> bool {
        crypto::profile_scope!(State);
        self.account_warm(address)
    }

    /// The warm check without the State profile scope, for the methods here that already
    /// hold it: a scope entered inside its own tag marks nothing but still pays its
    /// bookkeeping, which would count as the overlay's cost.
    fn account_warm(&self, address: &Address) -> bool {
        self.accounts
            .get(address)
            .is_some_and(|entry| entry.warm == self.tx)
    }

    /// Adds `address` to the accessed addresses; whether it was cold. No state is read. One
    /// lookup: an address absent from the table is cold, and warming adds its entry anyway.
    /// Out of line: inlined into the transaction's preparation, it grows that frame, which
    /// moves every frame the transaction runs below it and with them the cost of their copies.
    #[inline(never)]
    pub fn warm_account(&mut self, address: &Address) -> bool {
        crypto::profile_scope!(State);
        let tx = self.tx;
        let entry = self.account_entry(address);
        if entry.warm == tx {
            return false;
        }
        entry.warm = tx;
        let at = self.account_at();
        self.record(|| Change::WarmAccount(at));
        true
    }

    pub fn is_slot_warm(&self, address: &Address, key: &B256) -> bool {
        crypto::profile_scope!(State);
        self.slot_warm(address, key)
    }

    /// As [`Self::account_warm`], for a slot.
    fn slot_warm(&self, address: &Address, key: &B256) -> bool {
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        self.slots
            .get_hinted(self.slot_hint, &key)
            .is_some_and(|entry| entry.warm == self.tx)
    }

    /// The value an SLOAD of a slot [`Self::slot`] looked up reads when it needs nothing more: its
    /// entry is warm in the running transaction and was read before, and its value needs no read
    /// of the source. Then [`Self::warm_slot_at`] would not run and [`Self::storage_at`] would
    /// count no item and give this value, so the access changes nothing more. `None` otherwise,
    /// for that whole path.
    pub fn warm_storage_at(&self, slot: &SlotRef) -> Option<U256> {
        let (_, entry) = self.slots.entry(slot.entry)?;
        if entry.warm != self.tx || !entry.read {
            return None;
        }
        let current = entry.current;
        if current.written && current.clears == slot.clears {
            Some(current.value)
        } else if slot.clears > 0 {
            Some(U256::ZERO)
        } else {
            entry.source
        }
    }

    /// [`Self::is_slot_warm`] of a slot [`Self::slot`] looked up.
    pub fn is_slot_warm_at(&self, slot: &SlotRef) -> bool {
        crypto::profile_scope!(State);
        self.slots
            .entry(slot.entry)
            .is_some_and(|(_, entry)| entry.warm == self.tx)
    }

    /// Adds the slot to the accessed storage keys; whether it was cold. No state is read.
    pub fn warm_slot(&mut self, address: &Address, key: &B256) -> bool {
        let slot = self.slot_keeping_hint(address, key);
        self.warm_slot_at(&slot)
    }

    /// [`Self::warm_slot`] of a slot [`Self::slot`] looked up.
    pub fn warm_slot_at(&mut self, slot: &SlotRef) -> bool {
        crypto::profile_scope!(State);
        let tx = self.tx;
        let entry = self.slot_at(slot);
        if entry.warm == tx {
            return false;
        }
        entry.warm = tx;
        self.record(|| Change::WarmSlot(slot.entry));
        true
    }

    /// The overlay's slot entries, read or not: what an access whose charge fails must not
    /// add to.
    #[cfg(test)]
    pub(crate) fn slot_entries(&self) -> usize {
        self.slots.len()
    }

    /// The overlay's value of every address it read, in first-touch order: `None` for an
    /// account it never read, `Some(None)` for one that is absent now.
    pub fn accounts(&self) -> impl Iterator<Item = (Address, Option<Option<Account>>)> + '_ {
        self.touched_accounts.iter().map(|address| {
            let value = self
                .accounts
                .get(address)
                .filter(|entry| entry.loaded)
                .map(|entry| entry.current);
            (*address, value)
        })
    }

    /// Whether the source's slots of `address` are hidden by a storage clear.
    pub fn storage_cleared(&self, address: &Address) -> bool {
        self.clears(address).0 > 0
    }

    /// Every live slot write, in first-touch order.
    pub fn storage_writes(&self) -> impl Iterator<Item = (SlotKey, U256)> + '_ {
        self.touched_slots.iter().filter_map(|key| {
            let current = self.slots.get(key)?.current;
            (current.written && current.clears == self.clears(&key.address).0)
                .then_some((*key, current.value))
        })
    }

    /// The block diff as the commits so far left it (`extract_block_diff`).
    pub fn diff(&self) -> Diff<'_> {
        Diff {
            accounts: &self.accounts,
            slots: &self.slots,
            touched_accounts: &self.touched_accounts,
            diff_accounts: &self.diff_accounts,
            diff_storage: &self.diff_storage,
            diff_slots: &self.diff_slots,
        }
    }

    /// The bytes of a code this overlay deployed, or the empty code's.
    fn deployed_code(&self, code_hash: &B256) -> Option<&[u8]> {
        if *code_hash == KECCAK_EMPTY {
            return Some(&[]);
        }
        let entry = self.codes.get(code_hash).filter(|entry| entry.live)?;
        self.code_bytes
            .get(entry.start..entry.start.checked_add(entry.len)?)
    }

    /// `build_block_access_list` and `rlp.encode`: the block access list of what the block
    /// committed, sorted (`_build_from_builder`), into `out` (cleared first), and its item count
    /// for `validate_block_access_list_gas_limit`. Accounts read and slots read or changed are
    /// its accounts; a slot changed at any index is left out of its account's reads.
    pub fn block_access_list(&self, out: &mut Vec<u8>) -> Result<usize, Fatal> {
        crypto::profile_scope!(Bal);
        let lists = self.ranked_lists().unwrap_or_else(|| self.sorted_lists());
        bal::encode_counted(
            &lists.sorted(),
            &lists.counts,
            |hash| self.deployed_code(hash),
            out,
        )
        .ok_or(Fatal::State(StateError::MissingCode))
    }

    /// The lists in order without sorting their elements (`bal_order`): the addresses ranked
    /// once, the other lists grouped by their address's rank, then ordered by slot within it.
    /// `None` only for more addresses than ids, past `u32::MAX - 1`.
    ///
    /// The orders rest on how the records are kept: a slot or account entry is added exactly
    /// when it is first touched, so the entries flagged read are the touched ones flagged read;
    /// and the change records are pushed at nondecreasing block access indices, one per slot or
    /// account and index ([`Self::record_slot_change`], [`Self::record_account_change`]), so a
    /// stable grouping keeps each address's and each slot's records in index order. Out of
    /// line: it runs only under the block access list's forks, and inlined it would change the
    /// frame of a function every block runs.
    #[inline(never)]
    fn ranked_lists(&self) -> Option<bal::Lists> {
        let mut ids = AddressIds::new(&self.accounts);
        for (entry, (_, account)) in self.accounts.iter().enumerate() {
            if account.read {
                ids.mark(entry)?;
            }
        }
        let mut read_ranks = Vec::with_capacity(self.slots.len());
        let mut read_keys = Vec::with_capacity(self.slots.len());
        let mut read_entries = Vec::with_capacity(self.slots.len());
        for (entry, (key, slot)) in self.slots.iter().enumerate() {
            if slot.read {
                read_ranks.push(ids.id(&key.address)?);
                read_keys.push(bal_order::slot_words(&key.key));
                read_entries.push(entry);
            }
        }
        let mut change_ranks = Vec::with_capacity(self.slot_changes.len());
        let mut change_keys = Vec::with_capacity(self.slot_changes.len());
        let mut change_records = Vec::with_capacity(self.slot_changes.len());
        for (record, change) in self.slot_changes.iter().enumerate() {
            if change.value.is_some() {
                change_ranks.push(ids.id(&change.key.address)?);
                change_keys.push(bal_order::slot_words(&change.key.key));
                change_records.push(record);
            }
        }
        let mut account_ranks = Vec::with_capacity(self.account_changes.len());
        let mut account_records = Vec::with_capacity(self.account_changes.len());
        for (record, change) in self.account_changes.iter().enumerate() {
            if !change.is_empty() {
                // The record's account is in the table at its entry, which is its id: no
                // lookup of the address.
                account_ranks.push(ids.id_of_entry(change.entry)?);
                account_records.push(record);
            }
        }
        let mut scratch = Vec::new();
        let (addresses, ranks) = ids.ranks(&mut scratch)?;
        for id in read_ranks
            .iter_mut()
            .chain(change_ranks.iter_mut())
            .chain(account_ranks.iter_mut())
        {
            *id = *ranks.get(*id)?;
        }
        let groups = addresses.len();
        let (mut read_order, read_starts) = bal_order::group_by_rank(&read_ranks, groups)?;
        let (mut change_order, change_starts) = bal_order::group_by_rank(&change_ranks, groups)?;
        let (account_order, account_starts) = bal_order::group_by_rank(&account_ranks, groups)?;
        let mut reads = Vec::with_capacity(read_order.len());
        let mut slot_changes = Vec::with_capacity(change_order.len());
        let mut counts = Vec::with_capacity(groups);
        let size = |starts: &[usize], rank: usize| {
            starts
                .get(rank.checked_add(1)?)?
                .checked_sub(*starts.get(rank)?)
        };
        for rank in 0..groups {
            let accounts = size(&account_starts, rank)?;
            if size(&change_starts, rank)? == 0 && size(&read_starts, rank)? == 0 {
                counts.push([0, 0, accounts]);
                continue;
            }
            let changed = bal_order::group_mut(&mut change_order, &change_starts, rank)?;
            bal_order::sort_indices(&change_keys, changed, &mut scratch)?;
            let group_reads = bal_order::group_mut(&mut read_order, &read_starts, rank)?;
            bal_order::sort_indices(&read_keys, group_reads, &mut scratch)?;
            let reads_before = reads.len();
            let mut from = 0;
            for read in group_reads.iter() {
                if changed.is_empty()
                    || !bal_order::merge_contains(
                        &change_keys,
                        changed,
                        &mut from,
                        read_keys.get(*read)?,
                    )
                {
                    let entry = u32::try_from(*read_entries.get(*read)?).ok()?;
                    reads.push(*self.slots.entry(entry)?.0);
                }
            }
            for change in changed.iter() {
                let record = u32::try_from(*change_records.get(*change)?).ok()?;
                let record = self.slot_changes.get(record)?;
                slot_changes.push((record.key, record.index, record.value?));
            }
            counts.push([changed.len(), reads.len() - reads_before, accounts]);
        }
        let mut account_changes = Vec::with_capacity(account_order.len());
        for position in &account_order {
            let record = u32::try_from(*account_records.get(*position)?).ok()?;
            account_changes.push(*self.account_changes.get(record)?);
        }
        Some(bal::Lists {
            addresses,
            slot_changes,
            reads,
            account_changes,
            counts,
        })
    }

    /// The lists by sorting their elements: the order [`Self::ranked_lists`] must give, and
    /// what stands in for it where it cannot.
    #[inline(never)]
    fn sorted_lists(&self) -> bal::Lists {
        // Each list is counted before it is collected, so it is allocated once at its size.
        let read_slots = || {
            self.touched_slots
                .iter()
                .filter(|key| self.slots.get(key).is_some_and(|entry| entry.read))
        };
        let mut reads: Vec<SlotKey> = Vec::with_capacity(read_slots().count());
        reads.extend(read_slots());
        let changed_slots = || {
            self.slot_changes
                .iter()
                .filter_map(|change| Some((change.key, change.index, change.value?)))
        };
        let mut slot_changes: Vec<(SlotKey, u32, U256)> =
            Vec::with_capacity(changed_slots().count());
        slot_changes.extend(changed_slots());
        let changed_accounts = || {
            self.account_changes
                .iter()
                .filter(|change| !change.is_empty())
        };
        let mut account_changes: Vec<AccountChange> =
            Vec::with_capacity(changed_accounts().count());
        account_changes.extend(changed_accounts().copied());
        let read_accounts = || {
            self.touched_accounts
                .iter()
                .filter(|address| self.accounts.get(address).is_some_and(|entry| entry.read))
        };
        let mut addresses: Vec<Address> = Vec::with_capacity(
            read_accounts().count() + reads.len() + slot_changes.len() + account_changes.len(),
        );
        addresses.extend(read_accounts());
        addresses.extend(reads.iter().map(|key| key.address));
        addresses.extend(slot_changes.iter().map(|(key, ..)| key.address));
        addresses.extend(account_changes.iter().map(|change| change.address));
        addresses.sort_unstable();
        addresses.dedup();
        slot_changes.sort_unstable_by_key(|(key, index, _)| (*key, *index));
        reads.sort_unstable();
        reads.retain(|key| {
            slot_changes
                .binary_search_by(|(changed, ..)| changed.cmp(key))
                .is_err()
        });
        account_changes.sort_unstable_by_key(|change| (change.address, change.index));
        bal::Lists {
            addresses,
            slot_changes,
            reads,
            account_changes,
            counts: Vec::new(),
        }
    }
}

/// The entry of `address`, an untouched one inserted and listed as touched if it has none.
fn entry_in<'t>(
    accounts: &'t mut Accounts,
    hint: &mut usize,
    touched: &mut Chunks<Address>,
    address: &Address,
) -> &'t mut AccountEntry {
    let (entry, inserted) = accounts.get_or_insert_with_hint(hint, *address, || UNTOUCHED_ACCOUNT);
    if inserted {
        touch(touched, address);
    }
    entry
}

/// The entry a table lookup with `hint` found or placed its key in, `u32::MAX` for a key the
/// table could not take.
fn hinted_entry(hint: usize) -> u32 {
    u32::try_from(hint).unwrap_or(u32::MAX)
}

/// Journals the change `make` returns, built in its journal entry: a [`Change`] built first is
/// copied there whole, all 128 bytes of it, even for a record that holds one 4-byte index.
fn record_in(journal: &mut Chunks<Change>, make: impl FnOnce() -> Change) {
    // u32::MAX journaled changes in one transaction would take far more gas than a block holds;
    // dropping one past that could only fail to undo it.
    let _ = journal.push_with(make);
}

/// Out of line, so that finding an entry saves no registers for the list's growth.
#[cold]
#[inline(never)]
fn touch(touched: &mut Chunks<Address>, address: &Address) {
    let _ = touched.push_with(|| *address);
}

/// Counts an account or a slot read for the first time in the block.
fn count_item(items: &mut usize, limit: usize) -> Result<(), Fatal> {
    *items = items.saturating_add(1);
    if *items > limit {
        return Err(Fatal::AccessListItems);
    }
    Ok(())
}

impl<'a> State<'a, trie::WitnessState<'a>> {
    /// `pre_state.compute_state_root(extract_block_diff(block_state))`, once the block's last
    /// commit is in.
    pub fn post_state_root<C: Crypto>(&mut self, crypto: &C) -> Result<B256, StateError> {
        let diff = Diff {
            accounts: &self.accounts,
            slots: &self.slots,
            touched_accounts: &self.touched_accounts,
            diff_accounts: &self.diff_accounts,
            diff_storage: &self.diff_storage,
            diff_slots: &self.diff_slots,
        };
        self.source.post_state_root(&diff, crypto)
    }
}

/// The block diff (`BlockDiff`) of the committed transactions: each account's and slot's value
/// as the last commit left it, in the order [`State::commit_transaction`] recorded.
pub struct Diff<'s> {
    accounts: &'s Accounts,
    slots: &'s Slots,
    touched_accounts: &'s Chunks<Address>,
    diff_accounts: &'s Chunks<Address>,
    diff_storage: &'s Chunks<Address>,
    diff_slots: &'s Chunks<(u32, u32)>,
}

impl trie::BlockDiff for Diff<'_> {
    fn accounts(&self) -> impl Iterator<Item = (Address, Option<Account>)> {
        self.diff_accounts
            .iter()
            .filter_map(|address| Some((*address, self.accounts.get(address)?.tx_start)))
    }

    fn storage_addresses(&self) -> impl Iterator<Item = Address> {
        (1u32..)
            .zip(self.diff_storage.iter())
            .filter(|(order, address)| {
                self.accounts
                    .get(address)
                    .is_some_and(|entry| entry.storage_order == *order)
            })
            .map(|(_, address)| *address)
    }

    fn slots(&self, address: &Address) -> impl Iterator<Item = (B256, U256)> {
        self.slot_changes(address)
            .map(|(slot, value, _)| (slot, value))
    }

    /// A slot whose source value was read and differs from its final one surely changed.
    fn slot_changes(&self, address: &Address) -> impl Iterator<Item = (B256, U256, bool)> {
        let mut next = self
            .accounts
            .get(address)
            .map_or(0, |entry| entry.slots_head);
        core::iter::from_fn(move || {
            let (entry, following) = self.diff_slots.get(next.checked_sub(1)?)?;
            next = *following;
            let (key, entry) = self.slots.entry(*entry)?;
            let value = entry.committed.value;
            Some((
                key.key,
                value,
                entry.source.is_none_or(|source| source == value),
            ))
        })
    }

    fn cleared(&self) -> impl Iterator<Item = Address> {
        self.touched_accounts
            .iter()
            .filter(|address| self.is_cleared(address))
            .copied()
    }

    fn is_cleared(&self, address: &Address) -> bool {
        self.accounts
            .get(address)
            .is_some_and(|entry| entry.tx_start_clears > 0)
    }

    fn has_account_change(&self, address: &Address) -> bool {
        self.accounts
            .get(address)
            .is_some_and(|entry| entry.written)
    }

    fn has_storage_changes(&self, address: &Address) -> bool {
        self.accounts
            .get(address)
            .is_some_and(|entry| entry.storage_order != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use crypto::HostCrypto;

    /// A source over maps, counting the reads that reach it.
    #[derive(Default)]
    struct MapSource {
        accounts: BTreeMap<Address, Account>,
        storage: BTreeMap<SlotKey, U256>,
        codes: BTreeMap<B256, &'static [u8]>,
        reads: usize,
    }

    impl StateSource<'static> for MapSource {
        fn account<C: Crypto>(
            &mut self,
            address: &Address,
            _: &C,
        ) -> Result<Option<Account>, StateError> {
            self.reads += 1;
            Ok(self.accounts.get(address).copied())
        }

        fn storage<C: Crypto>(
            &mut self,
            address: &Address,
            key: &B256,
            _: &C,
        ) -> Result<U256, StateError> {
            self.reads += 1;
            let key = SlotKey {
                address: *address,
                key: *key,
            };
            Ok(self.storage.get(&key).copied().unwrap_or(U256::ZERO))
        }

        fn code(&mut self, code_hash: &B256) -> Result<&'static [u8], StateError> {
            self.codes
                .get(code_hash)
                .copied()
                .ok_or(StateError::MissingCode)
        }
    }

    const A: Address = Address([0xaa; 20]);
    const B: Address = Address([0xbb; 20]);

    fn key(value: u8) -> B256 {
        B256([value; 32])
    }

    fn u(value: u64) -> U256 {
        U256::from_u64(value)
    }

    fn funded(balance: u64) -> Account {
        Account {
            nonce: U256::ONE,
            balance: u(balance),
            code_hash: KECCAK_EMPTY,
        }
    }

    fn state() -> State<'static, MapSource> {
        let mut source = MapSource::default();
        source.accounts.insert(A, funded(100));
        source.storage.insert(
            SlotKey {
                address: A,
                key: key(1),
            },
            u(7),
        );
        let mut state = State::new(source, 4, 4);
        state.begin_transaction();
        state
    }

    #[test]
    fn the_source_is_read_once_per_key() {
        let mut state = state();
        let crypto = HostCrypto;
        assert_eq!(state.account(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!(state.account(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(7)));
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(u(7)));
        assert_eq!(state.account(&B, &crypto), Ok(None));
        assert_eq!(state.source().reads, 3);
    }

    #[test]
    fn reads_past_the_item_limit_fail_the_block() {
        let crypto = HostCrypto;
        let mut state = state();
        state.limit_access_list_items(4);
        // Warming, writing a slot and the original value read nothing of the list.
        state.warm_account(&B);
        state.warm_slot(&A, &key(9));
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(u(7)));
        let checkpoint = state.checkpoint();
        assert_eq!(state.account(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(7)));
        state.set_storage(&A, &key(1), u(8));
        // Reads made in a frame that reverts stay items, and a read again is no new item.
        state.revert(checkpoint);
        state.begin_transaction();
        assert_eq!(state.account(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(7)));
        assert_eq!(state.is_alive(&B, &crypto), Ok(false));
        assert_eq!(state.storage(&B, &key(2), &crypto), Ok(U256::ZERO));
        // The fifth item: the source is read first, then the block fails.
        let reads = state.source().reads;
        assert_eq!(
            state.storage(&A, &key(3), &crypto),
            Err(Fatal::AccessListItems)
        );
        assert_eq!(state.source().reads, reads + 1);
        assert_eq!(
            state.pre_transaction_account(&Address([0xcc; 20]), &crypto),
            Err(Fatal::AccessListItems)
        );
        // Without a limit nothing fails.
        let mut unlimited = State::new(MapSource::default(), 0, 0);
        for byte in 0..=255u8 {
            assert_eq!(unlimited.account(&Address([byte; 20]), &crypto), Ok(None));
        }
    }

    /// A read finds the entry it read before however the table grew since: the account keeps
    /// the value written to it, its one source read and its one item of the list.
    #[test]
    fn a_read_finds_its_entry_across_table_growth() {
        let crypto = HostCrypto;
        let mut source = MapSource::default();
        source.accounts.insert(A, funded(100));
        // Eight slots: the fifth account grows the table, and the ninth and the seventeenth.
        let mut state = State::new(source, 1, 1);
        state.begin_transaction();
        state.limit_access_list_items(18);
        assert_eq!(state.account(&A, &crypto), Ok(Some(funded(100))));
        state.set_balance(&A, u(60), &crypto).unwrap();
        for byte in 0..16u8 {
            assert_eq!(state.account(&Address([byte; 20]), &crypto), Ok(None));
            assert_eq!(state.account(&A, &crypto).unwrap().unwrap().balance, u(60));
        }
        assert_eq!(state.source().reads, 17);
        assert_eq!(state.account(&B, &crypto), Ok(None));
        assert_eq!(
            state.account(&Address([0xcc; 20]), &crypto),
            Err(Fatal::AccessListItems)
        );
        assert_eq!(
            state.pre_transaction_account(&A, &crypto),
            Ok(Some(funded(100)))
        );
    }

    #[test]
    fn a_revert_undoes_writes_and_warm_marks_but_not_reads() {
        let mut state = state();
        let crypto = HostCrypto;
        let checkpoint = state.checkpoint();
        state.set_storage(&A, &key(1), u(9));
        state.set_transient(&A, &key(2), u(3));
        assert!(state.warm_slot(&A, &key(1)));
        assert!(!state.warm_slot(&A, &key(1)));
        assert!(state.warm_account(&B));
        state.move_ether(&A, &B, u(40), &crypto).unwrap();
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(9)));
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(u(7)));
        assert_eq!(state.account(&B, &crypto).unwrap().unwrap().balance, u(40));
        state.revert(checkpoint);
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(7)));
        assert_eq!(state.transient(&A, &key(2)), U256::ZERO);
        assert!(!state.is_slot_warm(&A, &key(1)));
        assert!(!state.is_account_warm(&B));
        assert_eq!(state.account(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!(state.account(&B, &crypto), Ok(None));
        assert_eq!(state.source().reads, 3);
    }

    #[test]
    fn a_commit_moves_the_original_values_and_a_new_transaction_starts_cold() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_storage(&A, &key(1), u(9));
        state.set_transient(&A, &key(2), u(3));
        state.warm_account(&A);
        state.increment_nonce(&A, &crypto).unwrap();
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(u(9)));
        assert_eq!(
            state
                .pre_transaction_account(&A, &crypto)
                .unwrap()
                .unwrap()
                .nonce,
            u(2)
        );
        assert_eq!(state.transient(&A, &key(2)), U256::ZERO);
        assert!(!state.is_account_warm(&A));
        // A revert in the new transaction goes back to the committed values, no further.
        let checkpoint = state.checkpoint();
        state.set_storage(&A, &key(1), u(11));
        state.revert(checkpoint);
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(9)));
    }

    /// A slot looked up once answers each access as its keyed method does, however the table
    /// grew since the lookup: its warm mark, its value and its original under a live write, a
    /// revert, a clear in the transaction or committed before it, and in an account the
    /// transaction created.
    #[test]
    fn a_looked_up_slot_answers_as_its_key() {
        let crypto = HostCrypto;
        let mut state = state();
        fn agree(state: &mut State<'static, MapSource>, address: &Address, at: u8) {
            let crypto = HostCrypto;
            let slot = state.slot(address, &key(at));
            assert_eq!(
                state.is_slot_warm_at(&slot),
                state.is_slot_warm(address, &key(at))
            );
            assert_eq!(
                state.storage_original_at(&slot, &crypto),
                state.storage_original(address, &key(at), &crypto)
            );
        }
        let slot = state.slot(&A, &key(1));
        // Sixty slots after the lookup grow the four-slot table several times.
        for byte in 100..160 {
            assert!(state.warm_slot(&B, &key(byte)));
        }
        let checkpoint = state.checkpoint();
        assert!(!state.is_slot_warm_at(&slot));
        assert!(state.warm_slot_at(&slot));
        assert!(!state.warm_slot_at(&slot));
        assert!(state.is_slot_warm(&A, &key(1)));
        assert_eq!(state.storage_original_at(&slot, &crypto), Ok(u(7)));
        assert_eq!(state.storage_at(&slot, &crypto), Ok(u(7)));
        state.set_storage_at(&slot, u(9));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(9)));
        agree(&mut state, &A, 1);
        assert_eq!(state.storage_original_at(&slot, &crypto), Ok(u(7)));
        state.revert(checkpoint);
        assert!(!state.is_slot_warm_at(&slot));
        assert_eq!(state.storage_at(&slot, &crypto), Ok(u(7)));
        agree(&mut state, &A, 1);
        // Under a clear the slot reads zero until written, and its original stays.
        state.set_storage(&A, &key(2), u(5));
        state.destroy_storage(&A);
        let cleared = state.slot(&A, &key(2));
        assert_eq!(state.storage_at(&cleared, &crypto), Ok(U256::ZERO));
        assert_eq!(state.storage_original_at(&cleared, &crypto), Ok(U256::ZERO));
        let cleared = state.slot(&A, &key(1));
        assert_eq!(state.storage_at(&cleared, &crypto), Ok(U256::ZERO));
        assert_eq!(state.storage_original_at(&cleared, &crypto), Ok(u(7)));
        state.set_storage_at(&cleared, u(3));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(3)));
        agree(&mut state, &A, 1);
        agree(&mut state, &A, 2);
        // A committed clear hides the source from the next transaction's originals.
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        agree(&mut state, &A, 1);
        agree(&mut state, &A, 4);
        let hidden = state.slot(&A, &key(4));
        assert_eq!(state.storage_original_at(&hidden, &crypto), Ok(U256::ZERO));
        // In an account the transaction created, the original is zero over a live value.
        state.mark_created(&A);
        let created = state.slot(&A, &key(1));
        assert_eq!(state.storage_original_at(&created, &crypto), Ok(U256::ZERO));
        assert_eq!(state.storage_at(&created, &crypto), Ok(u(3)));
        agree(&mut state, &A, 1);
        // A slot of an account the overlay never saw reads the source.
        let fresh = state.slot(&Address([0xcc; 20]), &key(1));
        assert_eq!(state.storage_at(&fresh, &crypto), Ok(U256::ZERO));
        agree(&mut state, &Address([0xcc; 20]), 1);
    }

    /// An uncached read adds no entry and counts no item: a fresh address is read from the
    /// source each time, an entry that only warms stays unloaded, and a loaded account is
    /// answered from its entry, its writes included.
    #[test]
    fn an_uncached_read_adds_no_entry_and_counts_no_item() {
        let crypto = HostCrypto;
        let mut state = state();
        state.limit_access_list_items(0);
        assert_eq!(state.account_uncached(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!(state.account_uncached(&A, &crypto), Ok(Some(funded(100))));
        assert_eq!((state.accounts.len(), state.source().reads), (0, 2));
        assert!(state.warm_account(&B));
        assert_eq!(state.account_uncached(&B, &crypto), Ok(None));
        assert_eq!(state.accounts().collect::<Vec<_>>(), [(B, None)]);
        state.limit_access_list_items(usize::MAX);
        state.set_balance(&A, u(60), &crypto).unwrap();
        let reads = state.source().reads;
        assert_eq!(
            state
                .account_uncached(&A, &crypto)
                .unwrap()
                .unwrap()
                .balance,
            u(60)
        );
        assert_eq!(state.source().reads, reads);
    }

    #[test]
    fn a_clear_hides_older_writes_and_the_source_until_written_again() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_storage(&A, &key(2), u(5));
        let checkpoint = state.checkpoint();
        state.destroy_storage(&A);
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(U256::ZERO));
        assert_eq!(state.storage(&A, &key(2), &crypto), Ok(U256::ZERO));
        // The original value is the transaction's start, before the clear.
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(u(7)));
        state.set_storage(&A, &key(3), u(1));
        assert!(state.storage_cleared(&A));
        let writes: Vec<_> = state.storage_writes().collect();
        assert_eq!(
            writes,
            [(
                SlotKey {
                    address: A,
                    key: key(3)
                },
                u(1)
            )]
        );
        state.revert(checkpoint);
        assert!(!state.storage_cleared(&A));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(7)));
        assert_eq!(state.storage(&A, &key(2), &crypto), Ok(u(5)));
        // A committed clear hides the source from the next transaction's originals too.
        state.destroy_storage(&A);
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(U256::ZERO));
    }

    #[test]
    fn an_account_left_empty_is_destroyed_with_its_storage() {
        let mut state = state();
        let crypto = HostCrypto;
        // A zero credit to an absent account touches it and leaves it absent.
        state.create_ether(&B, U256::ZERO, &crypto).unwrap();
        assert_eq!(state.account(&B, &crypto), Ok(None));
        // An empty account in the source with storage: a zero credit deletes both.
        let mut source = MapSource::default();
        let empty = Account {
            nonce: U256::ZERO,
            ..funded(0)
        };
        source.accounts.insert(A, empty);
        source.storage.insert(
            SlotKey {
                address: A,
                key: key(1),
            },
            u(7),
        );
        let mut state = State::new(source, 4, 4);
        state.begin_transaction();
        state.create_ether(&A, U256::ZERO, &crypto).unwrap();
        assert_eq!(state.account(&A, &crypto), Ok(None));
        assert!(state.storage_cleared(&A));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(U256::ZERO));
        // Arithmetic past the range is fatal, never wrapped.
        assert_eq!(
            state.move_ether(&A, &B, U256::ONE, &crypto),
            Err(Fatal::Arithmetic)
        );
        state.set_balance(&B, U256::MAX, &crypto).unwrap();
        assert_eq!(
            state.create_ether(&B, U256::ONE, &crypto),
            Err(Fatal::Arithmetic)
        );
    }

    #[test]
    fn a_reverted_deployment_is_not_served() {
        let mut state = state();
        let crypto = HostCrypto;
        let code = [0xef, 0x01, 0x00, 0xbb];
        let hash = crypto.keccak256(&code);
        let checkpoint = state.checkpoint();
        state.set_code(&A, &code, &crypto).unwrap();
        assert_eq!(state.code(&hash), Ok(&code[..]));
        assert_eq!(state.account(&A, &crypto).unwrap().unwrap().code_hash, hash);
        state.revert(checkpoint);
        assert_eq!(state.code(&hash), Err(StateError::MissingCode));
        assert_eq!(state.code(&KECCAK_EMPTY), Ok(&[][..]));
        // Deployed again, it is served again.
        state.set_code(&B, &code, &crypto).unwrap();
        assert_eq!(state.code(&hash), Ok(&code[..]));
    }

    fn account_changes(state: &State<'static, MapSource>) -> Vec<AccountChange> {
        state.account_changes.iter().copied().collect()
    }

    fn slot_changes(state: &State<'static, MapSource>) -> Vec<SlotChange> {
        state.slot_changes.iter().copied().collect()
    }

    fn slot(address: Address, value: u8) -> SlotKey {
        SlotKey {
            address,
            key: key(value),
        }
    }

    /// `update_builder_from_tx`: what a transaction changed against its index's
    /// start, each index its own record; an unchanged write records nothing.
    #[test]
    fn a_commit_records_what_changed_at_its_index() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_access_index(1);
        state.create_ether(&A, u(5), &crypto).unwrap();
        state.storage(&A, &key(1), &crypto).unwrap();
        state.set_storage(&A, &key(1), u(8));
        state.storage(&A, &key(2), &crypto).unwrap();
        state.set_storage(&A, &key(2), U256::ZERO);
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        state.set_access_index(2);
        // Back to the pre-state's balance: a change at index 2 all the same.
        state.set_balance(&A, u(100), &crypto).unwrap();
        state.storage(&A, &key(1), &crypto).unwrap();
        state.set_storage(&A, &key(1), u(8));
        state.commit_transaction(&crypto).unwrap();
        let a = state.accounts.find(&A).unwrap();
        assert_eq!(
            account_changes(&state),
            [
                AccountChange {
                    address: A,
                    entry: a,
                    index: 1,
                    balance: Some(u(105)),
                    nonce: None,
                    code: None,
                },
                AccountChange {
                    address: A,
                    entry: a,
                    index: 2,
                    balance: Some(u(100)),
                    nonce: None,
                    code: None,
                },
            ]
        );
        // Slot 2 went from 0 to 0 and slot 1 from 8 to 8 at index 2: no records of them.
        assert_eq!(
            slot_changes(&state),
            [SlotChange {
                key: slot(A, 1),
                index: 1,
                value: Some(u(8)),
            }]
        );
        let mut list = Vec::new();
        // A and its two slots, one changed and one only read.
        assert_eq!(state.block_access_list(&mut list), Ok(3));
    }

    /// An account a transaction changes several times, as a transfer changes its sender, has
    /// the one record its state at the commit gives, made at its first change (the others
    /// change nothing): its final balance and nonce, beside another account's record. The next
    /// transaction's changes are a record of their own.
    #[test]
    fn an_account_changed_again_in_a_transaction_is_recorded_from_its_state_at_the_commit() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_access_index(1);
        state.increment_nonce(&A, &crypto).unwrap();
        state.set_balance(&A, u(60), &crypto).unwrap();
        state.create_ether(&B, u(7), &crypto).unwrap();
        state.set_balance(&A, u(40), &crypto).unwrap();
        state.create_ether(&B, u(1), &crypto).unwrap();
        state.increment_nonce(&A, &crypto).unwrap();
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        state.set_access_index(2);
        state.set_balance(&A, u(41), &crypto).unwrap();
        state.set_balance(&A, u(40), &crypto).unwrap();
        state.create_ether(&B, u(2), &crypto).unwrap();
        state.commit_transaction(&crypto).unwrap();
        let (a, b) = (
            state.accounts.find(&A).unwrap(),
            state.accounts.find(&B).unwrap(),
        );
        let change = |address, entry, index, balance, nonce| AccountChange {
            address,
            entry,
            index,
            balance: Some(u(balance)),
            nonce,
            code: None,
        };
        // A back at 40 at index 2 changed nothing there: no record of it.
        assert_eq!(
            account_changes(&state),
            [
                change(A, a, 1, 40, Some(3)),
                change(B, b, 1, 8, None),
                change(B, b, 2, 10, None),
            ]
        );
        // Two accounts and no slots.
        let mut list = Vec::new();
        assert_eq!(state.block_access_list(&mut list), Ok(2));
    }

    /// Several incorporations at one index (the system calls of index 0 and `n + 1`) diff
    /// against the index's start: a later one replaces a field's record, or clears it when it
    /// puts the value back; the nonce keeps the higher of two records at one index.
    #[test]
    fn incorporations_sharing_an_index_net_their_changes() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_access_index(0);
        state.create_ether(&A, u(1), &crypto).unwrap();
        state.increment_nonce(&A, &crypto).unwrap();
        state.storage(&A, &key(1), &crypto).unwrap();
        state.set_storage(&A, &key(1), u(9));
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        state.set_balance(&A, u(100), &crypto).unwrap();
        state.storage(&A, &key(1), &crypto).unwrap();
        state.set_storage(&A, &key(1), u(7));
        state.commit_transaction(&crypto).unwrap();
        let a = state.accounts.find(&A).unwrap();
        assert_eq!(
            account_changes(&state),
            [AccountChange {
                address: A,
                entry: a,
                index: 0,
                balance: None,
                nonce: Some(2),
                code: None,
            }]
        );
        assert_eq!(
            slot_changes(&state),
            [SlotChange {
                key: slot(A, 1),
                index: 0,
                value: None,
            }]
        );
        // The slot is a read again, with no change left: one account, one slot.
        let mut list = Vec::new();
        assert_eq!(state.block_access_list(&mut list), Ok(2));
        // The account deleted by a third incorporation at the index: its balance goes to 0,
        // and its nonce of 0 does not replace the 2 recorded (`add_nonce_change`).
        state.begin_transaction();
        state.set_account(&A, None);
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(
            account_changes(&state),
            [AccountChange {
                address: A,
                entry: a,
                index: 0,
                balance: Some(U256::ZERO),
                nonce: Some(2),
                code: None,
            }]
        );
    }

    /// Reads survive a revert (`restore_tx_state`); a write a storage clear drops leaves its slot
    /// a read (`destroy_storage`), and a write after the clear is a change.
    #[test]
    fn reads_survive_reverts_and_clears_turn_pending_writes_into_reads() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_access_index(1);
        let checkpoint = state.checkpoint();
        state.account(&B, &crypto).unwrap();
        state.storage(&A, &key(3), &crypto).unwrap();
        state.set_storage(&A, &key(3), u(4));
        state.revert(checkpoint);
        state.storage(&A, &key(1), &crypto).unwrap();
        state.set_storage(&A, &key(1), u(6));
        state.destroy_storage(&A);
        state.storage(&A, &key(2), &crypto).unwrap();
        state.set_storage(&A, &key(2), u(5));
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(
            slot_changes(&state),
            [SlotChange {
                key: slot(A, 2),
                index: 1,
                value: Some(u(5)),
            }]
        );
        let mut list = Vec::new();
        // A and B; slots 1 and 3 read, slot 2 changed.
        assert_eq!(state.block_access_list(&mut list), Ok(5));
        assert!(state.accounts.get(&B).is_some_and(|entry| entry.read));
        assert!(!state.accounts.get(&A).is_some_and(|entry| entry.read));
    }

    /// Accounts by address (`_build_from_builder`), whatever the order they were touched in.
    #[test]
    fn the_list_is_sorted_by_address() {
        let mut state = state();
        let crypto = HostCrypto;
        state.account(&B, &crypto).unwrap();
        state.account(&A, &crypto).unwrap();
        let mut list = Vec::new();
        assert_eq!(state.block_access_list(&mut list), Ok(2));
        let mut expected = vec![0xf6, 0xda, 0x94];
        expected.extend(A.0);
        expected.extend([0xc0; 5]);
        expected.extend([0xda, 0x94]);
        expected.extend(B.0);
        expected.extend([0xc0; 5]);
        assert_eq!(list, expected);
        // Warming reads nothing.
        let mut warmed = State::new(MapSource::default(), 4, 4);
        warmed.begin_transaction();
        warmed.warm_account(&B);
        warmed.warm_slot(&B, &key(1));
        warmed.block_access_list(&mut list).unwrap();
        assert_eq!(list, [0xc0]);
    }

    const C: Address = Address([0xcc; 20]);

    fn diff_accounts(state: &State<'static, MapSource>) -> Vec<(Address, Option<Account>)> {
        trie::BlockDiff::accounts(&state.diff()).collect()
    }

    fn diff_storage(state: &State<'static, MapSource>) -> Vec<(Address, Vec<(u8, U256)>)> {
        let diff = state.diff();
        trie::BlockDiff::storage_addresses(&diff)
            .map(|address| {
                let slots = trie::BlockDiff::slots(&diff, &address)
                    .map(|(key, value)| (key.0[0], value))
                    .collect();
                (address, slots)
            })
            .collect()
    }

    /// The block diff's order (`extract_block_diff`): each key at its first surviving write in the
    /// block. A key first written in a reverted frame and written again later goes after the keys
    /// written in between.
    #[test]
    fn the_diff_keeps_first_surviving_writes_in_order() {
        let mut state = state();
        let crypto = HostCrypto;
        let checkpoint = state.checkpoint();
        state.create_ether(&C, u(1), &crypto).unwrap();
        state.set_storage(&A, &key(3), u(1));
        state.revert(checkpoint);
        state.create_ether(&B, u(2), &crypto).unwrap();
        state.set_storage(&A, &key(2), u(5));
        state.create_ether(&C, u(3), &crypto).unwrap();
        state.set_storage(&A, &key(3), u(6));
        state.set_storage(&A, &key(2), u(7));
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(
            diff_accounts(&state),
            [(B, Some(funded_at(2, 0))), (C, Some(funded_at(3, 0)))]
        );
        assert_eq!(diff_storage(&state), [(A, vec![(2, u(7)), (3, u(6))])]);
        // A later transaction keeps those positions and appends its new keys, an equal value
        // included: the diff keeps every write.
        state.begin_transaction();
        state.set_storage(&A, &key(9), u(7));
        state.set_storage(&A, &key(2), u(7));
        state.create_ether(&A, U256::ZERO, &crypto).unwrap();
        state.create_ether(&B, u(1), &crypto).unwrap();
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(
            diff_accounts(&state),
            [
                (B, Some(funded_at(3, 0))),
                (C, Some(funded_at(3, 0))),
                (A, Some(funded(100)))
            ]
        );
        assert_eq!(
            diff_storage(&state),
            [(A, vec![(2, u(7)), (3, u(6)), (9, u(7))])]
        );
        let diff = state.diff();
        assert!(trie::BlockDiff::has_account_change(&diff, &A));
        assert!(trie::BlockDiff::has_storage_changes(&diff, &A));
        assert!(!trie::BlockDiff::has_storage_changes(&diff, &B));
        assert_eq!(trie::BlockDiff::cleared(&diff).count(), 0);
    }

    /// A storage clear drops the address's slots from the diff; slots written after it join
    /// again, in order, and the address goes after the ones written in between.
    #[test]
    fn a_clear_drops_an_accounts_slots_from_the_diff() {
        let mut state = state();
        let crypto = HostCrypto;
        state.set_storage(&A, &key(1), u(1));
        state.set_storage(&A, &key(2), u(2));
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        state.set_storage(&B, &key(5), u(5));
        state.set_storage(&A, &key(1), u(8));
        state.destroy_storage(&A);
        state.set_storage(&A, &key(4), u(4));
        state.set_storage(&A, &key(1), u(9));
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(
            diff_storage(&state),
            [(B, vec![(5, u(5))]), (A, vec![(4, u(4)), (1, u(9))])]
        );
        let diff = state.diff();
        assert!(trie::BlockDiff::is_cleared(&diff, &A));
        assert_eq!(trie::BlockDiff::cleared(&diff).collect::<Vec<_>>(), [A]);
        // A clear with nothing written after it leaves the address out of the storage.
        state.begin_transaction();
        state.destroy_storage(&B);
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(diff_storage(&state), [(A, vec![(4, u(4)), (1, u(9))])]);
        // A reverted clear drops nothing.
        state.begin_transaction();
        let checkpoint = state.checkpoint();
        state.destroy_storage(&A);
        state.revert(checkpoint);
        state.set_storage(&A, &key(6), u(6));
        state.commit_transaction(&crypto).unwrap();
        assert_eq!(
            diff_storage(&state),
            [(A, vec![(4, u(4)), (1, u(9)), (6, u(6))])]
        );
    }

    fn funded_at(balance: u64, nonce: u64) -> Account {
        Account {
            nonce: u(nonce),
            balance: u(balance),
            code_hash: KECCAK_EMPTY,
        }
    }

    #[test]
    fn created_accounts_survive_a_revert_and_zero_the_originals() {
        let mut state = state();
        let crypto = HostCrypto;
        let checkpoint = state.checkpoint();
        state.mark_created(&A);
        state.revert(checkpoint);
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(U256::ZERO));
        assert_eq!(state.storage(&A, &key(1), &crypto), Ok(u(7)));
        state.commit_transaction(&crypto).unwrap();
        state.begin_transaction();
        assert_eq!(state.storage_original(&A, &key(1), &crypto), Ok(u(7)));
    }

    /// A key of `address` whose words fold to `fold`, whatever `salt`: every such key has the
    /// same home slot at every table size.
    fn folded(fold: u64, salt: u64) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&fold.to_le_bytes());
        bytes[8..16].copy_from_slice(&salt.to_le_bytes());
        bytes[16..24].copy_from_slice(&salt.to_le_bytes());
        B256(bytes)
    }

    fn ordinary(index: u64) -> B256 {
        B256(U256::from_u64(index).to_be_bytes())
    }

    /// Stores `value(key)` under each of `keys` of `A` in `state`, checking every 1,000 stores
    /// that what was stored so far reads back as `reference` holds it, and that a key not yet
    /// stored reads 0.
    fn store(
        state: &mut State<'static, MapSource>,
        reference: &mut BTreeMap<B256, U256>,
        keys: &[B256],
        value: impl Fn(usize) -> U256,
    ) {
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(
                state.transient(&A, key),
                reference.get(key).copied().unwrap_or_default()
            );
            state.set_transient(&A, key, value(i));
            reference.insert(*key, value(i));
            if i % 1_000 == 999 {
                matches_reference(state, reference);
                assert_eq!(state.transient(&A, &ordinary(u64::MAX)), U256::ZERO);
            }
        }
        matches_reference(state, reference);
    }

    fn matches_reference(state: &State<'static, MapSource>, reference: &BTreeMap<B256, U256>) {
        for (key, value) in reference {
            assert_eq!(state.transient(&A, key), *value, "{key:?}");
        }
        assert_eq!(state.transient(&B, &ordinary(0)), U256::ZERO);
    }

    fn transient_capacity(state: &State<'static, MapSource>) -> Option<usize> {
        state.transient.as_ref().map(HashTable::capacity)
    }

    /// The keys past the cap a transaction can reach: 2^24 gas of 100-gas TSTOREs, rounded.
    const PAST_THE_CAP: u64 = 4 * TRANSIENT_KEYS as u64;

    #[test]
    fn transient_cap_is_the_tables_capacity_from_the_first_tstore() {
        let mut state = State::new(MapSource::default(), 0, 0);
        state.begin_transaction();
        assert_eq!(state.transient(&A, &key(1)), U256::ZERO);
        assert_eq!(transient_capacity(&state), None, "a TLOAD makes no table");
        state.set_transient(&A, &key(1), u(1));
        assert_eq!(transient_capacity(&state), Some(TRANSIENT_KEYS));
        let keys: Vec<B256> = (0..PAST_THE_CAP).map(ordinary).collect();
        store(&mut state, &mut BTreeMap::new(), &keys, |i| u(i as u64 + 1));
        assert_eq!(transient_capacity(&state), Some(TRANSIENT_KEYS));
        state.commit_transaction(&HostCrypto).unwrap();
        state.begin_transaction();
        assert_eq!(transient_capacity(&state), Some(TRANSIENT_KEYS));
    }

    #[test]
    fn transient_cap_ordinary_keys_then_folded_ones_match_a_reference_map() {
        let mut state = State::new(MapSource::default(), 0, 0);
        state.begin_transaction();
        let mut reference = BTreeMap::new();
        let ordinary: Vec<B256> = (0..PAST_THE_CAP).map(ordinary).collect();
        let folded: Vec<B256> = (0..20_000).map(|salt| folded(0xf01d, salt)).collect();
        store(&mut state, &mut reference, &ordinary, |i| u(i as u64 + 1));
        store(&mut state, &mut reference, &folded, |i| u(i as u64 + 7));
        // Every key again, its value replaced.
        store(&mut state, &mut reference, &ordinary, |i| u(i as u64 + 3));
        assert_eq!(transient_capacity(&state), Some(TRANSIENT_KEYS));
    }

    #[test]
    fn transient_cap_folded_keys_then_ordinary_ones_match_a_reference_map() {
        let mut state = State::new(MapSource::default(), 0, 0);
        state.begin_transaction();
        let mut reference = BTreeMap::new();
        let ordinary: Vec<B256> = (0..PAST_THE_CAP).map(ordinary).collect();
        let folded: Vec<B256> = (0..20_000).map(|salt| folded(0xf01d, salt)).collect();
        store(&mut state, &mut reference, &folded, |i| u(i as u64 + 7));
        store(&mut state, &mut reference, &ordinary, |i| u(i as u64 + 1));
        store(&mut state, &mut reference, &folded, |i| u(i as u64 + 5));
        assert_eq!(transient_capacity(&state), Some(TRANSIENT_KEYS));
    }

    #[test]
    fn transient_cap_a_reverted_frame_restores_keys_on_both_sides_of_it() {
        let mut state = State::new(MapSource::default(), 0, 0);
        state.begin_transaction();
        let mut reference = BTreeMap::new();
        let keys: Vec<B256> = (0..2 * TRANSIENT_KEYS as u64).map(ordinary).collect();
        let (before, after) = keys.split_at(TRANSIENT_KEYS - 500);
        store(&mut state, &mut reference, before, |i| u(i as u64 + 1));
        let kept = reference.clone();
        let checkpoint = state.checkpoint();
        // The frame stores past the cap and overwrites keys stored before it.
        store(&mut state, &mut reference, after, |i| u(i as u64 + 2));
        store(&mut state, &mut reference, &before[..1_000], |_| u(9));
        let folded: Vec<B256> = (0..100).map(|salt| folded(0xf01d, salt)).collect();
        store(&mut state, &mut reference, &folded, |_| u(8));
        state.revert(checkpoint);
        matches_reference(&state, &kept);
        for key in after.iter().chain(&folded) {
            assert_eq!(state.transient(&A, key), U256::ZERO);
        }
    }

    #[test]
    fn transient_cap_the_next_transaction_reads_zero_and_spends_nothing_more() {
        let mut state = State::new(MapSource::default(), 0, 0);
        let keys: Vec<B256> = (0..PAST_THE_CAP)
            .map(ordinary)
            .chain((0..5_000).map(|salt| folded(0xf01d, salt)))
            .collect();
        let mut spent_by = Vec::new();
        for round in 0..3u64 {
            let before = primitives::testing::spent();
            state.begin_transaction();
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(state.transient(&A, key), U256::ZERO, "round {round}");
                state.set_transient(&A, key, u(i as u64 + round));
            }
            for (i, key) in keys.iter().enumerate().step_by(97) {
                assert_eq!(state.transient(&A, key), u(i as u64 + round));
            }
            state.commit_transaction(&HostCrypto).unwrap();
            spent_by.push(primitives::testing::spent() - before);
        }
        // The first transaction makes the table, its entries, the overflow's nodes and the
        // journal; the next ones store as many keys in that memory.
        assert!(spent_by[0] > 0, "{spent_by:?}");
        assert_eq!(&spent_by[1..], &[0, 0], "{spent_by:?}");
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_in_the_overlay_slot_table() {
        const SLOTS: usize = 1 << 18;
        let slot = |key: B256| SlotKey { address: A, key };
        // Slots with home slots of their own at every size, then the same after slots of one
        // fold, which one probe window holds 32 of at every size.
        let spread = |i: u64| {
            let fold = (primitives::testing::unmix(i) ^ A.fold()).rotate_right(29);
            slot(folded(fold, 0))
        };
        let natural: Vec<SlotKey> = (0..(SLOTS / 2) as u64).map(spread).collect();
        let mut colliding: Vec<SlotKey> =
            (1..=1000).map(|salt| slot(folded(0x5eed, salt))).collect();
        colliding.extend((0..(SLOTS / 2 - 1000) as u64).map(spread));
        let absent: Vec<SlotKey> = (0..64u64)
            .map(|i| SlotKey {
                address: B,
                key: ordinary(i),
            })
            .collect();
        for keys in [natural, colliding] {
            let leftover = primitives::testing::grown_out_slots::<SlotKey, SlotEntry, u64>(
                &keys,
                |i| SlotEntry {
                    warm: i as u32,
                    ..SlotEntry::default()
                },
                &absent,
                SLOTS,
            );
            assert!(leftover.left <= leftover.bound, "{leftover:?}");
        }
    }

    #[test]
    fn index_table_leaves_its_slot_width_a_dead_slot_in_the_overlay_account_table() {
        const SLOTS: usize = 1 << 18;
        let address = |words: [u64; 2], tail: u32| {
            let mut bytes = [0u8; 20];
            bytes[..8].copy_from_slice(&words[0].to_le_bytes());
            bytes[8..16].copy_from_slice(&words[1].to_le_bytes());
            bytes[16..].copy_from_slice(&tail.to_le_bytes());
            Address(bytes)
        };
        // Addresses with home slots of their own at every size, then the same after addresses
        // of one fold: equal words cancel in it, so these all fold to their tail.
        let spread = |i: u64| address([primitives::testing::unmix(i), 0], 0);
        let natural: Vec<Address> = (0..(SLOTS / 2) as u64).map(spread).collect();
        let mut colliding: Vec<Address> = (1..=1000)
            .map(|salt| address([salt, salt], 0x5eed))
            .collect();
        colliding.extend((0..(SLOTS / 2 - 1000) as u64).map(spread));
        let absent: Vec<Address> = (0..64u64).map(|i| address([i, 1], 2)).collect();
        for keys in [natural, colliding] {
            let leftover = primitives::testing::grown_out_slots::<Address, AccountEntry, u64>(
                &keys,
                |i| AccountEntry {
                    warm: i as u32,
                    ..UNTOUCHED_ACCOUNT
                },
                &absent,
                SLOTS,
            );
            assert!(leftover.left <= leftover.bound, "{leftover:?}");
        }
    }

    #[test]
    fn the_empty_code_is_told_by_its_hash() {
        let state = State::new(MapSource::default(), 0, 0);
        assert!(state.is_empty_code(&KECCAK_EMPTY));
        assert!(!state.is_empty_code(&B256::ZERO));
        assert!(!state.is_empty_code(&HostCrypto.keccak256(&[0x00])));
    }

    #[test]
    fn an_absent_account_reads_as_the_empty_account() {
        let mut state = State::new(MapSource::default(), 4, 4);
        assert_eq!(*state.empty_account(), EMPTY_ACCOUNT);
        let mut seen = None;
        state
            .modify(&A, &HostCrypto, |account| {
                seen = Some(*account);
                Some(())
            })
            .unwrap();
        assert_eq!(seen, Some(EMPTY_ACCOUNT));
        // Left as it was found, empty: destroyed again (EIP-161).
        assert_eq!(state.account(&A, &HostCrypto).unwrap(), None);
        assert_eq!(
            state.account_or_empty(&A, &HostCrypto).unwrap(),
            EMPTY_ACCOUNT
        );
        assert!(!state.is_alive(&A, &HostCrypto).unwrap());
    }

    #[test]
    fn a_present_account_reads_as_itself() {
        let mut source = MapSource::default();
        source.accounts.insert(A, funded(100));
        source.accounts.insert(B, EMPTY_ACCOUNT);
        let mut state = State::new(source, 4, 4);
        assert_eq!(
            state.account_or_empty(&A, &HostCrypto).unwrap(),
            funded(100)
        );
        assert!(state.is_alive(&A, &HostCrypto).unwrap());
        // Present but empty: not alive (`is_account_alive`).
        assert_eq!(
            state.account_or_empty(&B, &HostCrypto).unwrap(),
            EMPTY_ACCOUNT
        );
        assert!(!state.is_alive(&B, &HostCrypto).unwrap());
    }

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn bytes<const N: usize>(seed: &mut u64) -> [u8; N] {
        let mut out = [0u8; N];
        for byte in out.iter_mut() {
            *byte = next(seed) as u8;
        }
        out
    }

    /// Addresses in shapes that defeat an order kept on prefixes: random, one 19-byte prefix
    /// (the precompiles'), one 8-byte prefix, one address, and one high address over many that
    /// share their first 32 bits, so that their windows tie.
    fn address_pool(shape: u64, seed: &mut u64) -> Vec<Address> {
        let count = 1 + (next(seed) % 40) as usize;
        (0..count)
            .map(|i| {
                let mut address = bytes::<20>(seed);
                match shape {
                    0 => {}
                    1 => {
                        address = [0; 20];
                        address[19] = i as u8;
                    }
                    2 => address[..8].copy_from_slice(&[7; 8]),
                    3 => address = [0x42; 20],
                    _ if i == 0 => address = [0xff; 20],
                    _ => address[..4].copy_from_slice(&[0; 4]),
                }
                Address(address)
            })
            .collect()
    }

    /// Slots: sequential (only the last byte differs), random, and one high slot over many whose
    /// first 32 bits are zero, past the small-run length.
    fn slot_pool(shape: u64, seed: &mut u64) -> Vec<B256> {
        let count = 1 + (next(seed) % 60) as usize;
        (0..count)
            .map(|i| {
                let mut slot = bytes::<32>(seed);
                match shape {
                    0 => {
                        slot = [0; 32];
                        slot[31] = i as u8;
                    }
                    1 => {}
                    _ if i == 0 => slot = [0xff; 32],
                    _ => slot[..4].copy_from_slice(&[0; 4]),
                }
                B256(slot)
            })
            .collect()
    }

    /// A block of `transactions` indices, each a run of reads, writes, balance and nonce
    /// changes over the pools, in random order or walking them in order or backwards.
    fn random_block(case: u64, seed: &mut u64) -> State<'static, MapSource> {
        let crypto = HostCrypto;
        let addresses = address_pool(case % 5, seed);
        let slots = slot_pool((case / 5) % 3, seed);
        let walk = (case / 15) % 3;
        let transactions = [0u32, 1, 2, 3, 8][(case % 5) as usize];
        let mut state = State::new(MapSource::default(), 4, 4);
        state.begin_transaction();
        let mut step = 0usize;
        for index in 1..=transactions {
            state.set_access_index(index);
            for _ in 0..next(seed) % 40 {
                step += 1;
                let pick = |seed: &mut u64, len: usize| match walk {
                    0 => (next(seed) % len as u64) as usize,
                    1 => step % len,
                    _ => len - 1 - step % len,
                };
                let address = addresses[pick(seed, addresses.len())];
                let slot = slots[pick(seed, slots.len())];
                match next(seed) % 7 {
                    0 => {
                        let _ = state.account(&address, &crypto);
                    }
                    1 | 2 => {
                        let _ = state.storage(&address, &slot, &crypto);
                    }
                    3 | 4 => {
                        let _ = state.storage(&address, &slot, &crypto);
                        // Writing 0 to an unset slot changes nothing: a record without a value.
                        state.set_storage(&address, &slot, u(next(seed) % 3));
                    }
                    5 => {
                        let _ = state.set_balance(&address, u(next(seed) % 5), &crypto);
                    }
                    _ => {
                        let _ = state.increment_nonce(&address, &crypto);
                    }
                }
            }
            state.commit_transaction(&crypto).unwrap();
            state.begin_transaction();
        }
        state
    }

    /// [`State::warm_storage_at`] answers only what an SLOAD's whole path would, with nothing
    /// changed: two states run one random sequence of SLOADs, SSTOREs, storage clears,
    /// checkpoints, reverts and transactions, with the block access list and without; one looks
    /// each SLOAD's slot up and takes it from `warm_storage_at` where it answers, the whole path
    /// (its own lookup included) where not. Every SLOAD reads the same value, every answer is of a
    /// slot the whole path found warm, and the two end with the same source reads, slot entries,
    /// counted items, change records and block diff.
    #[test]
    fn warm_storage_at_answers_as_the_whole_sload_and_changes_nothing() {
        let crypto = HostCrypto;
        let sload = |state: &mut State<'static, MapSource>, address: &Address, key: &B256| {
            let slot = state.slot(address, key);
            let warm = state.is_slot_warm_at(&slot);
            if !warm {
                state.warm_slot_at(&slot);
            }
            (warm, state.storage_at(&slot, &crypto).unwrap())
        };
        let addresses = [A, B, Address([0xcc; 20])];
        let mut seed = 0x5107_u64;
        let (mut asked, mut answered) = (0, 0);
        for case in 0..300u64 {
            let make = || {
                let mut source = MapSource::default();
                source.accounts.insert(A, funded(100));
                source.accounts.insert(B, funded(7));
                for (rank, address) in [A, B].into_iter().enumerate() {
                    for k in 1..=3u8 {
                        let value = u(10 * (rank as u64 + 1) + u64::from(k));
                        source.storage.insert(slot(address, k), value);
                    }
                }
                let mut state = State::new(source, 4, 4);
                if case % 2 == 1 {
                    state.without_access_list();
                }
                state.set_access_index(1);
                state.begin_transaction();
                state
            };
            let (mut fast, mut full) = (make(), make());
            let mut checkpoints = Vec::new();
            for _ in 0..60 {
                let address = addresses[(next(&mut seed) % 3) as usize];
                let k = key(1 + (next(&mut seed) % 4) as u8);
                match next(&mut seed) % 12 {
                    0 => {
                        for state in [&mut fast, &mut full] {
                            state.commit_transaction(&crypto).unwrap();
                            state.begin_transaction();
                        }
                        checkpoints.clear();
                    }
                    1 => checkpoints.push((fast.checkpoint(), full.checkpoint())),
                    2 => {
                        if let Some((at_fast, at_full)) = checkpoints.pop() {
                            fast.revert(at_fast);
                            full.revert(at_full);
                        }
                    }
                    3 => {
                        for state in [&mut fast, &mut full] {
                            state.destroy_storage(&address);
                        }
                    }
                    4 | 5 => {
                        let value = u(next(&mut seed) % 3);
                        for state in [&mut fast, &mut full] {
                            let slot = state.slot(&address, &k);
                            state.warm_slot_at(&slot);
                            state.set_storage_at(&slot, value);
                        }
                    }
                    _ => {
                        let (warm, expected) = sload(&mut full, &address, &k);
                        asked += 1;
                        let slot = fast.slot(&address, &k);
                        let got = match fast.warm_storage_at(&slot) {
                            Some(value) => {
                                answered += 1;
                                assert!(warm, "case {case}: an answer for a cold slot");
                                value
                            }
                            None => sload(&mut fast, &address, &k).1,
                        };
                        assert_eq!(got, expected, "case {case}");
                    }
                }
            }
            for state in [&mut fast, &mut full] {
                state.commit_transaction(&crypto).unwrap();
            }
            assert_eq!(fast.source.reads, full.source.reads, "case {case}");
            assert_eq!(fast.slot_entries(), full.slot_entries(), "case {case}");
            assert_eq!(fast.items, full.items, "case {case}");
            assert_eq!(slot_changes(&fast), slot_changes(&full), "case {case}");
            assert_eq!(
                account_changes(&fast),
                account_changes(&full),
                "case {case}"
            );
            assert_eq!(diff_storage(&fast), diff_storage(&full), "case {case}");
        }
        // Answered often, and not always: a cold or never-read slot takes the whole path.
        assert!(
            answered > asked / 10 && answered < asked,
            "{answered} of {asked}"
        );
    }

    /// `ranked_lists` gives `sorted_lists`' lists, counts that match their runs, and the same
    /// encoding, on blocks from every shape of address, slot and access order, empty ones and
    /// ones of a single item included.
    #[test]
    fn ranked_lists_are_the_sorted_lists() {
        let mut seed = 0xba1_u64;
        let mut items = 0;
        let mut unloaded = 0;
        for case in 0..600 {
            let state = random_block(case, &mut seed);
            let ranked = state.ranked_lists().expect("a table takes every address");
            let sorted = state.sorted_lists();
            assert_eq!(ranked.addresses, sorted.addresses, "case {case}");
            assert_eq!(ranked.slot_changes, sorted.slot_changes, "case {case}");
            assert_eq!(ranked.reads, sorted.reads, "case {case}");
            assert_eq!(
                ranked.account_changes, sorted.account_changes,
                "case {case}"
            );
            assert_eq!(ranked.counts.len(), ranked.addresses.len());
            let mut runs = (
                ranked.slot_changes.iter(),
                ranked.reads.iter(),
                ranked.account_changes.iter(),
            );
            for (address, [changes, reads, accounts]) in ranked.addresses.iter().zip(&ranked.counts)
            {
                assert!(
                    runs.0
                        .by_ref()
                        .take(*changes)
                        .all(|(key, ..)| key.address == *address)
                );
                assert!(
                    runs.1
                        .by_ref()
                        .take(*reads)
                        .all(|key| key.address == *address)
                );
                assert!(
                    runs.2
                        .by_ref()
                        .take(*accounts)
                        .all(|change| change.address == *address)
                );
            }
            assert!(runs.0.next().is_none() && runs.1.next().is_none() && runs.2.next().is_none());
            let (mut counted, mut scanned) = (Vec::new(), Vec::new());
            let code = |hash: &B256| state.deployed_code(hash);
            assert_eq!(
                bal::encode_counted(&ranked.sorted(), &ranked.counts, code, &mut counted),
                bal::encode(&sorted.sorted(), code, &mut scanned),
                "case {case}"
            );
            assert_eq!(counted, scanned, "case {case}");
            items += sorted.addresses.len() + sorted.reads.len() + sorted.slot_changes.len();
            // Slots of accounts the table never loaded take the ids past its entries.
            if sorted
                .addresses
                .iter()
                .any(|address| state.accounts.find(address).is_none())
            {
                unloaded += 1;
            }
        }
        assert!(items > 10_000);
        assert!(unloaded > 10, "{unloaded}");
    }

    /// The ranked lists read the tables' entries in place of the touched lists: an entry is
    /// added exactly when its key is first touched, so the two hold the same keys in order.
    #[test]
    fn the_tables_hold_the_touched_keys_in_order() {
        let mut seed = 0x7ab1e_u64;
        for case in 0..60 {
            let state = random_block(case, &mut seed);
            let slots: Vec<SlotKey> = (0..state.slots.len() as u32)
                .map(|entry| *state.slots.entry(entry).unwrap().0)
                .collect();
            assert_eq!(
                slots,
                state.touched_slots.iter().copied().collect::<Vec<_>>()
            );
            let accounts: Vec<Address> = (0..state.accounts.len() as u32)
                .map(|entry| *state.accounts.entry(entry).unwrap().0)
                .collect();
            assert_eq!(
                accounts,
                state.touched_accounts.iter().copied().collect::<Vec<_>>()
            );
        }
    }

    /// The change records ranked_lists groups stably come at nondecreasing indices, one per
    /// slot or account and index.
    #[test]
    fn change_records_come_in_index_order_once_per_key() {
        let mut seed = 0xc0de_u64;
        for case in 0..120 {
            let state = random_block(case, &mut seed);
            let slots = slot_changes(&state);
            assert!(slots.windows(2).all(|pair| pair[0].index <= pair[1].index));
            let mut keys: Vec<_> = slots
                .iter()
                .map(|change| (change.key, change.index))
                .collect();
            keys.sort();
            assert!(keys.windows(2).all(|pair| pair[0] != pair[1]));
            let accounts = account_changes(&state);
            assert!(
                accounts
                    .windows(2)
                    .all(|pair| pair[0].index <= pair[1].index)
            );
            let mut keys: Vec<_> = accounts
                .iter()
                .map(|change| (change.address, change.index))
                .collect();
            keys.sort();
            assert!(keys.windows(2).all(|pair| pair[0] != pair[1]));
        }
    }
}
