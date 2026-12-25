use bytes::Bytes;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{
        AccountInfo, AccountState, AccountUpdate, BlockHash, BlockHeader, BlockNumber, ChainConfig,
        Code, CodeMetadata,
    },
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_storage::{StateView, Store};
use ethrex_vm::{EvmError, PrecompileMoves, VmDatabase, system_contracts::HISTORY_STORAGE_ADDRESS};
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    sync::{
        Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{self, AtomicBool},
    },
};
use tracing::instrument;

/// Per-address overlay applied by [`OverlaidVmDatabase`].
///
/// Each field is independently overridable. `storage_mode` is mutually exclusive
/// per geth semantics: an address picks `Replace` (entire storage replaced; missing
/// slots read zero) or `Diff` (overlay on real storage; missing slots fall through)
/// or `None`.
#[derive(Clone, Debug, Default)]
pub struct StateOverride {
    pub balance: Option<U256>,
    pub nonce: Option<u64>,
    /// Override bytecode together with its precomputed `keccak256(code)` hash.
    pub code: Option<(H256, Code)>,
    pub storage_mode: StorageMode,
    /// `movePrecompileToAddress`: caller of `address` executes the precompile at `target`.
    pub move_precompile_to: Option<Address>,
}

impl StateOverride {
    /// True if this override carries no effective change.
    pub fn is_noop(&self) -> bool {
        !self.has_state_write() && self.move_precompile_to.is_none()
    }

    /// True if this override writes account state: balance, nonce, code or storage.
    /// `movePrecompileToAddress` alone changes precompile dispatch, not state.
    pub fn has_state_write(&self) -> bool {
        self.balance.is_some()
            || self.nonce.is_some()
            || self.code.is_some()
            || self.writes_storage()
    }

    /// True if this override writes the account's storage, by replacing it (an empty `state`
    /// still wipes it) or by setting slots over it. An empty `stateDiff` sets nothing.
    pub fn writes_storage(&self) -> bool {
        matches!(self.storage_mode, StorageMode::Replace(_))
            || matches!(&self.storage_mode, StorageMode::Diff(slots) if !slots.is_empty())
    }

    /// True if only the account's storage trie can tell whether this override leaves it any
    /// storage: a `stateDiff` that sets slots to zero and none to anything else, which may
    /// delete the last ones. A `state` leaves exactly its non-zero slots and a `stateDiff`
    /// with a non-zero slot leaves at least that one, so [`storage_root_after`] is exact in
    /// emptiness for both.
    pub fn might_empty_storage(&self) -> bool {
        matches!(
            &self.storage_mode,
            StorageMode::Diff(slots) if !slots.is_empty() && slots.values().all(U256::is_zero)
        )
    }
}

/// Storage override mode. `Replace` short-circuits inner reads; `Diff` overlays.
#[derive(Clone, Debug, Default)]
pub enum StorageMode {
    #[default]
    None,
    /// Replace storage entirely. Slots not in the map read as zero.
    Replace(BTreeMap<H256, U256>),
    /// Overlay on inner storage. Slots not in the map fall through to the inner DB.
    Diff(BTreeMap<H256, U256>),
}

/// `VmDatabase` decorator that applies a set of [`StateOverride`]s on top of an
/// inner database. Used by RPC simulation paths (`eth_call`, `eth_estimateGas`,
/// `eth_createAccessList`, `debug_traceCall`) to honor geth's State Override Set.
///
/// `base_block_number` is the number of the real header the call is being made against.
/// A Block Override Set may synthesize a header at some other height, and `BLOCKHASH`
/// must not answer from beyond the real one: geth builds its hash function from the real
/// header before applying the overrides and returns zero for any number at or above it
/// (`core/vm.GetHashFn`, `ref.Number.Uint64() <= n`). LEVM's own 256-block window is
/// measured against the *synthetic* number, exactly as geth's `opBlockhash` measures its
/// window against the overridden `BlockNumber`, so this is the second of the two gates
/// geth applies, not a replacement for it.
#[derive(Clone)]
pub struct OverlaidVmDatabase<Inner> {
    inner: Inner,
    overrides: Arc<BTreeMap<Address, StateOverride>>,
    /// Whether `overrides` holds any. Without one, every read but `BLOCKHASH`, which is still
    /// clamped, goes straight to `inner`.
    has_overrides: bool,
    base_block_number: BlockNumber,
}

impl<Inner> OverlaidVmDatabase<Inner> {
    /// `overrides` arrives shared rather than owned: `eth_estimateGas` builds one
    /// overlay per binary-search step, and copying the map — with a storage map inside
    /// every entry — on each of them is pure waste.
    pub fn new(
        inner: Inner,
        overrides: Arc<BTreeMap<Address, StateOverride>>,
        base_block_number: BlockNumber,
    ) -> Self {
        Self {
            inner,
            has_overrides: !overrides.is_empty(),
            overrides,
            base_block_number,
        }
    }

    pub fn inner(&self) -> &Inner {
        &self.inner
    }

    pub fn overrides(&self) -> &BTreeMap<Address, StateOverride> {
        &self.overrides
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for OverlaidVmDatabase<Inner> {
    // The batch methods are deliberately left to their trait defaults, which loop the
    // single-key ones above — the only place the overrides are applied. Forwarding them to
    // the inner database would read straight past the overlay. One consequence to know
    // before wiring them anywhere: the default `get_account_codes_batch` maps a missing
    // hash to `Err`, where `StoreVmDatabase`'s own batch deliberately reports `Ok(None)`.
    // Nothing reaches it today, since the override paths build no `CachingDatabase` and
    // `prefetch_codes` has no callers.
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        if !self.has_overrides {
            return self.inner.get_account_state(address);
        }
        let base = self.inner.get_account_state(address)?;
        let Some(ov) = self.overrides.get(&address) else {
            return Ok(base);
        };
        if ov.is_noop() {
            return Ok(base);
        }
        // Synthesize an account if the address is unknown on chain but the override
        // gives it state. Other overrides keep the account absent, and deliberately:
        //
        // - `movePrecompileToAddress` changes dispatch, not state, so it has no account
        //   to give.
        // - A `state`/`stateDiff`-only override leaves the account absent while
        //   `get_storage_slot` below still answers from the overlay. geth's `SetStorage`
        //   does create a state object, and `StateOverride.Apply` finishes with
        //   `Finalise(false)`, which does not prune it — but that object is `empty()`, and
        //   both clients gate what is observable on emptiness rather than on presence:
        //   geth's `EXTCODEHASH` returns zero for an empty account, and here
        //   `LevmAccount::from(AccountState)` derives `exists` from the state differing
        //   from the default, so synthesizing `AccountState::default()` would not change
        //   what the EVM sees either. Storage is reachable both ways because
        //   `GeneralizedDatabase::get_storage_value` reads through to the database
        //   without consulting `exists`.
        let mut state = match base {
            Some(s) => s,
            None if ov.balance.is_some() || ov.nonce.is_some() || ov.code.is_some() => {
                AccountState::default()
            }
            None => return Ok(None),
        };
        if let Some(b) = ov.balance {
            state.balance = b;
        }
        if let Some(n) = ov.nonce {
            state.nonce = n;
        }
        if let Some((h, _)) = &ov.code {
            state.code_hash = *h;
        }
        // `storage_root` has to follow the storage override, even though no slot read
        // goes through it. `LevmAccount::from` turns it into `has_storage`
        // (`crates/vm/levm/src/account.rs:78`) and folds it into `exists`, and
        // `create_would_collide` reads `has_storage` — so passing the real root through
        // let a `state` override that empties an account still abort a simulated CREATE2
        // on it with `AddressAlreadyOccupied`, while every slot read zero. geth does not:
        // `SetStorage` installs a fresh object built by `NewEmptyStateAccount`, whose
        // `Root` is `EmptyRootHash`, so its collision check sees no storage either.
        //
        // The non-empty answer is a sentinel, never a real root; nothing on this path may
        // commit it or compare it to one. Only its emptiness is ever read.
        state.storage_root = match &ov.storage_mode {
            // No storage override: the account keeps whatever the chain says.
            StorageMode::None => state.storage_root,
            // `state`: a closed world. The account has storage only if this map gives it
            // some, exactly as geth's replacement object does.
            StorageMode::Replace(map) => storage_root_for(map.values().any(|v| !v.is_zero())),
            // `stateDiff`: an overlay. Real storage survives underneath, so the account
            // has storage if it already did or if the overlay adds a non-zero slot.
            StorageMode::Diff(map) => {
                if state.storage_root != *EMPTY_TRIE_HASH {
                    state.storage_root
                } else {
                    storage_root_for(map.values().any(|v| !v.is_zero()))
                }
            }
        };
        Ok(Some(state))
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        if !self.has_overrides {
            return self.inner.get_storage_slot(address, key);
        }
        let Some(ov) = self.overrides.get(&address) else {
            return self.inner.get_storage_slot(address, key);
        };
        match &ov.storage_mode {
            StorageMode::None => self.inner.get_storage_slot(address, key),
            // Replace: missing slots read as zero. Short-circuit; never touch inner.
            StorageMode::Replace(map) => Ok(Some(map.get(&key).copied().unwrap_or_default())),
            // Diff: overlay. Missing slots fall through.
            StorageMode::Diff(map) => match map.get(&key) {
                Some(v) => Ok(Some(*v)),
                None => self.inner.get_storage_slot(address, key),
            },
        }
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        // geth returns zero for BLOCKHASH(n) once n reaches the number of the real
        // header the call is made against, however far ahead a `number` override moved
        // the synthetic block. Clamping at the chain tip instead would answer with real
        // canonical hashes for the blocks between the two.
        if block_number >= self.base_block_number {
            return Ok(H256::zero());
        }
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        // Synthetic-code lookup. The number of overrides per call is small (tens at
        // most), so a linear scan is cheaper than maintaining a parallel map.
        for ov in self.overrides.values() {
            if let Some((h, code)) = &ov.code
                && *h == code_hash
            {
                return Ok(code.clone());
            }
        }
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        for ov in self.overrides.values() {
            if let Some((h, code)) = &ov.code
                && *h == code_hash
            {
                return Ok(CodeMetadata {
                    length: code.len() as u64,
                });
            }
        }
        self.inner.get_code_metadata(code_hash)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        // The overlay holds no bytecode cache of its own, so this is the inner
        // backend's budget. Reporting the trait default instead would have the
        // simulation paths warm against a figure the backend never agreed to.
        self.inner.code_cache_budget_bytes()
    }
}

/// Stand-in `storage_root` for an account that has storage without this layer
/// materialising a trie for it: one the replay wrote to, or one a State Override Set gave
/// slots to.
///
/// **Not a real trie root.** On this path `storage_root` feeds two things downstream:
/// `LevmAccount::has_storage` (`crates/vm/levm/src/account.rs:78`, the EIP-7610
/// create-collision check), which asks only whether the root differs from
/// `EMPTY_TRIE_HASH`; and, less directly, `LevmAccount::exists`
/// (`crates/vm/levm/src/account.rs:83`), via `state == AccountState::default()` — a
/// stale non-empty root can flip `exists` from `false` to `true` for an account with
/// zero nonce, zero balance and no code, changing `EXTCODEHASH` for that account from
/// `0` to `keccak("")`. Both are still fail-closed, and both are effectively
/// unreachable: the `exists` case needs that pre-EIP-161 relic shape. Computing the
/// true root would mean hashing a storage trie for a value nothing on this path needs
/// precisely.
///
/// Never commit this value, and never compare it to a real root — a warning that also
/// covers a case that never produces the sentinel itself: when `removed_storage` is
/// false and the base root is non-empty, `get_account_state` below returns that base
/// root unchanged regardless of `added_storage`. That stale value is just as
/// uncommittable, and worse, in that it looks exactly like a real trie root.
const UNMATERIALISED_STORAGE_ROOT: H256 = H256([0xff; 32]);

/// The `storage_root` to report for an account whose storage this layer knows only as a
/// map: the sentinel when it holds anything, the empty-trie root when it does not. Only
/// the distinction between the two is ever read — see [`UNMATERIALISED_STORAGE_ROOT`].
fn storage_root_for(has_storage: bool) -> H256 {
    if has_storage {
        UNMATERIALISED_STORAGE_ROOT
    } else {
        *EMPTY_TRIE_HASH
    }
}

/// The `storage_root` to report for an account whose root at `base_root` `update` changed,
/// without opening its storage trie: the empty-trie root once `removed_storage` resets it,
/// then [`UNMATERIALISED_STORAGE_ROOT`] if the reset trie is empty and `update` writes a
/// non-zero slot. Exact in emptiness except one way, and that one over-reports a collision,
/// the safe direction: a non-empty base root that `update` empties by zeroing every slot is
/// still reported, as it would take the real trie to tell.
fn storage_root_after(base_root: H256, update: &AccountUpdate) -> H256 {
    let root_after_wipe = if update.removed_storage {
        *EMPTY_TRIE_HASH
    } else {
        base_root
    };
    if root_after_wipe != *EMPTY_TRIE_HASH {
        root_after_wipe
    } else {
        storage_root_for(update.added_storage.values().any(|v| !v.is_zero()))
    }
}

/// `VmDatabase` decorator that layers a finished block replay over the state that replay
/// started from, so the replay can be read as a database.
///
/// `debug_traceCall` with `txIndex`, or against a block whose post-state is not stored,
/// has to rebuild state by re-executing blocks. That replay must not observe a State
/// Override Set: the block's own transactions really happened and have to execute against
/// the state they really saw. Materialising the replay here lets the override decorator
/// sit *above* it, which is geth's ordering — `StateAtTransaction` first,
/// `StateOverride.Apply` second. See [`OverlaidVmDatabase`], the layer that goes on top.
///
/// `updates` come from `Evm::get_state_transitions`, the same value the commit path writes
/// to the trie. Hence the invariant this type owes its callers: a read here must match
/// what a [`StoreVmDatabase`] opened on `apply_account_updates(inner, updates)` returns.
#[derive(Clone)]
pub struct ReplayedVmDatabase<Inner> {
    inner: Inner,
    /// Seeded: the replayed call chooses these addresses.
    updates: Arc<SeededHashMap<Address, AccountUpdate>>,
    /// Bytecode the replay deployed, by code hash: `get_state_transitions` clears the
    /// replay's own `codes` map, so the updates are the only record of it.
    codes: Arc<SeededHashMap<H256, Code>>,
}

impl<Inner> ReplayedVmDatabase<Inner> {
    /// `updates` must carry at most one entry per address, as
    /// `Evm::get_state_transitions` guarantees. A second update for the same address
    /// overwrites the first rather than merging with it; [`Self::extend`] merges.
    pub fn new(inner: Inner, updates: Vec<AccountUpdate>) -> Self {
        let codes = updates
            .iter()
            .filter_map(|update| update.code.as_ref())
            .map(|code| (code.hash, code.clone()))
            .collect();
        Self {
            inner,
            updates: Arc::new(updates.into_iter().map(|u| (u.address, u)).collect()),
            codes: Arc::new(codes),
        }
    }

    /// Layers `updates`, the changes of one more replayed transaction, over those already
    /// held, merging each into its address's entry the way [`SimulationOverlay`] merges
    /// one simulated block into the next. The maps are copied only while another clone of
    /// this database still shares them, so drop the `Evm` built over the previous state
    /// before extending.
    pub fn extend(&mut self, updates: Vec<AccountUpdate>) {
        let merged = Arc::make_mut(&mut self.updates);
        for update in updates {
            if let Some(code) = &update.code {
                Arc::make_mut(&mut self.codes).insert(code.hash, code.clone());
            }
            let entry = merged
                .entry(update.address)
                .or_insert_with(|| AccountUpdate::new(update.address));
            merge_cumulative_update(entry, update);
        }
    }

    /// The merged updates, one per address.
    #[cfg(test)]
    pub(crate) fn updates_vec(&self) -> Vec<AccountUpdate> {
        self.updates.values().cloned().collect()
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for ReplayedVmDatabase<Inner> {
    // Same as `OverlaidVmDatabase`: the batch methods keep their trait defaults so they
    // loop the single-key ones and see the replay, rather than the state it started from.
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let Some(update) = self.updates.get(&address) else {
            return self.inner.get_account_state(address);
        };
        if update.removed {
            return Ok(None);
        }
        let base = self.inner.get_account_state(address)?;
        // `storage_root` feeds `LevmAccount::has_storage` (the EIP-7610 create-collision
        // check) and, less directly, `LevmAccount::exists` — see the caveat on
        // `UNMATERIALISED_STORAGE_ROOT` above. `AccountUpdate` carries no root, so serve
        // one that answers those questions the way the committed state would.
        //
        // Ground truth is `apply_account_updates_from_trie_batch`
        // (`crates/storage/store.rs:2734-2762`): `removed_storage` resets the root to
        // empty, and a non-empty `added_storage` then rebuilds the trie on top of that
        // reset — inserting non-zero values, removing zero ones — and overwrites the
        // root. So the committed root is non-empty exactly when the resulting trie is.
        //
        // One residual over-report is accepted: if the base trie is non-empty and
        // `added_storage` zeroes every slot in it, the true root is empty and this still
        // reports non-empty. Detecting that needs the real trie, which this layer
        // deliberately does not open, and over-reporting a collision is the safe
        // direction to be wrong in.
        let storage_root = |base_root: H256| storage_root_after(base_root, update);
        // No `info` means a storage-only update: the account itself is unchanged, and an
        // `added_storage` entry alone must never bring an absent account into existence.
        let Some(info) = &update.info else {
            return Ok(base.map(|mut state| {
                state.storage_root = storage_root(state.storage_root);
                state
            }));
        };
        let mut state = base.unwrap_or_default();
        state.balance = info.balance;
        state.nonce = info.nonce;
        state.code_hash = info.code_hash;
        state.storage_root = storage_root(state.storage_root);
        Ok(Some(state))
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let Some(update) = self.updates.get(&address) else {
            return self.inner.get_storage_slot(address, key);
        };
        // Closed world, checked ahead of `added_storage`: the commit path never
        // consults `added_storage` for a removed account
        // (`apply_account_updates_from_trie_batch`, `crates/storage/store.rs:2727-2731`,
        // removes the account from the trie and moves on to the next update).
        if update.removed {
            return Ok(Some(U256::zero()));
        }
        if let Some(value) = update.added_storage.get(&key) {
            return Ok(Some(*value));
        }
        // `removed_storage` wipes the storage of a destroyed-then-recreated account,
        // whose `added_storage` above *is* its new storage — this check has to stay
        // below the lookup. A slot the replay did not write reads zero, never the
        // stale trie value.
        if update.removed_storage {
            return Ok(Some(U256::zero()));
        }
        self.inner.get_storage_slot(address, key)
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.codes.get(&code_hash) {
            return Ok(code.clone());
        }
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        if let Some(code) = self.codes.get(&code_hash) {
            return Ok(CodeMetadata {
                length: code.len() as u64,
            });
        }
        self.inner.get_code_metadata(code_hash)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.inner.code_cache_budget_bytes()
    }
}

/// Derive the precompile-dispatch changes a set of overrides implies, in the form LEVM
/// consumes.
///
/// Both halves come from the same map, matching geth's `StateOverride.Apply`: the
/// `movePrecompileToAddress` relocations, and the suppression of **every** overridden
/// address (geth's `delete(precompiles, addr)`), so overriding a precompile address at all
/// takes it out of the active set.
///
/// Validation of the moves themselves — that the source is a precompile, and that the
/// destination is not itself overridden — happens at the RPC layer, where the active fork
/// is known and the failure can be reported as a bad parameter.
pub fn precompile_moves(overrides: &BTreeMap<Address, StateOverride>) -> PrecompileMoves {
    PrecompileMoves::from_parts(
        overrides
            .iter()
            .filter_map(|(source, ov)| ov.move_precompile_to.map(|dest| (*source, dest))),
        overrides.keys().copied(),
    )
}

/// Helper to compute the synthetic code hash for an override `code` blob.
///
/// Exposed so RPC code can build [`StateOverride::code`] without re-importing
/// the crypto crate.
pub fn synthetic_code(bytecode: Bytes) -> (H256, Code) {
    let hash = H256(keccak_hash(bytecode.as_ref()));
    let code = Code::from_bytecode_unchecked(bytecode, hash);
    (hash, code)
}

/// Accumulated state of an `eth_simulateV1` run: everything that changed since
/// the base block, across all simulated blocks executed so far (state
/// overrides materialized as [`AccountUpdate`]s plus each block's execution
/// results). It is the single source of truth for both reads (via
/// [`SimulationVmDatabase`]) and per-block state roots (re-applying
/// `updates_vec()` onto the base block's trie).
#[derive(Clone, Debug, Default)]
pub struct SimulationOverlay {
    /// Cumulative per-address changes, merged with [`Self::merge_update`]. Seeded: the
    /// simulated calls choose these addresses.
    updates: SeededHashMap<Address, AccountUpdate>,
    /// Bytecode for overridden and simulation-deployed accounts, by code hash.
    codes: SeededHashMap<H256, Code>,
    /// Hashes of previously simulated blocks, for `BLOCKHASH`.
    block_hashes: BTreeMap<BlockNumber, BlockHash>,
    /// Height of the base (real) block the simulation runs on.
    base_block_number: BlockNumber,
    /// The storage root each account whose storage the simulation changed has at the
    /// overlay's current state, the empty-trie root for a destroyed one, as recorded by
    /// [`Self::record_storage_root`] after each state-root computation. An update that
    /// changes the account's storage drops its root, stale from then on, until the next
    /// computation records the new one.
    storage_roots: SeededHashMap<Address, H256>,
}

impl SimulationOverlay {
    pub fn new(base_block_number: BlockNumber) -> Self {
        SimulationOverlay {
            base_block_number,
            ..Default::default()
        }
    }

    /// Merge one more [`AccountUpdate`] into the accumulated set, as
    /// [`merge_cumulative_update`] describes.
    pub fn merge_update(&mut self, update: AccountUpdate) {
        self.merge_update_reporting_clear(update);
    }

    /// [`Self::merge_update`], reporting whether it cleared the storage accumulated for the
    /// address: a destruction, a storage reset, or a re-creation over a tombstone. After a
    /// clear the address's storage is exactly the writes merged since.
    pub fn merge_update_reporting_clear(&mut self, update: AccountUpdate) -> bool {
        if let (Some(info), Some(code)) = (&update.info, &update.code) {
            self.codes.insert(info.code_hash, code.clone());
        }
        if update.removed || update.removed_storage || !update.added_storage.is_empty() {
            self.storage_roots.remove(&update.address);
        }
        let entry = self
            .updates
            .entry(update.address)
            .or_insert_with(|| AccountUpdate::new(update.address));
        merge_cumulative_update(entry, update)
    }

    /// Snapshot of the cumulative updates, one per address in no particular order, for
    /// state-root computation against the base block's trie.
    pub fn updates_vec(&self) -> Vec<AccountUpdate> {
        self.updates.values().cloned().collect()
    }

    /// Record a finalized simulated block's hash so later blocks resolve it
    /// via `BLOCKHASH`.
    pub fn insert_block_hash(&mut self, number: BlockNumber, hash: BlockHash) {
        self.block_hashes.insert(number, hash);
    }

    pub fn block_hash(&self, number: BlockNumber) -> Option<BlockHash> {
        self.block_hashes.get(&number).copied()
    }

    pub fn get_update(&self, address: &Address) -> Option<&AccountUpdate> {
        self.updates.get(address)
    }

    /// Records `storage_root`, computed from the state the merged updates give, as the
    /// storage root of `address` from now on, until an update changes its storage.
    pub fn record_storage_root(&mut self, address: Address, storage_root: H256) {
        self.storage_roots.insert(address, storage_root);
    }

    /// The storage root last recorded for `address`, if any.
    pub fn storage_root(&self, address: &Address) -> Option<H256> {
        self.storage_roots.get(address).copied()
    }
}

/// Folds `update` into `entry`, everything merged for the same address so far, and
/// reports whether it cleared the storage accumulated there: a destruction, a storage
/// reset, or a re-creation over a tombstone. After a clear the address's storage is
/// exactly the writes merged since.
///
/// The result is the state the commit path (`apply_account_updates_from_trie_batch`,
/// `collapse_account_updates_to_flat`) reaches applying the same updates in order:
/// - A `removed` update deletes the account whatever else it carries. LEVM emits the
///   emptied account's `info` and empty `code` along with `removed` for a pre-Cancun
///   `SELFDESTRUCT` or an account left empty, and the commit path ignores both.
/// - Any later update re-creates the account, starting from an empty account without
///   storage. The entry cannot keep `removed: true`, which the commit path would also
///   apply as a deletion, so it becomes `removed_storage: true` with the empty account's
///   `info` until an update sets its own.
///
/// [`AccountUpdate::merge`] is not usable here: it neither clears accumulated
/// `added_storage` on an incoming `removed`/`removed_storage` nor handles re-creation
/// over a destroyed account.
fn merge_cumulative_update(entry: &mut AccountUpdate, update: AccountUpdate) -> bool {
    if update.removed {
        *entry = AccountUpdate::removed(update.address);
        return true;
    }
    let mut cleared = false;
    if entry.removed {
        entry.removed = false;
        entry.removed_storage = true;
        entry.added_storage.clear();
        entry.info = Some(AccountInfo::default());
        cleared = true;
    }
    if update.removed_storage {
        entry.added_storage.clear();
        entry.removed_storage = true;
        cleared = true;
    }
    if let Some(info) = update.info {
        entry.info = Some(info);
    }
    if let Some(code) = update.code {
        entry.code = Some(code);
    }
    entry.added_storage.extend(update.added_storage);
    cleared
}

/// A [`SimulationOverlay`] that a simulation changes between blocks while the databases built
/// over it, and the EVMs over those, stay alive.
///
/// It also notes reads whose answer depends on the hash of a simulated block that is not known
/// yet. A simulation may run a block before it has its parent's hash, and has to run it again
/// if the block looked.
#[derive(Debug, Default)]
pub struct SharedSimulationOverlay {
    overlay: RwLock<SimulationOverlay>,
    unknown_hash_read: AtomicBool,
}

impl From<SimulationOverlay> for SharedSimulationOverlay {
    fn from(overlay: SimulationOverlay) -> Self {
        Self {
            overlay: RwLock::new(overlay),
            unknown_hash_read: AtomicBool::new(false),
        }
    }
}

impl SharedSimulationOverlay {
    pub fn read(&self) -> Result<RwLockReadGuard<'_, SimulationOverlay>, EvmError> {
        self.overlay
            .read()
            .map_err(|_| EvmError::Internal("Simulation overlay lock was poisoned".to_string()))
    }

    pub fn write(&self) -> Result<RwLockWriteGuard<'_, SimulationOverlay>, EvmError> {
        self.overlay
            .write()
            .map_err(|_| EvmError::Internal("Simulation overlay lock was poisoned".to_string()))
    }

    /// Whether, since the last call, a database over this overlay was asked for the hash of a
    /// simulated block it does not have, through `BLOCKHASH`, or for any slot of the EIP-2935
    /// contract, which is where such a hash would be.
    pub fn take_unknown_hash_read(&self) -> bool {
        self.unknown_hash_read
            .swap(false, atomic::Ordering::Relaxed)
    }

    fn note_unknown_hash_read(&self) {
        self.unknown_hash_read
            .store(true, atomic::Ordering::Relaxed);
    }
}

/// `VmDatabase` for `eth_simulateV1` block chains: reads go through the
/// cumulative [`SimulationOverlay`] first and fall back to the inner database,
/// which is opened at the base (real) block. This is how simulated block N+1
/// observes block N's execution results without committing anything.
#[derive(Clone)]
pub struct SimulationVmDatabase<Inner> {
    inner: Inner,
    overlay: Arc<SharedSimulationOverlay>,
}

impl<Inner> SimulationVmDatabase<Inner> {
    pub fn new(inner: Inner, overlay: Arc<SharedSimulationOverlay>) -> Self {
        Self { inner, overlay }
    }
}

impl<Inner: VmDatabase + Clone> SimulationVmDatabase<Inner> {
    /// Whether the storage root this database gives `address` is empty exactly when its
    /// storage is. It is not when there is no root recorded for it and the only slots written
    /// to storage it had in the base state were set to zero (see [`storage_root_after`]).
    pub fn knows_whether_storage_is_empty(&self, address: Address) -> Result<bool, EvmError> {
        let overlay = self.overlay.read()?;
        let Some(update) = overlay.get_update(&address) else {
            return Ok(true);
        };
        if overlay.storage_root(&address).is_some()
            || update.removed
            || update.removed_storage
            || update.added_storage.is_empty()
            || update.added_storage.values().any(|value| !value.is_zero())
        {
            return Ok(true);
        }
        let base = self.inner.get_account_state(address)?;
        Ok(base.is_none_or(|state| state.storage_root == *EMPTY_TRIE_HASH))
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for SimulationVmDatabase<Inner> {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let overlay = self.overlay.read()?;
        let Some(update) = overlay.get_update(&address) else {
            return self.inner.get_account_state(address);
        };
        if update.removed {
            return Ok(None);
        }
        let base = self.inner.get_account_state(address)?;
        // No slot read goes through `storage_root`, but LEVM turns it into
        // `LevmAccount::has_storage`, which the EIP-7610 create-collision check reads, and
        // into `LevmAccount::exists`. So it has to be empty exactly when the storage at the
        // simulated state is: the root recorded by the last state-root computation, or, when
        // none is or an override changed the storage since, the base root after the
        // cumulative update. The latter is not exact for storage emptied slot by slot, so an
        // override that may do that takes a root step of its own before any read (see
        // [`StateOverride::might_empty_storage`]).
        let storage_root = |base_root: H256| {
            overlay
                .storage_root(&address)
                .unwrap_or_else(|| storage_root_after(base_root, update))
        };
        let Some(info) = &update.info else {
            // Storage-only change: the account keeps the base's identity. Storage alone
            // brings an absent account into the state, as the commit path inserts it, though
            // only storage tells it apart from an absent one.
            return Ok(match base {
                Some(mut state) => {
                    state.storage_root = storage_root(state.storage_root);
                    Some(state)
                }
                None => {
                    let storage_root = storage_root(*EMPTY_TRIE_HASH);
                    (storage_root != *EMPTY_TRIE_HASH).then(|| AccountState {
                        storage_root,
                        ..Default::default()
                    })
                }
            });
        };
        // `info` is the full final state of the account (LEVM emits complete
        // `AccountInfo`s), so it replaces the base wholesale.
        let mut state = base.unwrap_or_default();
        state.balance = info.balance;
        state.nonce = info.nonce;
        state.code_hash = info.code_hash;
        state.storage_root = storage_root(state.storage_root);
        Ok(Some(state))
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        if address == HISTORY_STORAGE_ADDRESS.address {
            self.overlay.note_unknown_hash_read();
        }
        let overlay = self.overlay.read()?;
        let Some(update) = overlay.get_update(&address) else {
            return self.inner.get_storage_slot(address, key);
        };
        if let Some(value) = update.added_storage.get(&key) {
            return Ok(Some(*value));
        }
        if update.removed || update.removed_storage {
            // Storage was cleared; slots not re-written read zero.
            return Ok(Some(U256::zero()));
        }
        self.inner.get_storage_slot(address, key)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        let overlay = self.overlay.read()?;
        if let Some(hash) = overlay.block_hash(block_number) {
            return Ok(hash);
        }
        if block_number <= overlay.base_block_number {
            return self.inner.get_block_hash(block_number);
        }
        // Past the head and not simulated (e.g. a gap the caller didn't fill):
        // zero, mirroring OverlaidVmDatabase. A simulated block whose hash is not
        // known yet reads zero as well, and has to be noted.
        self.overlay.note_unknown_hash_read();
        Ok(H256::zero())
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.overlay.read()?.codes.get(&code_hash) {
            return Ok(code.clone());
        }
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        if let Some(code) = self.overlay.read()?.codes.get(&code_hash) {
            return Ok(CodeMetadata {
                length: code.len() as u64,
            });
        }
        self.inner.get_code_metadata(code_hash)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        // Same as `OverlaidVmDatabase`: this layer holds no bytecode cache, so the
        // budget is the inner backend's. Nothing reads it on the simulation path yet;
        // this keeps the fourth wrapper consistent with the other three, so a future
        // bounded warm cannot silently get the 64 MiB trait default here — which would
        // override an inner backend reporting zero to stop warming.
        self.inner.code_cache_budget_bytes()
    }
}

#[derive(Clone, Copy)]
struct AccountStateCacheEntry {
    state: AccountState,
    hashed_address: H256,
}

/// Seeded: executing transactions choose these addresses.
type AccountStateCache = SeededHashMap<Address, Option<AccountStateCacheEntry>>;

#[derive(Clone)]
pub struct StoreVmDatabase {
    pub store: Store,
    pub block_hash: BlockHash,
    // Used to store known block hashes during execution as we look them up when executing BLOCKHASH opcode
    // We will also pre-load this when executing blocks in batches, as we will only add the blocks at the end
    // and may need to access hashes of blocks previously executed in the batch
    pub block_hash_cache: Arc<Mutex<BTreeMap<BlockNumber, BlockHash>>>,
    /// Memoized account states and hashed addresses for storage reads.
    /// This avoids repeated state-trie account decodes when reading many slots
    /// from the same account during execution.
    account_state_cache: Arc<RwLock<AccountStateCache>>,
    pub state_root: H256,
    /// The committed state that single account and slot reads go through, when built by
    /// [`Self::new_with_state_view`]. A view of the head's state shares its snapshot and
    /// its cached reads with every other view of it; the accounts read through it are
    /// also kept in `account_state_cache`, so a slot read never reads its account again.
    state_view: Option<Arc<StateView>>,
}

impl StoreVmDatabase {
    pub fn new(store: Store, block_header: BlockHeader) -> Result<Self, EvmError> {
        // If we don't have the state for the base, we want to fail in a clear way
        // instead of eventually erroring due to one of the several errors that may
        // happen as a result of executing from the wrong state
        // This lets one easily tell apart an inconsistent state from a syncing issue
        if !store
            .has_state_root(block_header.state_root)
            .map_err(|e| EvmError::DB(e.to_string()))?
        {
            return Err(EvmError::MissingState(format!(
                "state root missing for block {} (state_root {:#x})",
                block_header.number, block_header.state_root
            )));
        }
        let block_hash = block_header.hash();
        let mut block_hash_cache = BTreeMap::new();
        block_hash_cache.insert(block_header.number, block_hash);
        if block_header.number > 0 {
            block_hash_cache.insert(block_header.number - 1, block_header.parent_hash);
        }
        Ok(StoreVmDatabase {
            store,
            block_hash,
            block_hash_cache: Arc::new(Mutex::new(block_hash_cache)),
            account_state_cache: Arc::new(RwLock::new(AccountStateCache::default())),
            state_root: block_header.state_root,
            state_view: None,
        })
    }

    pub fn new_with_block_hash_cache(
        store: Store,
        block_header: BlockHeader,
        mut block_hash_cache: BTreeMap<BlockNumber, BlockHash>,
    ) -> Result<Self, EvmError> {
        // Fail clearly if prestate is missing. See `StoreVmDatabase::new` for details on why we want this
        if !store
            .has_state_root(block_header.state_root)
            .map_err(|e| EvmError::DB(e.to_string()))?
        {
            return Err(EvmError::MissingState(format!(
                "state root missing for block {} (state_root {:#x})",
                block_header.number, block_header.state_root
            )));
        }
        let block_hash = block_header.hash();
        block_hash_cache
            .entry(block_header.number)
            .or_insert(block_hash);
        if block_header.number > 0 {
            block_hash_cache
                .entry(block_header.number - 1)
                .or_insert(block_header.parent_hash);
        }
        Ok(StoreVmDatabase {
            store,
            block_hash,
            block_hash_cache: Arc::new(Mutex::new(block_hash_cache)),
            account_state_cache: Arc::new(RwLock::new(AccountStateCache::default())),
            state_root: block_header.state_root,
            state_view: None,
        })
    }

    /// Build a `StoreVmDatabase` for a given `store` without checking that the
    /// state root exists.  For testing only — the test may not have a real
    /// state but still needs to exercise the code-read path.
    #[cfg(any(test, feature = "testing"))]
    pub fn new_for_test(store: Store) -> Self {
        StoreVmDatabase {
            store,
            block_hash: H256::zero(),
            block_hash_cache: Arc::new(Mutex::new(BTreeMap::new())),
            account_state_cache: Arc::new(RwLock::new(AccountStateCache::default())),
            state_root: H256::zero(),
            state_view: None,
        }
    }

    /// [`Self::new`] for a read-only simulation, such as an RPC call, whose single account
    /// and slot reads go through [`Store::state_view`]: against the head's state they reuse
    /// the snapshot and the reads every other view of the head shares. Only committed
    /// state is read through it, since the EVM keeps the state it changes to itself.
    ///
    /// Falls back to [`Self::new`] when no view opens, which is also where a missing state
    /// is reported.
    pub fn new_with_state_view(store: Store, block_header: BlockHeader) -> Result<Self, EvmError> {
        Self::new_with_state_view_ref(store, &block_header)
    }

    /// Reference-taking variant of [`Self::new_with_state_view`] so read-only callers
    /// (e.g. `eth_call`) do not clone the 550+ byte [`BlockHeader`] on every request.
    pub fn new_with_state_view_ref(
        store: Store,
        block_header: &BlockHeader,
    ) -> Result<Self, EvmError> {
        let Some(view) = store
            .state_view(block_header.state_root)
            .map_err(|e| EvmError::DB(e.to_string()))?
        else {
            return Self::new(store, block_header.clone());
        };
        let block_hash = block_header.hash();
        let mut block_hash_cache = BTreeMap::new();
        block_hash_cache.insert(block_header.number, block_hash);
        if block_header.number > 0 {
            block_hash_cache.insert(block_header.number - 1, block_header.parent_hash);
        }
        Ok(StoreVmDatabase {
            store,
            block_hash,
            block_hash_cache: Arc::new(Mutex::new(block_hash_cache)),
            account_state_cache: Arc::new(RwLock::new(AccountStateCache::default())),
            state_root: block_header.state_root,
            state_view: Some(Arc::new(view)),
        })
    }

    /// Builds a [`StoreVmDatabase`] backed by an already-pinned [`StateView`] for
    /// `block_header.state_root`, allowing callers to share the exact same database snapshot
    /// and trie-layer cache with sibling pipeline stages (e.g. merkleization).
    pub fn from_state_view(
        store: Store,
        block_header: BlockHeader,
        state_view: Arc<StateView>,
    ) -> Self {
        let state_root = state_view.state_root();
        let block_hash = block_header.hash();
        let mut block_hash_cache = BTreeMap::new();
        block_hash_cache.insert(block_header.number, block_hash);
        if block_header.number > 0 {
            block_hash_cache.insert(block_header.number - 1, block_header.parent_hash);
        }
        StoreVmDatabase {
            store,
            block_hash,
            block_hash_cache: Arc::new(Mutex::new(block_hash_cache)),
            account_state_cache: Arc::new(RwLock::new(AccountStateCache::default())),
            state_root,
            state_view: Some(state_view),
        }
    }

    /// [`Self::new`] backed by a caller-private pinned [`StateView`] (see
    /// [`Store::unshared_state_view`]): point reads, rooted reads, and batch reads all read
    /// from one consistent database snapshot and trie-layer cache without touching the shared
    /// RPC `HeadStateReads` locks, so a concurrent commit or reorg can never expose newer state
    /// if an upper flat cache evicts a key or ends its epoch.
    ///
    /// Falls back to [`Self::new`] when no view opens, which is also where a missing state
    /// is reported.
    pub fn new_with_unshared_state_view(
        store: Store,
        block_header: BlockHeader,
    ) -> Result<Self, EvmError> {
        let Some(view) = store
            .unshared_state_view(block_header.state_root)
            .map_err(|e| EvmError::DB(e.to_string()))?
        else {
            return Self::new(store, block_header);
        };
        Ok(Self::from_state_view(store, block_header, Arc::new(view)))
    }

    /// [`Self::new_with_block_hash_cache`] whose single account and slot reads go through
    /// the shared view of `block_header`'s state when that is the head's or a recent
    /// head's (see [`Store::shared_state_view`]), reusing the reads every other view of it
    /// made. Any other state is read as [`Self::new_with_block_hash_cache`] reads it,
    /// without opening a view.
    pub fn new_with_shared_state_and_block_hash_cache(
        store: Store,
        block_header: BlockHeader,
        mut block_hash_cache: BTreeMap<BlockNumber, BlockHash>,
    ) -> Result<Self, EvmError> {
        let Some(view) = store
            .shared_state_view(block_header.state_root)
            .map_err(|e| EvmError::DB(e.to_string()))?
        else {
            return Self::new_with_block_hash_cache(store, block_header, block_hash_cache);
        };
        let block_hash = block_header.hash();
        block_hash_cache
            .entry(block_header.number)
            .or_insert(block_hash);
        if block_header.number > 0 {
            block_hash_cache
                .entry(block_header.number - 1)
                .or_insert(block_header.parent_hash);
        }
        Ok(StoreVmDatabase {
            store,
            block_hash,
            block_hash_cache: Arc::new(Mutex::new(block_hash_cache)),
            account_state_cache: Arc::new(RwLock::new(AccountStateCache::default())),
            state_root: block_header.state_root,
            state_view: Some(Arc::new(view)),
        })
    }

    /// The view this database reads its state through, when it was built with one.
    pub fn state_view(&self) -> Option<&Arc<StateView>> {
        self.state_view.as_ref()
    }

    fn get_cached_account_state_entry(
        &self,
        address: Address,
    ) -> Result<Option<AccountStateCacheEntry>, EvmError> {
        if let Some(entry) = self
            .account_state_cache
            .read()
            .map_err(|_| EvmError::Internal("LockError".to_string()))?
            .get(&address)
            .copied()
        {
            return Ok(entry);
        }

        let loaded = match &self.state_view {
            Some(view) => view.account_state(address),
            None => self
                .store
                .get_account_state_by_root(self.state_root, address),
        }
        .map_err(|e| EvmError::DB(e.to_string()))?;
        let cached = loaded.map(|state| AccountStateCacheEntry {
            state,
            hashed_address: H256::from(keccak_hash(address.to_fixed_bytes())),
        });
        self.account_state_cache
            .write()
            .map_err(|_| EvmError::Internal("LockError".to_string()))?
            .insert(address, cached);
        Ok(cached)
    }

    #[instrument(
        level = "trace",
        name = "Account read batch",
        skip_all,
        fields(namespace = "block_execution", n = addresses.len())
    )]
    fn get_account_states_batch_inner(
        &self,
        addresses: &[Address],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<AccountStateCacheEntry>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        // Split into cached / uncached so the rocksdb multi_get only fires for
        // addresses we haven't memoized yet on this StoreVmDatabase.
        let mut results: Vec<Option<AccountStateCacheEntry>> = vec![None; addresses.len()];
        let mut miss_idx: Vec<usize> = Vec::new();
        let mut miss_addrs: Vec<Address> = Vec::new();
        {
            let cache = self
                .account_state_cache
                .read()
                .map_err(|_| EvmError::Internal("LockError".to_string()))?;
            for (i, addr) in addresses.iter().enumerate() {
                match cache.get(addr) {
                    Some(Some(entry)) => results[i] = Some(*entry),
                    Some(None) => results[i] = None,
                    None => {
                        miss_idx.push(i);
                        miss_addrs.push(*addr);
                    }
                }
            }
        }

        if miss_addrs.is_empty() {
            return Ok((results, BatchReadCounts::ZERO));
        }

        let (fetched, store_reads) = if let Some(view) = &self.state_view {
            view.account_states_batch(&miss_addrs, measure_io)
                .map_err(|e| EvmError::DB(e.to_string()))?
        } else if measure_io {
            self.store
                .get_account_states_batch_by_root_counted(self.state_root, &miss_addrs)
                .map_err(|e| EvmError::DB(e.to_string()))?
        } else {
            (
                self.store
                    .get_account_states_batch_by_root(self.state_root, &miss_addrs)
                    .map_err(|e| EvmError::DB(e.to_string()))?,
                BatchReadCounts::ZERO,
            )
        };

        // Populate the per-DB cache and assemble results. `insert` (vs `or_insert`)
        // is intentional: `state_root` is fixed for this `StoreVmDatabase`, so a
        // concurrent populator can only have written the same value for the same
        // address — overwriting is a no-op, and the unconditional insert avoids
        // the extra `entry`-API lookup.
        let mut cache = self
            .account_state_cache
            .write()
            .map_err(|_| EvmError::Internal("LockError".to_string()))?;
        for ((slot, addr), state) in miss_idx.iter().zip(miss_addrs.iter()).zip(fetched) {
            let cached = state.map(|state| AccountStateCacheEntry {
                state,
                hashed_address: H256::from(keccak_hash(addr.to_fixed_bytes())),
            });
            cache.insert(*addr, cached);
            results[*slot] = cached;
        }

        Ok((results, store_reads))
    }

    #[instrument(
        level = "trace",
        name = "Storage read batch",
        skip_all,
        fields(namespace = "block_execution", n = keys.len())
    )]
    fn get_storage_slots_batch_inner(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        if keys.is_empty() {
            return Ok((Vec::new(), BatchReadCounts::ZERO));
        }

        // Resolve the account state (hashed address + storage root) for each
        // distinct address. Collect uncached addresses and resolve them in a
        // single batched multi-get instead of serial per-address reads. Slots for
        // a non-existent account resolve to `None`, exactly as the single-get
        // path returns `None` when the account entry is missing.
        let mut entries = AccountStateCache::default();
        let mut miss_addrs: Vec<Address> = Vec::new();
        {
            let cache = self
                .account_state_cache
                .read()
                .map_err(|_| EvmError::Internal("LockError".to_string()))?;
            for &(addr, _) in keys {
                if let std::collections::hash_map::Entry::Vacant(slot) = entries.entry(addr) {
                    if let Some(&cached) = cache.get(&addr) {
                        slot.insert(cached);
                    } else {
                        slot.insert(None);
                        miss_addrs.push(addr);
                    }
                }
            }
        }
        let mut store_reads = BatchReadCounts::ZERO;
        if !miss_addrs.is_empty() {
            let (_, acct_reads) = self.get_account_states_batch_inner(&miss_addrs, measure_io)?;
            store_reads = store_reads.merge(acct_reads);
            let cache = self
                .account_state_cache
                .read()
                .map_err(|_| EvmError::Internal("LockError".to_string()))?;
            for addr in miss_addrs {
                if let Some(&cached) = cache.get(&addr) {
                    entries.insert(addr, cached);
                }
            }
        }

        // Build the store-batch input for slots whose account exists, remembering
        // the original index so results can be scattered back in input order.
        let mut results: Vec<Option<U256>> = vec![None; keys.len()];
        let mut batch_idx: Vec<usize> = Vec::with_capacity(keys.len());
        let mut batch: Vec<(H256, H256, H256)> = Vec::with_capacity(keys.len());
        for (i, &(addr, key)) in keys.iter().enumerate() {
            if let Some(Some(entry)) = entries.get(&addr) {
                batch_idx.push(i);
                batch.push((entry.hashed_address, entry.state.storage_root, key));
            }
        }

        if batch.is_empty() {
            return Ok((results, store_reads));
        }

        let (fetched, slot_reads) = if let Some(view) = &self.state_view {
            view.storage_values_batch(&batch, measure_io)
                .map_err(|e| EvmError::DB(e.to_string()))?
        } else if measure_io {
            self.store
                .get_storage_values_batch_by_root_counted(self.state_root, &batch)
                .map_err(|e| EvmError::DB(e.to_string()))?
        } else {
            (
                self.store
                    .get_storage_values_batch_by_root(self.state_root, &batch)
                    .map_err(|e| EvmError::DB(e.to_string()))?,
                BatchReadCounts::ZERO,
            )
        };
        store_reads = store_reads.merge(slot_reads);
        for (i, value) in batch_idx.into_iter().zip(fetched) {
            results[i] = value;
        }

        Ok((results, store_reads))
    }

    #[instrument(
        level = "trace",
        name = "Account codes batch read",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn get_account_codes_batch_inner(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        // The empty hash is answered here rather than sent to the store, matching
        // `get_account_code`, so a batch containing EOAs does not fault on it.
        let to_read: Vec<H256> = code_hashes
            .iter()
            .copied()
            .filter(|h| *h != *EMPTY_KECCAK_HASH)
            .collect();
        let (read, counts) = if measure_io {
            self.store
                .get_account_codes_batch_counted(&to_read)
                .map_err(|e| EvmError::DB(e.to_string()))?
        } else {
            (
                self.store
                    .get_account_codes_batch(&to_read)
                    .map_err(|e| EvmError::DB(e.to_string()))?,
                BatchReadCounts::ZERO,
            )
        };

        let mut by_hash: SeededHashMap<H256, Code> = Default::default();
        for (hash, code) in to_read.iter().zip(read) {
            if let Some(code) = code {
                by_hash.insert(*hash, code);
            }
        }

        let codes = code_hashes
            .iter()
            .map(|h| {
                if *h == *EMPTY_KECCAK_HASH {
                    Some(Code::default())
                } else {
                    by_hash.get(h).cloned()
                }
            })
            .collect();
        Ok((codes, counts))
    }
}

impl VmDatabase for StoreVmDatabase {
    fn code_cache_budget_bytes(&self) -> u64 {
        self.store.code_cache_budget_bytes()
    }

    #[instrument(
        level = "trace",
        name = "Account read",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        Ok(self
            .get_cached_account_state_entry(address)?
            .map(|entry| entry.state))
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<ethrex_vm::VmAccountStateWithRootHint, EvmError> {
        Ok(match self.get_cached_account_state_entry(address)? {
            Some(entry) => (
                Some(entry.state),
                Some((entry.state.storage_root, Some(entry.hashed_address))),
            ),
            None => (None, Some((*EMPTY_TRIE_HASH, None))),
        })
    }

    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Option<AccountState>>, EvmError> {
        self.get_account_states_batch_inner(addresses, false)
            .map(|(entries, _)| entries.into_iter().map(|e| e.map(|x| x.state)).collect())
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<ethrex_vm::VmAccountStateWithRootHint>, EvmError> {
        self.get_account_states_batch_inner(addresses, false)
            .map(|(entries, _)| {
                entries
                    .into_iter()
                    .map(|e| match e {
                        Some(x) => (
                            Some(x.state),
                            Some((x.state.storage_root, Some(x.hashed_address))),
                        ),
                        None => (None, Some((*EMPTY_TRIE_HASH, None))),
                    })
                    .collect()
            })
    }

    fn get_account_states_batch_counted(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<Option<AccountState>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        self.get_account_states_batch_inner(addresses, true)
            .map(|(entries, counts)| {
                (
                    entries.into_iter().map(|e| e.map(|x| x.state)).collect(),
                    counts,
                )
            })
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<ethrex_vm::VmAccountStateWithRootHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        self.get_account_states_batch_inner(addresses, true)
            .map(|(entries, counts)| {
                (
                    entries
                        .into_iter()
                        .map(|e| match e {
                            Some(x) => (
                                Some(x.state),
                                Some((x.state.storage_root, Some(x.hashed_address))),
                            ),
                            None => (None, Some((*EMPTY_TRIE_HASH, None))),
                        })
                        .collect(),
                    counts,
                )
            })
    }

    #[instrument(
        level = "trace",
        name = "Storage read",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let Some(entry) = self.get_cached_account_state_entry(address)? else {
            return Ok(None);
        };
        if let Some(view) = &self.state_view {
            return view
                .storage_at_with_root(address, entry.hashed_address, entry.state.storage_root, key)
                .map_err(|e| EvmError::DB(e.to_string()));
        }
        self.store
            .get_storage_at_root_with_known_storage_root(
                self.state_root,
                entry.hashed_address,
                entry.state.storage_root,
                key,
            )
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    /// Reads the slot with the storage root the caller holds for the account, through the
    /// same pinned view or store read the account lookup in [`Self::get_storage_slot`] leads to,
    /// without that lookup. An empty root holds no slot, as the store itself answers for it.
    fn get_storage_slot_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<Option<U256>, EvmError> {
        if storage_root == *EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let hashed_address =
            hashed_address.unwrap_or_else(|| H256::from(keccak_hash(address.to_fixed_bytes())));
        if let Some(view) = &self.state_view {
            return view
                .storage_at_with_root(address, hashed_address, storage_root, key)
                .map_err(|e| EvmError::DB(e.to_string()));
        }
        self.store
            .get_storage_at_root_with_known_storage_root(
                self.state_root,
                hashed_address,
                storage_root,
                key,
            )
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.store.peek_account_code(code_hash)
    }

    fn state_root_provenance(&self) -> ethrex_vm::backends::StateRootProvenance {
        match &self.state_view {
            Some(view) => ethrex_vm::backends::StateRootProvenance::Pinned(view.state_root()),
            None => ethrex_vm::backends::StateRootProvenance::Live(self.state_root),
        }
    }

    fn get_storage_slots_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<Option<U256>>, EvmError> {
        self.get_storage_slots_batch_inner(keys, false)
            .map(|(values, _)| values)
    }

    fn get_storage_slots_batch_counted(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<
        (
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        self.get_storage_slots_batch_inner(keys, true)
    }

    fn supports_ira_read_arena(&self) -> bool {
        self.state_view
            .as_ref()
            .is_some_and(|v| v.supports_ira_read_arena())
    }

    fn ira_arena_recommended(&self) -> bool {
        self.state_view
            .as_ref()
            .is_some_and(|v| v.ira_arena_recommended())
    }

    fn prepare_ira_primary(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, EvmError> {
        let Some(view) = &self.state_view else {
            return Ok(ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO);
        };
        view.prepare_ira_primary(accounts, slots, cancel)
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn prepare_ira_from_bal(
        &self,
        bal: &ethrex_common::types::block_access_list::BlockAccessList,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, EvmError> {
        let Some(view) = &self.state_view else {
            return Ok(false);
        };
        view.prepare_ira_from_bal(bal, cancel)
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    #[allow(clippy::type_complexity)]
    fn get_mixed_state_batch_counted_with_root_hints(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        measure_io: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        Option<(
            Vec<ethrex_vm::VmAccountStateWithRootHint>,
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        )>,
        EvmError,
    > {
        let Some(view) = &self.state_view else {
            return Ok(None);
        };
        let Some((fetched_accts, fetched_slots, counts)) = view
            .mixed_state_batch(accounts, slots, measure_io, cancel)
            .map_err(|e| EvmError::DB(e.to_string()))?
        else {
            return Ok(None);
        };
        let mut out_accts = Vec::with_capacity(accounts.len());
        if !accounts.is_empty() {
            let mut cache = self
                .account_state_cache
                .write()
                .map_err(|_| EvmError::Custom("LockError".to_string()))?;
            for (&addr, state_opt) in accounts.iter().zip(fetched_accts) {
                let cached = state_opt.map(|state| AccountStateCacheEntry {
                    state,
                    hashed_address: H256::from(keccak_hash(addr.to_fixed_bytes())),
                });
                cache.insert(addr, cached);
                let hint = match cached {
                    Some(e) => Some((e.state.storage_root, Some(e.hashed_address))),
                    None => Some((*EMPTY_TRIE_HASH, None)),
                };
                out_accts.push((cached.map(|e| e.state), hint));
            }
        }
        Ok(Some((out_accts, fetched_slots, counts)))
    }

    fn cancel_ira_arena(&self) {
        if let Some(view) = &self.state_view {
            view.cancel_ira_arena();
        }
    }

    fn is_ira_arena_cancelled(&self) -> bool {
        self.state_view
            .as_ref()
            .is_some_and(|v| v.is_ira_arena_cancelled())
    }

    #[instrument(
        level = "trace",
        name = "Block hash read",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        let mut block_hash_cache = self
            .block_hash_cache
            .lock()
            .map_err(|_| EvmError::Internal("LockError".to_string()))?;
        // Check if we have it cached
        if let Some(block_hash) = block_hash_cache.get(&block_number) {
            return Ok(*block_hash);
        }
        // Walk the immutable parent-hash chain starting from the closest cached ancestor above
        // `block_number` (falling back to `self.block_hash`). Unlike querying the mutable
        // canonical table, this cannot race with a concurrent FCU reorg and is therefore 100%
        // deterministic for any given `self.block_hash` (including pre-slot mempool warming).
        // A small process-wide cache of immutable `hash -> (number, parent_hash)` links avoids
        // repeating RocksDB header reads/RLP decodes across consecutive blocks.
        static IMMUTABLE_PARENT_CACHE: std::sync::OnceLock<
            Mutex<rustc_hash::FxHashMap<H256, (u64, H256)>>,
        > = std::sync::OnceLock::new();
        const MAX_PARENT_CACHE_ENTRIES: usize = 4_096;
        let parent_cache = IMMUTABLE_PARENT_CACHE.get_or_init(|| Mutex::new(Default::default()));

        let mut cursor = block_hash_cache
            .iter()
            .find_map(|(key, hash)| (*key > block_number).then_some(*hash))
            .unwrap_or(self.block_hash);
        loop {
            let cached_link = parent_cache
                .lock()
                .ok()
                .and_then(|c| c.get(&cursor).copied());
            let (cur_number, parent_hash) = if let Some(link) = cached_link {
                link
            } else {
                match self
                    .store
                    .get_block_header_by_hash(cursor)
                    .map_err(|e| EvmError::DB(e.to_string()))?
                {
                    Some(header) => {
                        let link = (header.number, header.parent_hash);
                        if let Ok(mut c) = parent_cache.lock() {
                            if c.len() >= MAX_PARENT_CACHE_ENTRIES {
                                c.clear();
                            }
                            c.insert(cursor, link);
                        }
                        link
                    }
                    None => break,
                }
            };
            block_hash_cache.insert(cur_number, cursor);
            match cur_number.cmp(&block_number) {
                Ordering::Greater => {
                    if cur_number == 0 {
                        break;
                    }
                    cursor = parent_hash;
                }
                Ordering::Equal => return Ok(cursor),
                Ordering::Less => {
                    return Err(EvmError::DB(format!(
                        "Block number requested {block_number} is higher than the current block number {cur_number}"
                    )));
                }
            }
        }
        // Fallback for synthetic test stores that only populate canonical block hashes without
        // full header chains: re-verify canonical membership after reading the hash.
        if self
            .store
            .is_canonical_sync(self.block_hash)
            .map_err(|err| EvmError::DB(err.to_string()))?
            && let Some(hash) = self
                .store
                .get_canonical_block_hash_sync(block_number)
                .map_err(|err| EvmError::DB(err.to_string()))?
            && self
                .store
                .is_canonical_sync(self.block_hash)
                .map_err(|err| EvmError::DB(err.to_string()))?
        {
            block_hash_cache.insert(block_number, hash);
            return Ok(hash);
        }
        // Block not found
        Err(EvmError::DB(format!(
            "Block hash not found for block number {block_number}"
        )))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.store.get_chain_config())
    }

    #[instrument(
        level = "trace",
        name = "Account code read",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        match self.store.get_account_code(code_hash) {
            Ok(Some(code)) => Ok(code),
            Ok(None) => Err(EvmError::DB(format!(
                "Code not found for hash: {code_hash:?}",
            ))),
            Err(e) => Err(EvmError::DB(e.to_string())),
        }
    }

    fn get_account_codes_batch(&self, code_hashes: &[H256]) -> Result<Vec<Option<Code>>, EvmError> {
        self.get_account_codes_batch_inner(code_hashes, false)
            .map(|(codes, _)| codes)
    }

    fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[H256],
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        self.get_account_codes_batch_inner(code_hashes, true)
    }

    #[instrument(
        level = "trace",
        name = "Code metadata read",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;

        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        match self.store.get_code_metadata(code_hash) {
            Ok(Some(metadata)) => Ok(metadata),
            Ok(None) => Err(EvmError::DB(format!(
                "Code metadata not found for hash: {code_hash:?}",
            ))),
            Err(e) => Err(EvmError::DB(e.to_string())),
        }
    }
}

/// Most accounts a [`CachedReadVmDatabase`] keeps, absent ones included.
const MAX_CACHED_ACCOUNTS: usize = 8_192;
/// Most storage slots a [`CachedReadVmDatabase`] keeps, unset ones included.
const MAX_CACHED_SLOTS: usize = 32_768;
/// Most codes a [`CachedReadVmDatabase`] keeps. They share their bytes with the store's cache.
const MAX_CACHED_CODES: usize = 1_024;

/// `VmDatabase` decorator that keeps the accounts, storage slots and codes read through it, for
/// running many simulations on one state, as `eth_estimateGas` does: the first to read
/// something reads it from `inner`, and the ones after it from memory.
///
/// `inner` has to be a database of one state that never changes, such as a
/// [`StoreVmDatabase`]. Only what it returned is kept, never what a simulation writes, which
/// stays in that simulation's own `GeneralizedDatabase`. A failed read is not kept, and once a
/// kind of entry reaches its cap the rest of it is read from `inner` each time. Block hashes and
/// the chain's configuration go to `inner`: a [`StoreVmDatabase`] keeps both in memory, shared
/// with its clones.
///
/// Clones share what they keep. The keys are seeded, as calls choose them.
#[derive(Clone)]
pub struct CachedReadVmDatabase<Inner> {
    inner: Inner,
    reads: Arc<CachedReads>,
}

#[derive(Default)]
struct CachedReads {
    accounts: Mutex<SeededHashMap<Address, ethrex_vm::VmAccountStateWithRootHint>>,
    slots: Mutex<SeededHashMap<(Address, H256), Option<U256>>>,
    codes: Mutex<SeededHashMap<H256, Code>>,
}

/// The value kept for `key`, or the one `read` gives, kept if the map holds fewer than `cap`
/// entries. The map is not locked while `read` runs. A poisoned map only caches, so it is passed
/// over.
fn read_through<K: std::hash::Hash + Eq, V: Clone>(
    kept: &Mutex<SeededHashMap<K, V>>,
    cap: usize,
    key: K,
    read: impl FnOnce() -> Result<V, EvmError>,
) -> Result<V, EvmError> {
    if let Some(value) = kept.lock().ok().and_then(|kept| kept.get(&key).cloned()) {
        return Ok(value);
    }
    let value = read()?;
    if let Ok(mut kept) = kept.lock()
        && kept.len() < cap
    {
        kept.insert(key, value.clone());
    }
    Ok(value)
}

impl<Inner> CachedReadVmDatabase<Inner> {
    pub fn new(inner: Inner) -> Self {
        Self {
            inner,
            reads: Arc::default(),
        }
    }
}

impl<Inner: VmDatabase + Clone> VmDatabase for CachedReadVmDatabase<Inner> {
    // The batch methods keep their trait defaults, which loop the single-key ones, so a batch
    // reads through what is kept too. See `OverlaidVmDatabase` for the one difference that makes.
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        Ok(self.get_account_state_with_root_hint(address)?.0)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<ethrex_vm::VmAccountStateWithRootHint, EvmError> {
        read_through(&self.reads.accounts, MAX_CACHED_ACCOUNTS, address, || {
            self.inner.get_account_state_with_root_hint(address)
        })
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        read_through(&self.reads.slots, MAX_CACHED_SLOTS, (address, key), || {
            self.inner.get_storage_slot(address, key)
        })
    }

    fn get_storage_slot_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<Option<U256>, EvmError> {
        read_through(&self.reads.slots, MAX_CACHED_SLOTS, (address, key), || {
            self.inner
                .get_storage_slot_with_root(address, key, storage_root, hashed_address)
        })
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        let kept = self.reads.codes.lock().ok();
        kept.and_then(|kept| kept.get(&code_hash).cloned())
            .or_else(|| self.inner.peek_account_code(code_hash))
    }

    /// `inner`'s: every read this answers is one `inner` gave.
    fn state_root_provenance(&self) -> ethrex_vm::backends::StateRootProvenance {
        self.inner.state_root_provenance()
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        read_through(&self.reads.codes, MAX_CACHED_CODES, code_hash, || {
            self.inner.get_account_code(code_hash)
        })
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        self.inner.get_code_metadata(code_hash)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.inner.code_cache_budget_bytes()
    }
}

/// Minimal in-memory `VmDatabase` and helpers shared by the overlay/simulation
/// wrapper tests.
#[cfg(test)]
mod test_mock_db {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    pub(super) struct MockDb {
        pub(super) accounts: Arc<Mutex<BTreeMap<Address, AccountState>>>,
        pub(super) storage: Arc<Mutex<BTreeMap<(Address, H256), U256>>>,
        pub(super) codes: Arc<Mutex<BTreeMap<H256, Code>>>,
        pub(super) block_hashes: Arc<Mutex<BTreeMap<u64, H256>>>,
    }

    /// Deliberately not the 64 MiB trait default, so a wrapper that forwards
    /// `code_cache_budget_bytes` is distinguishable from one that does not.
    pub(super) const MOCK_CODE_CACHE_BUDGET: u64 = 7 * 1024 * 1024;

    impl VmDatabase for MockDb {
        fn code_cache_budget_bytes(&self) -> u64 {
            MOCK_CODE_CACHE_BUDGET
        }

        fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
            Ok(self.accounts.lock().unwrap().get(&address).copied())
        }
        fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
            Ok(self.storage.lock().unwrap().get(&(address, key)).copied())
        }
        fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
            self.block_hashes
                .lock()
                .unwrap()
                .get(&block_number)
                .copied()
                .ok_or_else(|| EvmError::DB(format!("no hash for block {block_number}")))
        }
        fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
            self.codes
                .lock()
                .unwrap()
                .get(&code_hash)
                .cloned()
                .ok_or_else(|| EvmError::DB(format!("no code for {code_hash:?}")))
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
            self.codes
                .lock()
                .unwrap()
                .get(&code_hash)
                .map(|c| CodeMetadata {
                    length: c.len() as u64,
                })
                .ok_or_else(|| EvmError::DB(format!("no code for {code_hash:?}")))
        }
    }

    pub(super) fn addr(byte: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = byte;
        Address::from(bytes)
    }

    pub(super) fn slot(byte: u8) -> H256 {
        let mut bytes = [0u8; 32];
        bytes[31] = byte;
        H256::from(bytes)
    }
}

#[cfg(test)]
mod simulation_db_tests {
    use super::test_mock_db::{MOCK_CODE_CACHE_BUDGET, MockDb, addr, slot};
    use super::*;
    use ethrex_common::types::AccountInfo;

    fn info(balance: u64, nonce: u64, code_hash: H256) -> AccountInfo {
        AccountInfo {
            balance: U256::from(balance),
            nonce,
            code_hash,
        }
    }

    fn update_with_info(address: Address, balance: u64, nonce: u64) -> AccountUpdate {
        AccountUpdate {
            address,
            info: Some(info(balance, nonce, *EMPTY_KECCAK_HASH)),
            ..Default::default()
        }
    }

    #[test]
    fn info_update_replaces_base_wholesale() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                balance: U256::from(10),
                nonce: 7,
                ..Default::default()
            },
        );
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(update_with_info(addr(1), 999, 8));
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.into()));
        let state = db.get_account_state(addr(1)).unwrap().unwrap();
        assert_eq!(state.balance, U256::from(999));
        assert_eq!(state.nonce, 8);
    }

    #[test]
    fn storage_only_update_keeps_base_identity() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                nonce: 3,
                ..Default::default()
            },
        );
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(1), slot(1)), U256::from(11));
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(AccountUpdate {
            address: addr(1),
            added_storage: [(slot(2), U256::from(22))].into_iter().collect(),
            ..Default::default()
        });
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.into()));
        assert_eq!(db.get_account_state(addr(1)).unwrap().unwrap().nonce, 3);
        // Overlaid slot hits the overlay; untouched slot falls through.
        assert_eq!(
            db.get_storage_slot(addr(1), slot(2)).unwrap(),
            Some(U256::from(22))
        );
        assert_eq!(
            db.get_storage_slot(addr(1), slot(1)).unwrap(),
            Some(U256::from(11))
        );
    }

    #[test]
    fn removed_account_reads_absent_and_zero_storage() {
        let mock = MockDb::default();
        mock.accounts
            .lock()
            .unwrap()
            .insert(addr(1), AccountState::default());
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(1), slot(1)), U256::from(11));
        let mut overlay = SimulationOverlay::new(0);
        // Accumulate some state first; destruction must void it.
        overlay.merge_update(AccountUpdate {
            address: addr(1),
            info: Some(info(5, 1, *EMPTY_KECCAK_HASH)),
            added_storage: [(slot(2), U256::from(22))].into_iter().collect(),
            ..Default::default()
        });
        overlay.merge_update(AccountUpdate::removed(addr(1)));
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.clone().into()));
        assert!(db.get_account_state(addr(1)).unwrap().is_none());
        assert_eq!(
            db.get_storage_slot(addr(1), slot(1)).unwrap(),
            Some(U256::zero())
        );
        assert_eq!(
            db.get_storage_slot(addr(1), slot(2)).unwrap(),
            Some(U256::zero())
        );
        // The cumulative update must be a plain tombstone for the trie.
        let update = overlay.get_update(&addr(1)).unwrap();
        assert!(update.removed && update.info.is_none() && update.added_storage.is_empty());
    }

    #[test]
    fn recreation_over_tombstone_folds_into_removed_storage() {
        let mock = MockDb::default();
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(1), slot(1)), U256::from(11));
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(AccountUpdate::removed(addr(1)));
        overlay.merge_update(update_with_info(addr(1), 100, 1));
        // `removed` must not survive re-creation: the trie application
        // short-circuits on it and would drop the new info.
        let update = overlay.get_update(&addr(1)).unwrap();
        assert!(!update.removed && update.removed_storage);
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.into()));
        let state = db.get_account_state(addr(1)).unwrap().unwrap();
        assert_eq!(state.balance, U256::from(100));
        // Pre-destruction storage stays cleared.
        assert_eq!(
            db.get_storage_slot(addr(1), slot(1)).unwrap(),
            Some(U256::zero())
        );
    }

    /// A destruction as LEVM emits it, carrying the emptied account's info and code, SHALL
    /// merge into a plain tombstone, as the commit path applies it, and read as absent.
    #[test]
    fn a_destruction_carrying_info_merges_into_a_tombstone() {
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(update_with_info(addr(1), 5, 1));
        let cleared = overlay.merge_update_reporting_clear(AccountUpdate {
            removed: true,
            info: Some(AccountInfo::default()),
            code: Some(Code::default()),
            added_storage: [(slot(2), U256::from(22))].into_iter().collect(),
            ..AccountUpdate::new(addr(1))
        });
        assert!(cleared);
        let update = overlay.get_update(&addr(1)).unwrap();
        assert!(update.removed && update.info.is_none() && update.code.is_none());
        assert!(update.added_storage.is_empty());
        let db = SimulationVmDatabase::new(MockDb::default(), Arc::new(overlay.into()));
        assert!(db.get_account_state(addr(1)).unwrap().is_none());
        assert_eq!(
            db.get_storage_slot(addr(1), slot(2)).unwrap(),
            Some(U256::zero())
        );
    }

    /// Any update after a destruction SHALL re-create the account from an empty one without
    /// storage, a storage-only update included, as the commit path does.
    #[test]
    fn a_storage_only_update_re_creates_a_destroyed_account() {
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(update_with_info(addr(1), 5, 1));
        overlay.merge_update(AccountUpdate::removed(addr(1)));
        let cleared = overlay.merge_update_reporting_clear(AccountUpdate {
            added_storage: [(slot(1), U256::from(7))].into_iter().collect(),
            ..AccountUpdate::new(addr(1))
        });
        assert!(cleared);
        let update = overlay.get_update(&addr(1)).unwrap();
        assert!(!update.removed && update.removed_storage);
        assert_eq!(update.info, Some(AccountInfo::default()));
        assert_eq!(update.added_storage.len(), 1);
        assert_eq!(update.added_storage.get(&slot(1)), Some(&U256::from(7)));
    }

    /// The storage root recorded for an account SHALL be the one it reads with, whatever the
    /// base says; storage alone SHALL bring an absent account into the state only when that
    /// root is not empty; and no root hint SHALL ever leave this layer.
    #[test]
    fn recorded_storage_roots_answer_for_changed_accounts() {
        let mock = MockDb::default();
        let base_root = H256::repeat_byte(0xab);
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                storage_root: base_root,
                ..Default::default()
            },
        );
        let recorded = H256::repeat_byte(0xcd);
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(AccountUpdate {
            added_storage: [(slot(1), U256::zero())].into_iter().collect(),
            ..update_with_info(addr(1), 0, 0)
        });
        overlay.record_storage_root(addr(1), *EMPTY_TRIE_HASH);
        for (at, root) in [(2, recorded), (3, *EMPTY_TRIE_HASH)] {
            overlay.merge_update(AccountUpdate {
                added_storage: [(slot(1), U256::from(at))].into_iter().collect(),
                ..AccountUpdate::new(addr(at))
            });
            overlay.record_storage_root(addr(at), root);
        }
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.into()));

        let state = db.get_account_state(addr(1)).unwrap().unwrap();
        assert_eq!(state.storage_root, *EMPTY_TRIE_HASH);
        assert_eq!(
            db.get_account_state(addr(2)).unwrap(),
            Some(AccountState {
                storage_root: recorded,
                ..Default::default()
            })
        );
        assert_eq!(db.get_account_state(addr(3)).unwrap(), None);
        for at in 1..=3 {
            let (_, hint) = db.get_account_state_with_root_hint(addr(at)).unwrap();
            assert_eq!(hint, None);
        }
    }

    /// With no root recorded, an account's storage root SHALL be the base root after the
    /// cumulative update: emptied by a reset, given a non-empty one by a non-zero write.
    #[test]
    fn unrecorded_storage_roots_follow_the_cumulative_update() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                storage_root: H256::repeat_byte(0xab),
                ..Default::default()
            },
        );
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(AccountUpdate {
            removed_storage: true,
            ..update_with_info(addr(1), 0, 0)
        });
        overlay.merge_update(AccountUpdate {
            added_storage: [(slot(1), U256::from(1))].into_iter().collect(),
            ..update_with_info(addr(2), 0, 0)
        });
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.into()));
        assert_eq!(
            db.get_account_state(addr(1)).unwrap().unwrap().storage_root,
            *EMPTY_TRIE_HASH
        );
        assert_ne!(
            db.get_account_state(addr(2)).unwrap().unwrap().storage_root,
            *EMPTY_TRIE_HASH
        );
    }

    /// An update that changes an account's storage SHALL drop the root recorded for it, which
    /// would otherwise answer for storage that is gone: a reset reads as empty although the
    /// recorded root was not, and a non-zero write reads as non-empty although it was. One
    /// that leaves the storage alone SHALL keep the root.
    #[test]
    fn a_storage_change_drops_the_recorded_root() {
        let recorded = H256::repeat_byte(0xcd);
        let write = |value: u64| AccountUpdate {
            added_storage: [(slot(1), U256::from(value))].into_iter().collect(),
            ..update_with_info(addr(1), 0, 1)
        };
        let reset = AccountUpdate {
            removed_storage: true,
            ..update_with_info(addr(1), 0, 1)
        };
        let root_after = |root: H256, updates: Vec<AccountUpdate>| {
            let mut overlay = SimulationOverlay::new(0);
            overlay.merge_update(write(1));
            overlay.record_storage_root(addr(1), root);
            for update in updates {
                overlay.merge_update(update);
            }
            let kept = overlay.storage_root(&addr(1));
            let db = SimulationVmDatabase::new(MockDb::default(), Arc::new(overlay.into()));
            let state = db.get_account_state(addr(1)).unwrap();
            (kept, state.map(|state| state.storage_root))
        };

        assert_eq!(
            root_after(recorded, vec![update_with_info(addr(1), 9, 2)]),
            (Some(recorded), Some(recorded))
        );
        assert_eq!(
            root_after(recorded, vec![reset.clone()]),
            (None, Some(*EMPTY_TRIE_HASH))
        );
        assert_eq!(
            root_after(*EMPTY_TRIE_HASH, vec![write(2)]),
            (None, Some(UNMATERIALISED_STORAGE_ROOT))
        );
        assert_eq!(
            root_after(recorded, vec![reset, write(2)]),
            (None, Some(UNMATERIALISED_STORAGE_ROOT))
        );
        assert_eq!(
            root_after(recorded, vec![AccountUpdate::removed(addr(1))]),
            (None, None)
        );
        assert_eq!(
            root_after(
                recorded,
                vec![
                    AccountUpdate::removed(addr(1)),
                    update_with_info(addr(1), 1, 0)
                ]
            ),
            (None, Some(*EMPTY_TRIE_HASH))
        );
    }

    /// Only a `stateDiff` that sets slots to zero and none to anything else SHALL count as one
    /// that may empty the storage: for every other override the updates alone tell.
    #[test]
    fn only_an_all_zero_state_diff_might_empty_the_storage() {
        let slots = |entries: &[(u8, u64)]| -> BTreeMap<H256, U256> {
            entries
                .iter()
                .map(|(key, value)| (slot(*key), U256::from(*value)))
                .collect()
        };
        for (storage_mode, expected) in [
            (StorageMode::None, false),
            (StorageMode::Replace(slots(&[])), false),
            (StorageMode::Replace(slots(&[(1, 0)])), false),
            (StorageMode::Replace(slots(&[(1, 1)])), false),
            (StorageMode::Diff(slots(&[])), false),
            (StorageMode::Diff(slots(&[(1, 1)])), false),
            (StorageMode::Diff(slots(&[(1, 0), (2, 1)])), false),
            (StorageMode::Diff(slots(&[(1, 0)])), true),
            (StorageMode::Diff(slots(&[(1, 0), (2, 0)])), true),
        ] {
            let override_ = StateOverride {
                balance: Some(U256::one()),
                storage_mode,
                ..Default::default()
            };
            assert_eq!(override_.might_empty_storage(), expected, "{override_:?}");
        }
    }

    /// Only a read that depends on a hash the simulation does not have SHALL be noted, once:
    /// `BLOCKHASH` of a block past the base whose hash is not recorded, and any slot of the
    /// EIP-2935 contract, whether the overlay or the base answers.
    #[test]
    fn reads_of_unknown_hashes_are_noted() {
        let mut overlay = SimulationOverlay::new(100);
        overlay.insert_block_hash(101, H256::repeat_byte(0xbb));
        let shared: Arc<SharedSimulationOverlay> = Arc::new(overlay.into());
        let mock = MockDb::default();
        let real = H256::repeat_byte(0xaa);
        mock.block_hashes.lock().unwrap().insert(90, real);
        let db = SimulationVmDatabase::new(mock, shared.clone());
        let history = HISTORY_STORAGE_ADDRESS.address;

        db.get_block_hash(90).unwrap();
        db.get_block_hash(101).unwrap();
        db.get_account_state(history).unwrap();
        db.get_storage_slot(addr(1), slot(1)).unwrap();
        assert!(!shared.take_unknown_hash_read());

        db.get_block_hash(102).unwrap();
        assert!(shared.take_unknown_hash_read());
        assert!(!shared.take_unknown_hash_read(), "noted once");

        db.get_storage_slot(history, slot(1)).unwrap();
        assert!(shared.take_unknown_hash_read());
        shared.write().unwrap().merge_update(AccountUpdate {
            added_storage: [(slot(1), U256::one())].into_iter().collect(),
            ..AccountUpdate::new(history)
        });
        let clone = db.clone();
        for db in [db, clone] {
            db.get_storage_slot(history, slot(1)).unwrap();
            assert!(shared.take_unknown_hash_read());
        }
    }

    /// Whether an account is left without storage SHALL count as known exactly when the root
    /// given for it is empty for no storage and not for some: not once the slots written to
    /// storage it had in the base are all zero, unless its root was computed since.
    #[test]
    fn storage_emptiness_is_unknown_only_after_zeroing_base_storage() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                storage_root: H256::repeat_byte(0xab),
                ..Default::default()
            },
        );
        let write = |at: u8, slots: &[(u8, u64)]| AccountUpdate {
            added_storage: slots
                .iter()
                .map(|(key, value)| (slot(*key), U256::from(*value)))
                .collect(),
            ..update_with_info(addr(at), 0, 1)
        };
        let reset = AccountUpdate {
            removed_storage: true,
            ..write(1, &[(1, 0)])
        };
        for (updates, known) in [
            (vec![], true),
            (vec![write(1, &[])], true),
            (vec![write(1, &[(1, 1)])], true),
            (vec![write(1, &[(1, 0)])], false),
            (vec![write(1, &[(1, 0), (2, 1)])], true),
            (vec![write(1, &[(2, 1)]), write(1, &[(2, 0)])], false),
            (vec![reset], true),
            (vec![AccountUpdate::removed(addr(1))], true),
            (vec![write(2, &[(1, 0)])], true),
        ] {
            let address = updates.first().map_or(addr(1), |update| update.address);
            let mut overlay = SimulationOverlay::new(0);
            for update in &updates {
                overlay.merge_update(update.clone());
            }
            let shared: Arc<SharedSimulationOverlay> = Arc::new(overlay.into());
            let db = SimulationVmDatabase::new(mock.clone(), shared.clone());
            assert_eq!(
                db.knows_whether_storage_is_empty(address).unwrap(),
                known,
                "{updates:?}"
            );
            let mut overlay = shared.write().unwrap();
            overlay.record_storage_root(address, *EMPTY_TRIE_HASH);
            drop(overlay);
            assert!(db.knows_whether_storage_is_empty(address).unwrap());
        }
    }

    #[test]
    fn removed_storage_clears_accumulated_slots() {
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(AccountUpdate {
            address: addr(1),
            added_storage: [(slot(1), U256::from(11))].into_iter().collect(),
            ..Default::default()
        });
        overlay.merge_update(AccountUpdate {
            address: addr(1),
            removed_storage: true,
            added_storage: [(slot(2), U256::from(22))].into_iter().collect(),
            ..Default::default()
        });
        let db = SimulationVmDatabase::new(MockDb::default(), Arc::new(overlay.into()));
        assert_eq!(
            db.get_storage_slot(addr(1), slot(1)).unwrap(),
            Some(U256::zero())
        );
        assert_eq!(
            db.get_storage_slot(addr(1), slot(2)).unwrap(),
            Some(U256::from(22))
        );
    }

    #[test]
    fn block_hashes_resolve_real_simulated_and_gap() {
        let mock = MockDb::default();
        let real = H256::repeat_byte(0xaa);
        mock.block_hashes.lock().unwrap().insert(90, real);
        let mut overlay = SimulationOverlay::new(100);
        let simulated = H256::repeat_byte(0xbb);
        overlay.insert_block_hash(101, simulated);
        let db = SimulationVmDatabase::new(mock, Arc::new(overlay.into()));
        assert_eq!(db.get_block_hash(90).unwrap(), real);
        assert_eq!(db.get_block_hash(101).unwrap(), simulated);
        assert_eq!(db.get_block_hash(102).unwrap(), H256::zero());
    }

    #[test]
    fn deployed_code_resolves_by_hash() {
        let (hash, code) = synthetic_code(Bytes::from_static(&[0x60, 0x00]));
        let mut overlay = SimulationOverlay::new(0);
        overlay.merge_update(AccountUpdate {
            address: addr(1),
            info: Some(info(0, 1, hash)),
            code: Some(code.clone()),
            ..Default::default()
        });
        let db = SimulationVmDatabase::new(MockDb::default(), Arc::new(overlay.into()));
        assert_eq!(
            db.get_account_code(hash).unwrap().code_bytes(),
            code.code_bytes()
        );
        assert_eq!(db.get_code_metadata(hash).unwrap().length, 2);
    }

    /// The simulation layer holds no bytecode cache, so the budget has to come from
    /// the backend underneath it. Nothing consumes the value yet, which is exactly why
    /// this is pinned here: a regression would otherwise be invisible until a bounded
    /// warm starts reading it, and the default would silently override an inner
    /// backend reporting zero to stop warming.
    #[test]
    fn code_cache_budget_is_the_inner_backend_s() {
        let db = SimulationVmDatabase::new(
            MockDb::default(),
            Arc::new(SimulationOverlay::new(0).into()),
        );
        assert_eq!(db.code_cache_budget_bytes(), MOCK_CODE_CACHE_BUDGET);
        // Without the forward this would be the trait default instead.
        assert_ne!(db.code_cache_budget_bytes(), 64 * 1024 * 1024);
    }
}

#[cfg(test)]
mod overlaid_db_tests {
    use super::test_mock_db::{MOCK_CODE_CACHE_BUDGET, MockDb, addr, slot};
    use super::*;

    #[test]
    fn balance_override_returns_synthetic_balance() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                balance: U256::from(10),
                ..Default::default()
            },
        );
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(1),
            StateOverride {
                balance: Some(U256::from(999)),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        let state = wrapper.get_account_state(addr(1)).unwrap().unwrap();
        assert_eq!(state.balance, U256::from(999));
    }

    #[test]
    fn nonce_override_returns_synthetic_nonce() {
        let mock = MockDb::default();
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(2),
            StateOverride {
                nonce: Some(42),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        // Address has no real state — wrapper should synthesize.
        let state = wrapper.get_account_state(addr(2)).unwrap().unwrap();
        assert_eq!(state.nonce, 42);
    }

    #[test]
    fn missing_account_with_only_move_precompile_is_still_absent() {
        let mock = MockDb::default();
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(3),
            StateOverride {
                move_precompile_to: Some(addr(0xaa)),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        // movePrecompileToAddress alone doesn't materialize an account.
        assert!(wrapper.get_account_state(addr(3)).unwrap().is_none());
        assert_eq!(
            precompile_moves(wrapper.overrides()).source_for(&addr(0xaa)),
            Some(addr(3))
        );
    }

    /// geth's `StateOverride.Apply` does `delete(precompiles, addr)` for **any** overridden
    /// address, not only the source of a move: overriding a precompile address at all takes
    /// it out of the active precompile set.
    #[test]
    fn overriding_a_precompile_address_at_all_vacates_it() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(4),
            StateOverride {
                balance: Some(U256::one()),
                ..Default::default()
            },
        );
        let moves = precompile_moves(&overrides);
        assert!(
            moves.is_suppressed(&addr(4)),
            "a balance override on a precompile address must vacate it"
        );
        assert_eq!(moves.source_for(&addr(4)), None, "nothing was relocated");
    }

    #[test]
    fn code_override_synthesizes_hash_and_returns_code() {
        let mock = MockDb::default();
        let (hash, code) = synthetic_code(Bytes::from_static(&[0x60, 0x01, 0x60, 0x01, 0x52]));
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(4),
            StateOverride {
                code: Some((hash, code.clone())),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        let state = wrapper.get_account_state(addr(4)).unwrap().unwrap();
        assert_eq!(state.code_hash, hash);
        let fetched = wrapper.get_account_code(hash).unwrap();
        assert_eq!(fetched, code);
        let meta = wrapper.get_code_metadata(hash).unwrap();
        assert_eq!(meta.length as usize, code.len());
    }

    #[test]
    fn replace_mode_short_circuits_missing_slots_to_zero() {
        let mock = MockDb::default();
        // Inner has slot(0) = 0xff at addr(5)
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(5), slot(0)), U256::from(0xff));
        let mut state = BTreeMap::new();
        state.insert(slot(1), U256::from(0xaa));
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(5),
            StateOverride {
                storage_mode: StorageMode::Replace(state),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        // Slot 0 should NOT see the inner 0xff because Replace mode erases it.
        assert_eq!(
            wrapper.get_storage_slot(addr(5), slot(0)).unwrap(),
            Some(U256::zero())
        );
        // Slot 1 sees the override value.
        assert_eq!(
            wrapper.get_storage_slot(addr(5), slot(1)).unwrap(),
            Some(U256::from(0xaa))
        );
    }

    #[test]
    fn diff_mode_overlays_and_falls_through() {
        let mock = MockDb::default();
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(6), slot(0)), U256::from(0xff));
        let mut diff = BTreeMap::new();
        diff.insert(slot(1), U256::from(0xaa));
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(6),
            StateOverride {
                storage_mode: StorageMode::Diff(diff),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        // Diff mode: real slot 0 is preserved.
        assert_eq!(
            wrapper.get_storage_slot(addr(6), slot(0)).unwrap(),
            Some(U256::from(0xff))
        );
        // Diff mode: override slot 1 wins.
        assert_eq!(
            wrapper.get_storage_slot(addr(6), slot(1)).unwrap(),
            Some(U256::from(0xaa))
        );
    }

    /// The cutoff is the base block's own number, not the chain tip: geth's hash
    /// function is built from the real header before the block overrides are applied, so
    /// it answers zero from that height upwards. A tip-based cutoff would serve the real
    /// hashes of blocks 100..=tip to a call whose synthetic number sits past them.
    /// A `state` override that empties an account has to empty its `storage_root` too.
    ///
    /// No slot read consults the root, but `LevmAccount::from` turns it into
    /// `has_storage`, and `create_would_collide` reads that — so a stale real root made a
    /// simulated CREATE2 abort on an account the EVM could see was empty in every other
    /// way. geth's `SetStorage` installs an object whose `Root` is `EmptyRootHash`, so it
    /// does not collide either.
    #[test]
    fn replace_mode_empties_the_storage_root_when_it_empties_the_account() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(8),
            AccountState {
                // A real, non-empty root: this account has storage on chain.
                storage_root: H256::from_low_u64_be(0xbeef),
                ..Default::default()
            },
        );
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(8),
            StateOverride {
                storage_mode: StorageMode::Replace(BTreeMap::new()),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        let state = wrapper.get_account_state(addr(8)).unwrap().unwrap();
        assert_eq!(
            state.storage_root, *EMPTY_TRIE_HASH,
            "an emptied account must not keep a root that reads as having storage"
        );
    }

    /// The other direction: `state` with values, and `stateDiff` adding one, must report
    /// storage even though no trie was built for either.
    #[test]
    fn an_override_that_gives_storage_reports_a_non_empty_root() {
        for mode in [
            StorageMode::Replace(BTreeMap::from([(slot(1), U256::from(5))])),
            StorageMode::Diff(BTreeMap::from([(slot(1), U256::from(5))])),
        ] {
            let mut overrides = BTreeMap::new();
            overrides.insert(
                addr(9),
                StateOverride {
                    balance: Some(U256::one()),
                    storage_mode: mode,
                    ..Default::default()
                },
            );
            let wrapper = OverlaidVmDatabase::new(MockDb::default(), Arc::new(overrides), 0);
            let state = wrapper.get_account_state(addr(9)).unwrap().unwrap();
            assert_ne!(
                state.storage_root, *EMPTY_TRIE_HASH,
                "an override that gives an account slots must report storage"
            );
        }
    }

    /// `stateDiff` is an overlay, so the real storage underneath still counts even when
    /// the overlay itself only zeroes slots.
    #[test]
    fn diff_mode_keeps_a_real_root_it_did_not_empty() {
        let mock = MockDb::default();
        let real_root = H256::from_low_u64_be(0xbeef);
        mock.accounts.lock().unwrap().insert(
            addr(10),
            AccountState {
                storage_root: real_root,
                ..Default::default()
            },
        );
        let mut overrides = BTreeMap::new();
        overrides.insert(
            addr(10),
            StateOverride {
                storage_mode: StorageMode::Diff(BTreeMap::from([(slot(1), U256::zero())])),
                ..Default::default()
            },
        );
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        let state = wrapper.get_account_state(addr(10)).unwrap().unwrap();
        assert_eq!(
            state.storage_root, real_root,
            "a diff that zeroes one slot does not empty the storage underneath it"
        );
    }

    #[test]
    fn block_hash_at_or_past_the_base_block_returns_zero() {
        let mock = MockDb::default();
        for number in [50u64, 100, 150] {
            mock.block_hashes
                .lock()
                .unwrap()
                .insert(number, H256::from_low_u64_be(0xdead));
        }
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(BTreeMap::new()), 100);
        // Below the base block: delegates.
        assert_eq!(
            wrapper.get_block_hash(50).unwrap(),
            H256::from_low_u64_be(0xdead)
        );
        // The base block itself, and anything above it: zero, even though the inner
        // database holds a hash for both.
        assert_eq!(wrapper.get_block_hash(100).unwrap(), H256::zero());
        assert_eq!(wrapper.get_block_hash(150).unwrap(), H256::zero());
    }

    /// A database that keeps its reads SHALL answer an account, a slot or a code it read before
    /// from memory, absent ones included and through its clones, and SHALL not keep a read that
    /// failed. What it does not keep SHALL be the inner database's.
    #[test]
    fn kept_reads_are_answered_from_memory_and_failed_ones_are_not_kept() {
        let mock = MockDb::default();
        let account = |balance: u64| AccountState {
            balance: U256::from(balance),
            ..Default::default()
        };
        let set_account = |address, balance| {
            let mut accounts = mock.accounts.lock().unwrap();
            accounts.insert(address, account(balance));
        };
        let set_slot = |address, value: u64| {
            let mut storage = mock.storage.lock().unwrap();
            storage.insert((address, slot(1)), U256::from(value));
        };
        set_account(addr(1), 1);
        set_slot(addr(1), 1);
        let db = CachedReadVmDatabase::new(mock.clone());
        let (code_hash, code) = synthetic_code(Bytes::from_static(&[0x00]));
        for db in [db.clone(), db.clone()] {
            assert_eq!(db.get_account_state(addr(1)).unwrap(), Some(account(1)));
            assert_eq!(
                db.get_account_state_with_root_hint(addr(1)).unwrap(),
                (Some(account(1)), None)
            );
            assert_eq!(db.get_account_state(addr(2)).unwrap(), None);
            let first = Some(U256::one());
            assert_eq!(db.get_storage_slot(addr(1), slot(1)).unwrap(), first);
            let rooted = db.get_storage_slot_with_root(addr(1), slot(1), H256::zero(), None);
            assert_eq!(rooted.unwrap(), first);
            assert_eq!(db.get_storage_slot(addr(2), slot(1)).unwrap(), None);
            // Not what the inner database holds from now on.
            for address in [addr(1), addr(2)] {
                set_account(address, 9);
                set_slot(address, 9);
            }
        }
        assert!(db.get_account_code(code_hash).is_err());
        assert!(db.peek_account_code(code_hash).is_none());
        mock.codes.lock().unwrap().insert(code_hash, code);
        assert_eq!(db.get_account_code(code_hash).unwrap().hash, code_hash);
        assert!(db.peek_account_code(code_hash).is_some());
        mock.codes.lock().unwrap().clear();
        assert_eq!(db.get_account_code(code_hash).unwrap().hash, code_hash);

        assert!(db.get_block_hash(3).is_err());
        let hash = H256::repeat_byte(3);
        mock.block_hashes.lock().unwrap().insert(3, hash);
        assert_eq!(db.get_block_hash(3).unwrap(), hash);
        assert_eq!(db.code_cache_budget_bytes(), MOCK_CODE_CACHE_BUDGET);
    }

    /// A map of kept reads SHALL never hold more than its cap, and SHALL still answer the reads
    /// past it, each time from the database.
    #[test]
    fn kept_reads_stop_at_their_cap() {
        let kept = Mutex::new(SeededHashMap::default());
        for round in 0..2u64 {
            for key in 0..5u64 {
                let read = read_through(&kept, 3, key, || Ok(key * 10 + round)).unwrap();
                assert_eq!(read, key * 10 + if key < 3 { 0 } else { round });
            }
            assert_eq!(kept.lock().unwrap().len(), 3);
        }
    }

    /// Without overrides every account and slot SHALL be the inner database's, absent ones
    /// included.
    #[test]
    fn an_empty_override_set_reads_the_inner_state() {
        let mock = MockDb::default();
        let account = AccountState {
            balance: U256::from(7),
            ..Default::default()
        };
        mock.accounts.lock().unwrap().insert(addr(7), account);
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(7), slot(1)), U256::from(9));
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(BTreeMap::new()), 0);
        assert_eq!(wrapper.get_account_state(addr(7)).unwrap(), Some(account));
        assert_eq!(wrapper.get_account_state(addr(8)).unwrap(), None);
        assert_eq!(
            wrapper.get_storage_slot(addr(7), slot(1)).unwrap(),
            Some(U256::from(9))
        );
        assert_eq!(wrapper.get_storage_slot(addr(7), slot(2)).unwrap(), None);
    }

    #[test]
    fn noop_override_passes_through_inner_state() {
        let mock = MockDb::default();
        let original = AccountState {
            balance: U256::from(7),
            nonce: 3,
            ..Default::default()
        };
        mock.accounts.lock().unwrap().insert(addr(7), original);
        let mut overrides = BTreeMap::new();
        overrides.insert(addr(7), StateOverride::default());
        let wrapper = OverlaidVmDatabase::new(mock, Arc::new(overrides), 0);
        let state = wrapper.get_account_state(addr(7)).unwrap().unwrap();
        assert_eq!(state.balance, U256::from(7));
        assert_eq!(state.nonce, 3);
    }
}

#[cfg(test)]
mod replayed_db_tests {
    use super::test_mock_db::{MockDb, addr, slot};
    use super::*;
    use ethrex_common::types::AccountInfo;

    fn update(address: Address) -> AccountUpdate {
        AccountUpdate {
            address,
            ..Default::default()
        }
    }

    fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo {
            balance: U256::from(balance),
            nonce,
            code_hash: *EMPTY_KECCAK_HASH,
        }
    }

    #[test]
    fn untouched_account_falls_through_to_inner() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                balance: U256::from(10),
                ..Default::default()
            },
        );
        let db = ReplayedVmDatabase::new(mock, vec![]);
        let state = db.get_account_state(addr(1)).unwrap().unwrap();
        assert_eq!(state.balance, U256::from(10));
    }

    #[test]
    fn replayed_info_replaces_base_info() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(1),
            AccountState {
                balance: U256::from(10),
                nonce: 1,
                ..Default::default()
            },
        );
        let db = ReplayedVmDatabase::new(
            mock,
            vec![AccountUpdate {
                info: Some(info(999, 7)),
                ..update(addr(1))
            }],
        );
        let state = db.get_account_state(addr(1)).unwrap().unwrap();
        assert_eq!(state.balance, U256::from(999));
        assert_eq!(state.nonce, 7);
    }

    #[test]
    fn account_created_by_the_replay_is_synthesized() {
        let db = ReplayedVmDatabase::new(
            MockDb::default(),
            vec![AccountUpdate {
                info: Some(info(5, 1)),
                ..update(addr(2))
            }],
        );
        let state = db.get_account_state(addr(2)).unwrap().unwrap();
        assert_eq!(state.nonce, 1);
        // A fresh account owns no storage.
        assert_eq!(state.storage_root, *EMPTY_TRIE_HASH);
    }

    #[test]
    fn storage_only_update_never_creates_an_absent_account() {
        // An update carrying only `added_storage` must NOT bring an absent account into
        // existence. Mirrors `OverlaidVmDatabase`'s gate on balance/nonce/code.
        let mut added = SeededHashMap::default();
        added.insert(slot(1), U256::from(42));
        let db = ReplayedVmDatabase::new(
            MockDb::default(),
            vec![AccountUpdate {
                added_storage: added,
                ..update(addr(3))
            }],
        );
        assert!(db.get_account_state(addr(3)).unwrap().is_none());
    }

    #[test]
    fn removed_account_is_absent_and_reads_zero_storage() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(4),
            AccountState {
                balance: U256::from(10),
                ..Default::default()
            },
        );
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(4), slot(1)), U256::from(7));
        let db = ReplayedVmDatabase::new(
            mock,
            vec![AccountUpdate {
                removed: true,
                ..update(addr(4))
            }],
        );
        assert!(db.get_account_state(addr(4)).unwrap().is_none());
        assert_eq!(
            db.get_storage_slot(addr(4), slot(1)).unwrap(),
            Some(U256::zero())
        );
    }

    #[test]
    fn changed_slot_wins_and_unchanged_slot_falls_through() {
        let mock = MockDb::default();
        mock.accounts
            .lock()
            .unwrap()
            .insert(addr(5), AccountState::default());
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(5), slot(1)), U256::from(1));
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(5), slot(2)), U256::from(2));
        let mut added = SeededHashMap::default();
        added.insert(slot(1), U256::from(111));
        let db = ReplayedVmDatabase::new(
            mock,
            vec![AccountUpdate {
                added_storage: added,
                ..update(addr(5))
            }],
        );
        assert_eq!(
            db.get_storage_slot(addr(5), slot(1)).unwrap(),
            Some(U256::from(111))
        );
        assert_eq!(
            db.get_storage_slot(addr(5), slot(2)).unwrap(),
            Some(U256::from(2))
        );
    }

    #[test]
    fn removed_storage_closes_the_world() {
        // Destroyed-and-recreated: slots not in `added_storage` read zero, never the
        // stale trie value. This is the same closed-world rule geth's `fakeStorage` gives.
        let mock = MockDb::default();
        mock.accounts
            .lock()
            .unwrap()
            .insert(addr(6), AccountState::default());
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(6), slot(2)), U256::from(2));
        let mut added = SeededHashMap::default();
        added.insert(slot(1), U256::from(111));
        let db = ReplayedVmDatabase::new(
            mock,
            vec![AccountUpdate {
                added_storage: added,
                removed_storage: true,
                info: Some(info(0, 1)),
                ..update(addr(6))
            }],
        );
        assert_eq!(
            db.get_storage_slot(addr(6), slot(1)).unwrap(),
            Some(U256::from(111))
        );
        assert_eq!(
            db.get_storage_slot(addr(6), slot(2)).unwrap(),
            Some(U256::zero())
        );
        // The account was destroyed and repopulated, so it has storage again — the
        // committed root would be the rebuilt trie's, not empty.
        let state = db.get_account_state(addr(6)).unwrap().unwrap();
        assert_ne!(state.storage_root, *EMPTY_TRIE_HASH);
    }

    #[test]
    fn code_deployed_by_the_replay_is_served() {
        let (hash, code) = synthetic_code(bytes::Bytes::from_static(&[0x60, 0x00]));
        let db = ReplayedVmDatabase::new(
            MockDb::default(),
            vec![AccountUpdate {
                info: Some(AccountInfo {
                    balance: U256::zero(),
                    nonce: 1,
                    code_hash: hash,
                }),
                code: Some(code),
                ..update(addr(7))
            }],
        );
        assert_eq!(db.get_account_code(hash).unwrap().len(), 2);
        assert_eq!(db.get_code_metadata(hash).unwrap().length, 2);
        assert_eq!(
            db.get_account_state(addr(7)).unwrap().unwrap().code_hash,
            hash
        );
    }

    // --- The composition claim (spec §7): the overlay sits ABOVE the replay layer. ---
    //
    // This is where `StorageMode::Replace` earns its billing as ethrex's `fakeStorage`
    // equivalent: it must hide not only the trie value but the replay's own write to that
    // account. Tested here rather than through a trace because the claim is purely about
    // layer order, and the two decorators compose without an EVM.

    fn replay_wrote(address: Address, key: H256, value: U256) -> Vec<AccountUpdate> {
        let mut added = SeededHashMap::default();
        added.insert(key, value);
        vec![AccountUpdate {
            address,
            added_storage: added,
            ..Default::default()
        }]
    }

    #[test]
    fn replace_mode_hides_the_replays_own_write() {
        let mock = MockDb::default();
        mock.accounts
            .lock()
            .unwrap()
            .insert(addr(8), AccountState::default());
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(8), slot(1)), U256::from(1));
        // The replay wrote slot 1 = 500.
        let replayed =
            ReplayedVmDatabase::new(mock, replay_wrote(addr(8), slot(1), U256::from(500)));
        // A `state` override that mentions only slot 2 closes the world for this account.
        let mut overrides = BTreeMap::new();
        let mut replacement = BTreeMap::new();
        replacement.insert(slot(2), U256::from(7));
        overrides.insert(
            addr(8),
            StateOverride {
                storage_mode: StorageMode::Replace(replacement),
                ..Default::default()
            },
        );
        let db = OverlaidVmDatabase::new(replayed, Arc::new(overrides), 0);
        assert_eq!(
            db.get_storage_slot(addr(8), slot(2)).unwrap(),
            Some(U256::from(7))
        );
        // Neither the trie's 1 nor the replay's 500: closed world means zero.
        assert_eq!(
            db.get_storage_slot(addr(8), slot(1)).unwrap(),
            Some(U256::zero())
        );
    }

    #[test]
    fn diff_mode_falls_through_to_the_replays_write() {
        let mock = MockDb::default();
        mock.accounts
            .lock()
            .unwrap()
            .insert(addr(9), AccountState::default());
        mock.storage
            .lock()
            .unwrap()
            .insert((addr(9), slot(1)), U256::from(1));
        let replayed =
            ReplayedVmDatabase::new(mock, replay_wrote(addr(9), slot(1), U256::from(500)));
        let mut overrides = BTreeMap::new();
        let mut diff = BTreeMap::new();
        diff.insert(slot(2), U256::from(7));
        overrides.insert(
            addr(9),
            StateOverride {
                storage_mode: StorageMode::Diff(diff),
                ..Default::default()
            },
        );
        let db = OverlaidVmDatabase::new(replayed, Arc::new(overrides), 0);
        assert_eq!(
            db.get_storage_slot(addr(9), slot(2)).unwrap(),
            Some(U256::from(7))
        );
        // Not in the diff => the replay's value wins over the trie's.
        assert_eq!(
            db.get_storage_slot(addr(9), slot(1)).unwrap(),
            Some(U256::from(500))
        );
    }

    #[test]
    fn empty_code_hash_is_served_without_touching_inner() {
        // The inner MockDb has no codes at all, so a fall-through would error.
        let db = ReplayedVmDatabase::new(MockDb::default(), vec![]);
        assert_eq!(db.get_account_code(*EMPTY_KECCAK_HASH).unwrap().len(), 0);
        assert_eq!(db.get_code_metadata(*EMPTY_KECCAK_HASH).unwrap().length, 0);
    }

    #[test]
    fn destroyed_account_with_nothing_written_back_reports_no_storage() {
        let mock = MockDb::default();
        mock.accounts.lock().unwrap().insert(
            addr(10),
            AccountState {
                storage_root: H256::from([0xab; 32]),
                ..Default::default()
            },
        );
        let db = ReplayedVmDatabase::new(
            mock,
            vec![AccountUpdate {
                removed_storage: true,
                info: Some(info(0, 1)),
                ..update(addr(10))
            }],
        );
        let state = db.get_account_state(addr(10)).unwrap().unwrap();
        assert_eq!(state.storage_root, *EMPTY_TRIE_HASH);
    }

    #[test]
    fn storage_added_to_a_storageless_account_reports_storage() {
        // Base trie is empty; the replay writes a non-zero slot. The committed root would
        // be non-empty, so `has_storage` must be true.
        let mock = MockDb::default();
        mock.accounts
            .lock()
            .unwrap()
            .insert(addr(11), AccountState::default());
        let mut added = SeededHashMap::default();
        added.insert(slot(1), U256::from(1));
        let db = ReplayedVmDatabase::new(
            mock,
            vec![AccountUpdate {
                added_storage: added,
                ..update(addr(11))
            }],
        );
        let state = db.get_account_state(addr(11)).unwrap().unwrap();
        assert_ne!(state.storage_root, *EMPTY_TRIE_HASH);
    }
}

#[cfg(test)]
mod seeded_cache_tests {
    use super::test_mock_db::MockDb;
    use super::*;
    use ethrex_storage::EngineType;
    use std::hash::BuildHasher;

    /// Fails if `state` hashes a key like a fresh instance of its type does, as every
    /// instance of an unseeded hasher does.
    #[track_caller]
    fn assert_seeded<S: BuildHasher + Default>(state: &S) {
        let key = Address::repeat_byte(0x5a);
        assert_ne!(state.hash_one(key), S::default().hash_one(key));
    }

    /// Executing transactions choose which addresses these caches hold.
    #[test]
    fn account_caches_are_seeded() {
        let replayed = ReplayedVmDatabase::new(MockDb::default(), Vec::new());
        assert_seeded(replayed.updates.hasher());

        let store = Store::new("", EngineType::InMemory).unwrap();
        let db = StoreVmDatabase::new_for_test(store);
        assert_seeded(db.account_state_cache.read().unwrap().hasher());

        let cached = CachedReadVmDatabase::new(db).reads;
        assert_seeded(cached.accounts.lock().unwrap().hasher());
    }
}

#[cfg(test)]
mod state_view_tests {
    use super::*;
    use ethrex_common::types::{AccountInfo, Block, BlockBody, Genesis, GenesisAccount};
    use ethrex_storage::{EngineType, UpdateBatch};

    const SLOT: u64 = 7;

    fn account() -> Address {
        Address::from_low_u64_be(0xabc)
    }

    /// A store at its genesis, where `account()` holds balance 1 and slot `SLOT` holds 5.
    async fn store_at_genesis() -> (Store, BlockHeader) {
        let mut genesis = Genesis::default();
        genesis.alloc.insert(
            account(),
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::from([(U256::from(SLOT), U256::from(5))]),
                balance: U256::one(),
                nonce: 0,
            },
        );
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let header = store.get_block_header(0).unwrap().unwrap();
        (store, header)
    }

    /// Commits a child of `parent` where `account()` holds balance 2 and slot `SLOT` holds 6,
    /// and makes it the head.
    async fn commit_child(store: &Store, parent: &BlockHeader) -> BlockHeader {
        commit_child_with(store, parent, 2, 6).await
    }

    /// Commits a child of `parent` where `account()` holds `balance` and slot `SLOT` holds
    /// `value`, and makes it the head.
    async fn commit_child_with(
        store: &Store,
        parent: &BlockHeader,
        balance: u64,
        value: u64,
    ) -> BlockHeader {
        let mut update = AccountUpdate::new(account());
        update.info = Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(balance),
            nonce: 0,
        });
        update
            .added_storage
            .insert(H256::from_low_u64_be(SLOT), U256::from(value));
        let updates = store
            .apply_account_updates_batch(parent.hash(), &[update])
            .unwrap()
            .unwrap();
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            state_root: updates.state_trie_hash,
            ..Default::default()
        };
        store
            .store_block_updates(UpdateBatch {
                account_updates: updates.state_updates,
                storage_updates: updates.storage_updates,
                wiped_storages: updates.wiped_storages,
                blocks: vec![Block::new(header.clone(), BlockBody::default())],
                receipts: vec![],
                code_updates: updates.code_updates,
                commit_depth: None,
                wait_for_flush: true,
            })
            .unwrap();
        store
            .forkchoice_update(vec![], header.number, header.hash(), None, None)
            .await
            .unwrap();
        header
    }

    fn shared_state(db: &StoreVmDatabase) -> Option<u64> {
        db.state_view
            .as_ref()
            .and_then(|view| view.shared_state_id())
    }

    /// Databases built for simulations on the head's state SHALL share one pinned state and
    /// read what [`StoreVmDatabase::new`] reads, and a state override SHALL never reach the
    /// reads they share. Once the head changes, a new database SHALL read the new head's
    /// state through a pinned state of its own, while one built before keeps reading the
    /// state it was built on, and the old head's state stays shared, apart from the new
    /// head's, as a recent head's.
    #[tokio::test]
    async fn simulations_share_the_head_state_and_the_recent_ones() {
        let (store, genesis) = store_at_genesis().await;
        let slot = H256::from_low_u64_be(SLOT);
        let absent = Address::repeat_byte(0xee);
        let first = StoreVmDatabase::new_with_state_view(store.clone(), genesis.clone()).unwrap();
        let second = StoreVmDatabase::new_with_state_view(store.clone(), genesis.clone()).unwrap();
        let head_state = shared_state(&first);
        assert!(head_state.is_some());
        assert_eq!(shared_state(&second), head_state);

        let plain = StoreVmDatabase::new(store.clone(), genesis.clone()).unwrap();
        for db in [&first, &second] {
            assert_eq!(
                db.get_account_state(account()).unwrap(),
                plain.get_account_state(account()).unwrap()
            );
            assert_eq!(db.get_account_state(absent).unwrap(), None);
            assert_eq!(
                db.get_storage_slot(account(), slot).unwrap(),
                plain.get_storage_slot(account(), slot).unwrap()
            );
            assert_eq!(
                db.get_storage_slot(account(), H256::repeat_byte(9))
                    .unwrap(),
                None
            );
            assert_eq!(db.get_storage_slot(absent, slot).unwrap(), None);
        }
        let balance =
            |db: &dyn VmDatabase| db.get_account_state(account()).unwrap().unwrap().balance;
        assert_eq!(balance(&first), U256::one());
        assert_eq!(
            first.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(5))
        );

        let overrides = BTreeMap::from([(
            account(),
            StateOverride {
                balance: Some(U256::from(99)),
                storage_mode: StorageMode::Diff(BTreeMap::from([(slot, U256::from(98))])),
                ..Default::default()
            },
        )]);
        let overlaid = OverlaidVmDatabase::new(second.clone(), Arc::new(overrides), genesis.number);
        assert_eq!(balance(&overlaid), U256::from(99));
        assert_eq!(
            overlaid.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(98))
        );
        let third = StoreVmDatabase::new_with_state_view(store.clone(), genesis.clone()).unwrap();
        assert_eq!(shared_state(&third), head_state);
        assert_eq!(balance(&third), U256::one());
        assert_eq!(
            third.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(5))
        );

        let child = commit_child(&store, &genesis).await;
        let after = StoreVmDatabase::new_with_state_view(store.clone(), child).unwrap();
        assert!(shared_state(&after).is_some());
        assert_ne!(shared_state(&after), head_state);
        assert_eq!(balance(&after), U256::from(2));
        assert_eq!(
            after.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(6))
        );
        assert_eq!(balance(&first), U256::one());
        assert_eq!(
            first.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(5))
        );
        let parent = StoreVmDatabase::new_with_state_view(store.clone(), genesis.clone()).unwrap();
        assert_eq!(shared_state(&parent), head_state);
        assert_eq!(balance(&parent), U256::one());
        assert_eq!(
            parent.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(5))
        );
        assert_eq!(balance(&after), U256::from(2));
    }

    /// A database reading through a view SHALL keep each account it reads, whether the view
    /// is a recent head's shared one or an older state's own, and read a slot with the
    /// storage root of the account it kept rather than reading the account again.
    #[tokio::test]
    async fn view_reads_are_kept_per_database() {
        let (store, genesis) = store_at_genesis().await;
        let slot = H256::from_low_u64_be(SLOT);
        let absent = Address::repeat_byte(0xee);
        let child = commit_child(&store, &genesis).await;
        // Heads after the child, until genesis is no longer one of the recent heads'.
        let mut head = child.clone();
        for value in 0..3 {
            head = commit_child_with(&store, &head, 10 + value, 20 + value).await;
        }
        for (header, shared, expected) in [(genesis, false, 5), (child, true, 6)] {
            let db = StoreVmDatabase::new_with_state_view(store.clone(), header).unwrap();
            assert_eq!(shared_state(&db).is_some(), shared);
            assert_eq!(
                db.get_storage_slot(account(), slot).unwrap(),
                Some(U256::from(expected))
            );
            assert_eq!(db.get_storage_slot(absent, slot).unwrap(), None);
            let kept = db.account_state_cache.read().unwrap();
            let entry = kept.get(&account()).copied().flatten().unwrap();
            assert_eq!(entry.state.balance, U256::from(expected - 4));
            assert_eq!(
                entry.hashed_address,
                H256::from(keccak_hash(account().to_fixed_bytes()))
            );
            assert!(matches!(kept.get(&absent), Some(None)));
        }
    }

    /// A rooted slot read and batch reads on a pinned [`StoreVmDatabase`] SHALL read through
    /// its pinned [`StateView`] rather than the live store, returning the pinned values even
    /// after a disk commit retires the pinned root from the live trie cache and overwrites
    /// the live disk state.
    #[tokio::test]
    async fn rooted_slot_read_honors_pinned_state_view_after_head_advances() {
        let (store, genesis) = store_at_genesis().await;
        let slot = H256::from_low_u64_be(SLOT);
        let pinned_shared =
            StoreVmDatabase::new_with_state_view(store.clone(), genesis.clone()).unwrap();
        let pinned_unshared =
            StoreVmDatabase::new_with_unshared_state_view(store.clone(), genesis.clone()).unwrap();
        let unpinned = StoreVmDatabase::new(store.clone(), genesis.clone()).unwrap();
        let genesis_state = pinned_shared
            .get_account_state(account())
            .unwrap()
            .expect("genesis account exists");
        assert_ne!(genesis_state.storage_root, *EMPTY_TRIE_HASH);

        // Commit two children directly to disk (`commit_depth: Some(0)` flushes the parent
        // layer on the second child) so the live store retires `genesis` and overwrites the
        // live disk root with newer state.
        let mut parent = genesis.clone();
        let mut child_header = genesis.clone();
        for (balance, value) in [(99u64, 77u64), (100u64, 78u64)] {
            let mut update = AccountUpdate::new(account());
            update.info = Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(balance),
                nonce: 0,
            });
            update.added_storage.insert(slot, U256::from(value));
            let updates = store
                .apply_account_updates_batch(parent.hash(), &[update])
                .unwrap()
                .unwrap();
            child_header = BlockHeader {
                parent_hash: parent.hash(),
                number: parent.number + 1,
                state_root: updates.state_trie_hash,
                ..Default::default()
            };
            store
                .store_block_updates(UpdateBatch {
                    account_updates: updates.state_updates,
                    storage_updates: updates.storage_updates,
                    wiped_storages: updates.wiped_storages,
                    blocks: vec![Block::new(child_header.clone(), BlockBody::default())],
                    receipts: vec![],
                    code_updates: updates.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                })
                .unwrap();
            store
                .forkchoice_update(vec![], child_header.number, child_header.hash(), None, None)
                .await
                .unwrap();
            parent = child_header.clone();
        }

        // Confirm the live store has retired `genesis`: an unpinned batch read against `genesis`
        // is rejected because `genesis` no longer reaches the live disk root.
        assert!(
            unpinned.get_account_states_batch(&[account()]).is_err(),
            "live store must have retired genesis root to disk"
        );

        // Both shared and unshared pinned views still serve genesis point, rooted, and batch
        // reads cleanly (note `pinned_unshared` has never read `account()` before, so its batch
        // reads exercise the uncached pinned batch path after retirement).
        for pinned in [&pinned_shared, &pinned_unshared] {
            assert_eq!(
                pinned
                    .get_storage_slot_with_root(account(), slot, genesis_state.storage_root, None)
                    .unwrap(),
                Some(U256::from(5))
            );
            assert_eq!(
                pinned
                    .get_storage_slot_with_root(
                        account(),
                        slot,
                        genesis_state.storage_root,
                        Some(H256::from(keccak_hash(account().to_fixed_bytes()))),
                    )
                    .unwrap(),
                Some(U256::from(5))
            );
            let fresh_acct = pinned.get_account_states_batch(&[account()]).unwrap();
            assert_eq!(fresh_acct[0].unwrap().balance, U256::one());
            let fresh_slots = pinned
                .get_storage_slots_batch(&[(account(), slot)])
                .unwrap();
            assert_eq!(fresh_slots[0], Some(U256::from(5)));
        }
        // Verify unshared pinned view at the new head sees the committed value (78).
        let pinned_head =
            StoreVmDatabase::new_with_unshared_state_view(store.clone(), child_header.clone())
                .unwrap();
        assert_eq!(
            pinned_head
                .get_storage_slots_batch(&[(account(), slot)])
                .unwrap(),
            vec![Some(U256::from(78))]
        );
    }

    /// A database for replaying blocks SHALL read a recent head's state through the view
    /// its other readers share, with the block hashes it was given, and SHALL read any
    /// other state without a view, as [`StoreVmDatabase::new_with_block_hash_cache`] does.
    #[tokio::test]
    async fn replays_share_a_recent_heads_state_only() {
        let (store, genesis) = store_at_genesis().await;
        let slot = H256::from_low_u64_be(SLOT);
        let head = StoreVmDatabase::new_with_state_view(store.clone(), genesis.clone()).unwrap();
        let known = BTreeMap::from([(7, H256::repeat_byte(7))]);
        let replay = StoreVmDatabase::new_with_shared_state_and_block_hash_cache(
            store.clone(),
            genesis.clone(),
            known.clone(),
        )
        .unwrap();
        assert!(shared_state(&replay).is_some());
        assert_eq!(shared_state(&replay), shared_state(&head));
        assert_eq!(
            replay.get_storage_slot(account(), slot).unwrap(),
            Some(U256::from(5))
        );
        let plain = StoreVmDatabase::new_with_block_hash_cache(
            store.clone(),
            genesis.clone(),
            known.clone(),
        )
        .unwrap();
        assert_eq!(
            *replay.block_hash_cache.lock().unwrap(),
            *plain.block_hash_cache.lock().unwrap()
        );

        // Not a recent head's state: no view at all.
        let mut other = genesis;
        other.state_root = H256::repeat_byte(0x42);
        let missing =
            StoreVmDatabase::new_with_shared_state_and_block_hash_cache(store, other, known);
        assert!(matches!(missing, Err(EvmError::MissingState(_))));
    }

    /// A state the node does not hold SHALL be reported as [`StoreVmDatabase::new`] reports
    /// it.
    #[tokio::test]
    async fn a_missing_state_is_reported_as_without_a_view() {
        let (store, genesis) = store_at_genesis().await;
        let missing = BlockHeader {
            state_root: H256::repeat_byte(0x42),
            ..genesis
        };
        let Err(EvmError::MissingState(message)) =
            StoreVmDatabase::new_with_state_view(store.clone(), missing.clone())
        else {
            panic!("a missing state opened");
        };
        let Err(EvmError::MissingState(expected)) = StoreVmDatabase::new(store, missing) else {
            panic!("a missing state opened");
        };
        assert_eq!(message, expected);
    }
}

#[cfg(test)]
mod rooted_read_tests {
    use super::*;
    use crate::flat_state_cache::{FlatStateCache, FlatStateCacheBudget};
    use ethrex_common::types::Fork;
    use ethrex_common::types::Genesis;
    use ethrex_storage::EngineType;
    use ethrex_vm::DynVmDatabase;
    use ethrex_vm::backends::{CachingDatabase, FlatStateLayer, LevmDatabase};
    use std::path::Path;
    use std::str::FromStr;

    /// The genesis account of the fixture that holds storage: slot 1 holds 1, slot 2 holds 2.
    const CONTRACT: &str = "0x8bebc8ba651aee624937e7d897853ac30c95a067";

    async fn genesis_store() -> (Store, BlockHeader) {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("genesis loads");
        let mut store = Store::new("", EngineType::InMemory).expect("store builds");
        store
            .add_initial_state(genesis)
            .await
            .expect("genesis state is added");
        let header = store
            .get_block_header(0)
            .expect("header reads")
            .expect("genesis header exists");
        (store, header)
    }

    /// Down the whole stack a block reads through (block cache, flat state cache, VM adapter,
    /// store database), a slot the caches miss is read with the storage root and hashed address
    /// of the account the flat state cache holds: the same value the store database returns
    /// with its own account lookup, without that lookup. An account with the empty root reads
    /// zero the same way.
    #[tokio::test]
    async fn a_cached_account_s_slot_is_read_without_an_account_lookup() {
        let (store, header) = genesis_store().await;
        let contract = Address::from_str(CONTRACT).expect("address parses");
        let absent = Address::repeat_byte(0x42);
        let contract_state = store
            .get_account_state_by_root(header.state_root, contract)
            .expect("account reads")
            .expect("contract exists");
        assert_ne!(contract_state.storage_root, *EMPTY_TRIE_HASH);
        let slot = H256::from_low_u64_be(2);

        let db = StoreVmDatabase::new(store.clone(), header.clone()).expect("state exists");
        let lookups = db.account_state_cache.clone();
        let inner: Arc<dyn LevmDatabase> = Arc::new(Box::new(db) as DynVmDatabase);
        let cache = CachingDatabase::new(inner, false);
        let flat = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 4 << 20,
                account_bytes: 4 << 20,
            },
            false,
        ));
        let view = flat
            .attach(header.hash(), Fork::Paris, true, || true)
            .expect("an empty cache takes any parent");
        view.fill_account(contract, contract_state);
        view.fill_account(absent, AccountState::default());
        assert!(cache.attach_flat_state(view));

        assert_eq!(
            cache.get_storage_value(contract, slot).expect("slot reads"),
            U256::from(2)
        );
        assert_eq!(
            cache.get_storage_value(absent, slot).expect("slot reads"),
            U256::zero()
        );
        assert!(
            lookups.read().expect("cache lock").is_empty(),
            "no account was looked up"
        );

        let plain = StoreVmDatabase::new(store, header).expect("state exists");
        assert_eq!(
            plain.get_storage_slot(contract, slot).expect("slot reads"),
            Some(U256::from(2))
        );
        assert_eq!(
            plain
                .get_storage_slot_with_root(contract, slot, contract_state.storage_root, None)
                .expect("slot reads"),
            Some(U256::from(2))
        );
        assert_eq!(
            plain
                .get_storage_slot_with_root(absent, slot, *EMPTY_TRIE_HASH, None)
                .expect("slot reads"),
            plain.get_storage_slot(absent, slot).expect("slot reads")
        );
    }
}
