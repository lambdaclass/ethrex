use std::{collections::HashMap, path::Path, sync::Arc};

use crate::{
    fork::Fork,
    types::{BlockChainExpectedException, BlockExpectedException, BlockWithRLP, TestUnit},
};
use ethrex_blockchain::{
    Blockchain,
    error::{ChainError, InvalidBlockError},
    fork_choice::apply_fork_choice,
    vm::StoreVmDatabase,
};
use ethrex_common::types::block_access_list::{AccountChanges, BlockAccessList, SlotChange};
use ethrex_common::types::block_execution_witness::ExecutionWitness;
#[cfg(feature = "stateless")]
use ethrex_common::types::block_execution_witness::RpcExecutionWitness;
use ethrex_common::{
    H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{
        Account as CoreAccount, Block as CoreBlock, BlockHeader as CoreBlockHeader,
        InvalidBlockHeaderError,
    },
    utils::keccak,
};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_rlp::structs::Encoder;
use ethrex_storage::{EngineType, FlatStateCacheBudget, Store, integrity::IntegrityOptions};
use ethrex_vm::{EvmError, VmDatabase};
use regex::Regex;

thread_local! {
    /// Per-OS-thread merkleization pool, lazily built on first use. Mirrors the
    /// pattern used by `tooling/ef_tests/engine` so the ~10k+ blockchain tests
    /// don't each spawn a fresh 17-thread rayon pool of their own.
    /// The merkle protocol's 16 worker jobs cross-communicate via channels, so
    /// each pool may have only one concurrent `in_place_scope` caller; keying by
    /// `thread_local!` makes the calling test-runner thread the natural
    /// exclusive owner.
    static MERKLE_POOL: std::cell::OnceCell<Arc<rayon::ThreadPool>> =
        const { std::cell::OnceCell::new() };
}

fn merkle_pool() -> Arc<rayon::ThreadPool> {
    MERKLE_POOL.with(|cell| cell.get_or_init(Blockchain::build_merkle_pool).clone())
}

/// Tests skipped by every run: they take too long, or ethrex cannot represent them.
pub const SKIPPED_TESTS: &[&str] = &[
    // Skip because they take too long to run, but they pass
    "static_Call50000_sha256",
    "CALLBlake2f_MaxRounds",
    "loopMul",
    // Skip because it tries to deserialize number > U256::MAX
    "ValueOverflowParis",
    // Skip because it's a "Create" Blob Transaction, which doesn't actually exist. It never reaches the EVM because we can't even parse it as an actual Transaction.
    "createBlobhashTx",
];

/// Which state read paths a fixture's store exercises.
///
/// A node reads state through its layer cache and then the flat key-value tables,
/// which the flat key-value generator builds from the trie. Until the generator
/// reaches a key (its frontier), reads of that key walk the trie instead. The modes
/// pick where the generator is when the fixture's first block runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreMode {
    /// The generator never runs, so every read walks the trie. No running node reads
    /// state this way once generation has finished.
    Trie,
    /// The generator has finished, as on a node that synced or that generated its
    /// tables at startup: reads go through the layer cache and the flat tables.
    #[default]
    Flat,
    /// The generator stopped part-way, at the median genesis account, as on a node that
    /// is still generating: account reads up to the frontier take the flat tables, and
    /// the accounts past it walk the trie. Storage reads walk the trie throughout, since
    /// the node trusts the flat storage rows only once generation has finished.
    FlatPartial,
    /// As [`StoreMode::Flat`], and every block's layer is committed to disk once the
    /// next block is canonical, so reads cross from the layer cache to the flat
    /// tables that commits write, not only to the ones the generator wrote.
    FlatCommit,
}

impl StoreMode {
    /// Every mode, in the order the CI runs them.
    pub const ALL: [StoreMode; 4] = [
        StoreMode::Flat,
        StoreMode::FlatPartial,
        StoreMode::FlatCommit,
        StoreMode::Trie,
    ];

    /// The environment variable that selects the mode of the `all` test.
    pub const ENV: &'static str = "EF_TESTS_STORE_MODE";

    pub const fn name(self) -> &'static str {
        match self {
            StoreMode::Trie => "trie",
            StoreMode::Flat => "flat",
            StoreMode::FlatPartial => "flat-partial",
            StoreMode::FlatCommit => "flat-commit",
        }
    }

    /// The mode [`StoreMode::ENV`] names, or the default when it is unset. Panics on
    /// a value that names no mode, so a typo cannot run the default instead.
    pub fn from_env() -> StoreMode {
        match std::env::var(Self::ENV) {
            Ok(value) => value.parse().unwrap_or_else(|e| panic!("{e}")),
            Err(std::env::VarError::NotPresent) => StoreMode::default(),
            Err(e) => panic!("{}: {e}", Self::ENV),
        }
    }
}

impl std::fmt::Display for StoreMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for StoreMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.name() == s)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|m| m.name()).collect();
                format!(
                    "unknown store mode {s:?}, expected one of {}",
                    names.join(", ")
                )
            })
    }
}

/// How a fixture's blocks are executed.
#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    /// Run blocks that carry an access list on the BAL-driven parallel executor,
    /// as a node does unless started with `--no-bal-parallel-exec`.
    pub bal_parallel_exec: bool,
    /// Import every block without the access list its fixture delivers, so the client
    /// executes it without one and checks the list it builds against the header.
    pub withhold_access_lists: bool,
    /// Cache precompile results within a block, as a node does unless started with
    /// `--no-precompile-cache`.
    pub precompile_cache: bool,
    /// Check ethrex's errors against the fixture's expected exceptions, as the
    /// ef_tests suite does: a block that fails to decode must expect a decoding
    /// exception, and an import error other than the expected one is warned about.
    /// Without it a fixture's verdict depends only on which blocks it expects to be
    /// rejected.
    pub check_exception_names: bool,
    /// Run blocks with a flat state cache of this budget kept across the fixture's blocks,
    /// instead of the in-memory store's default of none. See [`flat_state_cache_from_env`].
    pub flat_state_cache: Option<FlatStateCacheBudget>,
    /// Which state read paths the fixture's store exercises.
    pub store_mode: StoreMode,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            bal_parallel_exec: true,
            withhold_access_lists: false,
            precompile_cache: true,
            check_exception_names: true,
            flat_state_cache: None,
            store_mode: StoreMode::default(),
        }
    }
}

/// Environment variable that gives the blockchain tests a flat state cache: `tiny`, or the
/// slot and account byte budgets as `SLOT_BYTES,ACCOUNT_BYTES`. Unset or empty runs without
/// one, as the in-memory store does by default.
pub const FLAT_STATE_CACHE_ENV: &str = "EF_TESTS_FLAT_STATE_CACHE";

/// The `tiny` flat state cache budget: one storage slot and one account in each of the
/// cache's 256 shards (about 125 KiB in all). A shard's index table takes 111 bytes and a
/// slot entry 89 with its metadata byte, an account entry 161, so 200 bytes a shard hold one
/// slot and 300 one account. Two keys landing in a shard evict one, so a fixture that touches
/// more than a few keys evicts on almost every block.
pub const TINY_FLAT_STATE_CACHE: FlatStateCacheBudget = FlatStateCacheBudget {
    slot_bytes: 256 * 200,
    account_bytes: 256 * 300,
};

/// The flat state cache budget [`FLAT_STATE_CACHE_ENV`] asks for. Panics on a value it cannot
/// parse or that gives no budget, so a typo cannot quietly run without the cache.
pub fn flat_state_cache_from_env() -> Option<FlatStateCacheBudget> {
    let value = match std::env::var(FLAT_STATE_CACHE_ENV) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return None,
        Err(e) => panic!("{FLAT_STATE_CACHE_ENV}: {e}"),
    };
    parse_flat_state_cache(&value).unwrap_or_else(|e| panic!("{FLAT_STATE_CACHE_ENV}={value}: {e}"))
}

fn parse_flat_state_cache(value: &str) -> Result<Option<FlatStateCacheBudget>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let budget = if value == "tiny" {
        TINY_FLAT_STATE_CACHE
    } else {
        let (slots, accounts) = value
            .split_once(',')
            .ok_or("expected `tiny` or `SLOT_BYTES,ACCOUNT_BYTES`")?;
        let parse = |bytes: &str| {
            bytes
                .trim()
                .parse::<usize>()
                .map_err(|e| format!("{bytes:?} is not a byte count: {e}"))
        };
        FlatStateCacheBudget {
            slot_bytes: parse(slots)?,
            account_bytes: parse(accounts)?,
        }
    };
    if !budget.is_enabled() {
        return Err("a zero budget runs without the cache; leave the variable unset".to_string());
    }
    Ok(Some(budget))
}

/// The `Blockchain` a fixture's blocks are imported with, set up as `options` say.
pub fn fixture_blockchain(store: Store, options: &RunOptions) -> Blockchain {
    let mut blockchain = Blockchain::for_test_harness_with_pool(store, merkle_pool());
    blockchain.options.bal_parallel_exec_enabled = options.bal_parallel_exec;
    blockchain.options.precompile_cache_enabled = options.precompile_cache;
    if let Some(budget) = options.flat_state_cache {
        blockchain = blockchain.with_flat_state_cache(budget);
        // A budget too small for one entry a shard leaves the cache disabled, and the run
        // would quietly test nothing.
        assert!(
            blockchain.flat_state_cache().is_enabled(),
            "flat state cache budget {budget:?} holds no entry"
        );
    }
    blockchain
}

/// A block the client rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// The block's position in the fixture's `blocks`, from 0.
    pub index: usize,
    /// The block's hash, unless the block did not decode.
    pub hash: Option<H256>,
    /// The client's error, as it reports it.
    pub error: String,
}

/// Whether the fixture is not run: the skip list names it, or what `options` ask to be tested
/// does not apply to it. Nothing else keeps one from running.
///
/// - Proof-of-work blocks execute without the flat state cache, so it has nothing to follow.
/// - A [`StoreMode::FlatCommit`] store does not keep the states [`forks_below_committed`] needs.
pub fn is_skipped(
    test_key: &str,
    test: &TestUnit,
    options: &RunOptions,
    skipped_tests: Option<&[&str]>,
) -> bool {
    skipped_tests.is_some_and(|skipped| skipped.iter().any(|s| test_key.contains(s)))
        || (options.flat_state_cache.is_some() && test.network < Fork::Merge)
        || (options.store_mode == StoreMode::FlatCommit && forks_below_committed(test))
}

/// Whether a block of the fixture builds on one below the head's parent, whose state a
/// [`StoreMode::FlatCommit`] store has committed past. Only fixtures of competing proof-of-work
/// chains do.
fn forks_below_committed(test: &TestUnit) -> bool {
    let genesis = CoreBlockHeader::from(test.genesis_block_header.clone());
    let mut chain = HeaviestChain::new(&genesis);
    let mut head = genesis;
    for block in &test.blocks {
        if block.expect_exception.is_some() {
            continue;
        }
        let Ok(block) = CoreBlock::decode(block.rlp.as_ref()) else {
            continue;
        };
        let parent = block.header.parent_hash;
        if parent != head.hash() && parent != head.parent_hash {
            return true;
        }
        if chain.moves_to(&block.header).unwrap_or(false) {
            head = block.header;
        }
    }
    false
}

pub fn parse_and_execute(
    path: &Path,
    skipped_tests: Option<&[&str]>,
    run_stateless: bool,
) -> datatest_stable::Result<()> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tests = parse_tests(path);
    let options = RunOptions {
        flat_state_cache: flat_state_cache_from_env(),
        store_mode: StoreMode::from_env(),
        ..RunOptions::default()
    };

    let mut failures = Vec::new();
    let mut executed = 0usize;
    let mut skipped = 0usize;
    let parsed = tests.len();

    for (test_key, test) in tests {
        if is_skipped(&test_key, &test, &options, skipped_tests) {
            skipped += 1;
            continue;
        }
        executed += 1;

        let result = rt.block_on(run_ef_test(
            &test_key,
            &test,
            run_stateless,
            &options,
            &mut Vec::new(),
        ));

        if let Err(e) = result {
            eprintln!("Test {test_key} failed: {e:?}");
            failures.push(format!("{test_key}: {e:?}"));
        }
    }

    // A stateless fixture file that runs nothing, and was not deliberately named
    // in the skip list, is a failure rather than a pass. A blanket fork-based skip
    // once silenced the entire stateless run — 23,946 fixtures, all of them
    // `network: Amsterdam` — and it stayed green the whole time. Named skips are
    // exempt because they are a recorded decision; a structural skip is not.
    if run_stateless && parsed > 0 && executed == 0 && skipped == 0 {
        return Err(format!(
            "{}: none of the {parsed} stateless fixture(s) ran, so this file tested nothing",
            path.display()
        )
        .into());
    }

    if failures.is_empty() {
        Ok(())
    } else {
        // \n doesn't print new lines on terminal, so this alternative is for making it readable
        Err(failures.join("     -------     ").into())
    }
}

/// Run one fixture, adding each block the client rejects to `rejections` as it
/// happens, so they are there even when the fixture then fails or panics.
pub async fn run_ef_test(
    test_key: &str,
    test: &TestUnit,
    run_stateless: bool,
    options: &RunOptions,
    rejections: &mut Vec<Rejection>,
) -> Result<(), String> {
    // check that the decoded genesis block header matches the deserialized one
    let genesis_rlp = test.genesis_rlp.clone();
    let decoded_block = match CoreBlock::decode(&genesis_rlp) {
        Ok(block) => block,
        Err(e) => return Err(format!("Failed to decode genesis RLP: {e}")),
    };
    let genesis_block_header = CoreBlockHeader::from(test.genesis_block_header.clone());
    if decoded_block.header != genesis_block_header {
        return Err("Decoded genesis header does not match expected header".to_string());
    }

    let store = build_store_for_test_with_mode(test, options.store_mode).await;

    // Check world_state
    check_prestate_against_db(test_key, test, &store);

    // Blockchain EF tests are meant for L1.
    let blockchain = fixture_blockchain(store.clone(), options);

    // Early return if the exception is in the rlp decoding of the block
    if options.check_exception_names {
        for (index, bf) in test.blocks.iter().enumerate() {
            if bf.expect_exception.is_none() {
                continue;
            }
            if let Err(error) = CoreBlock::decode(bf.rlp.as_ref()) {
                rejections.push(Rejection {
                    index,
                    hash: None,
                    error: error.to_string(),
                });
            }
            if exception_in_rlp_decoding(bf) {
                return Ok(());
            }
        }
    }

    run(test_key, test, &blockchain, &store, options, rejections).await?;
    if options.flat_state_cache.is_some() {
        check_flat_state_cache(test_key, test, &blockchain, &store)?;
    }

    // For Amsterdam tests, exercise the parallel BAL execution path as a correctness check.
    // Two-pass approach: pass 1 collects the BAL produced by sequential execution, pass 2
    // re-executes using that BAL to drive parallel (BAL-warmed) execution and verifies the
    // same final state is reached.
    // Not exercised under `stateless`: the stateless harness runs the guest program directly
    // and doesn't drive `add_block_pipeline`, and BAL-warmed parallel execution gives no
    // benefit in single-threaded zkVM guest builds. The non-stateless runs are the right
    // home for this check.
    // Only needed when the fixture delivers no access lists: otherwise `run` has
    // already executed every block in parallel on the fixture's own lists. Skipped
    // when parallel execution is off, since pass 2 would run it anyway.
    #[cfg(not(feature = "stateless"))]
    if test.network == Fork::Amsterdam && options.bal_parallel_exec && !delivers_access_lists(test)
    {
        run_two_pass_parallel(test_key, test, options).await?;
    }

    // Run stateless if backend was specified for this.
    // TODO: See if we can run stateless without needing a previous run. We can't easily do it for now. #4142
    // The `stateless_backend` option now only selects *whether* to run stateless
    // validation, not which backend: the in-memory paths go through
    // `validate_blocks_statelessly` and the wire path through the guest
    // entrypoint, neither of which is backend-dispatched.
    if run_stateless {
        // Use the fixture's witness when present (either `executionWitness` or
        // `statelessInputBytes`); otherwise regenerate by re-running execution.
        #[cfg(feature = "stateless")]
        {
            let has_fixture_witness = test.blocks.iter().any(|bf| {
                bf.block().is_some_and(|b| {
                    b.execution_witness.is_some() || b.stateless_input_bytes.is_some()
                })
            });
            if has_fixture_witness {
                run_stateless_from_fixture(test, test_key).await?;
                check_witness_generation_against_fixture(
                    &blockchain,
                    test,
                    test_key,
                    options.store_mode,
                )
                .await?;
                recheck_with_head_committed(test_key, test, &store, options.store_mode).await;
                return Ok(());
            }
        }
        if witnesses_regenerable(test, &store, options.store_mode)? {
            re_run_stateless(blockchain, test, test_key).await?;
        }
    };

    // Last: committing the head replaces the parent states the stateless checks above
    // regenerate their witnesses from.
    recheck_with_head_committed(test_key, test, &store, options.store_mode).await;
    Ok(())
}

/// With a flat state cache, checks after a fixture's blocks that the cache followed them
/// and holds the store's values. A fixture with a block it expects to import must leave
/// the cache at a block the store has (`run` checks each block was applied), and
/// every account and storage slot the cache holds must equal the store's at that block.
/// The fixture's own post-state check reads through the store, so without this a cache
/// that was never attached, or held a stale entry no later block read, would go unseen.
fn check_flat_state_cache(
    test_key: &str,
    test: &TestUnit,
    blockchain: &Blockchain,
    store: &Store,
) -> Result<(), String> {
    let cache = blockchain.flat_state_cache();
    cache.settle();
    let mut accounts = Vec::new();
    let mut slots = Vec::new();
    let tip = cache.for_each_entry(
        |address, state| accounts.push((address, state)),
        |address, key, value| slots.push((address, key, value)),
    );
    let Some(tip) = tip else {
        if test.blocks.iter().any(|b| b.expect_exception.is_none()) {
            return Err(format!(
                "{test_key}: the flat state cache has no tip after importing the fixture's \
                 blocks, so no block ran through it"
            ));
        }
        return Ok(());
    };
    let root = store
        .get_block_header_by_hash(tip)
        .map_err(|e| format!("{test_key}: reading the cache tip's header: {e}"))?
        .ok_or_else(|| {
            format!("{test_key}: the flat state cache tip {tip:#x} is not a stored block")
        })?
        .state_root;
    let (account_capacity, slot_capacity) = cache.capacity_entries();
    if accounts.len() > account_capacity || slots.len() > slot_capacity {
        return Err(format!(
            "{test_key}: the flat state cache holds {} accounts and {} slots, over its capacity \
             of {account_capacity} and {slot_capacity}",
            accounts.len(),
            slots.len()
        ));
    }
    for (address, cached) in accounts {
        let stored = store
            .get_account_state_by_root(root, address)
            .map_err(|e| format!("{test_key}: reading account {address:#x}: {e}"))?;
        // `for_each_entry` hands an account cached as absent over as the default state.
        let matches = stored == Some(cached)
            || (stored.is_none() && cached == ethrex_common::types::AccountState::default());
        if !matches {
            return Err(format!(
                "{test_key}: the flat state cache holds {cached:?} for account {address:#x} at \
                 {tip:#x}, the store {stored:?}"
            ));
        }
    }
    for (address, key, cached) in slots {
        let stored = store
            .get_storage_at_root(root, address, key)
            .map_err(|e| format!("{test_key}: reading slot {key:#x} of {address:#x}: {e}"))?
            .unwrap_or_default();
        if stored != cached {
            return Err(format!(
                "{test_key}: the flat state cache holds {cached} for slot {key:#x} of \
                 {address:#x} at {tip:#x}, the store {stored}"
            ));
        }
    }
    Ok(())
}

// Helper: run the EF test blocks and verify poststate
async fn run(
    test_key: &str,
    test: &TestUnit,
    blockchain: &Blockchain,
    store: &Store,
    options: &RunOptions,
    rejections: &mut Vec<Rejection>,
) -> Result<(), String> {
    let genesis = store
        .get_block_header(0)
        .map_err(|e| format!("reading the genesis header: {e}"))?
        .ok_or("the store has no genesis header")?;
    let mut head = HeaviestChain::new(&genesis);
    // Execute all blocks in test
    for (index, block_fixture) in test.blocks.iter().enumerate() {
        let expects_exception = block_fixture.expect_exception.is_some();

        // The block imported is the one `rlp` encodes; the decoded fields beside it are
        // informational. A block that does not decode is rejected before import, and has
        // no hash.
        let block = match CoreBlock::decode(block_fixture.rlp.as_ref()) {
            Ok(block) => block,
            Err(error) => {
                rejections.push(Rejection {
                    index,
                    hash: None,
                    error: error.to_string(),
                });
                if !expects_exception {
                    return Err(format!(
                        "Block {index} unexpectedly failed to decode on test: {test_key}, with error {error:?}",
                    ));
                }
                continue;
            }
        };
        let hash = block.hash();
        let bal = if options.withhold_access_lists {
            if block_fixture
                .block()
                .is_some_and(|block| block.block_access_list_data.is_some())
            {
                tracing::debug!(
                    target: WITHHELD_ACCESS_LIST_TARGET,
                    hash = %format_args!("{hash:#x}"),
                    "Withholding the delivered access list"
                );
            }
            None
        } else {
            delivered_access_list(block_fixture.block_access_list(), &block)
        };

        let cache_tip_before = flat_state_cache_tip(blockchain, options);

        // Attempt to add the block as the head of the chain
        let chain_result = blockchain.add_block_pipeline(block.clone(), bal);

        match chain_result {
            Err(error) => {
                rejections.push(Rejection {
                    index,
                    hash: Some(hash),
                    error: error.to_string(),
                });
                if !expects_exception {
                    return Err(format!(
                        "Transaction execution unexpectedly failed on test: {test_key}, with error {error:?}",
                    ));
                }
                let expected_exception = block_fixture.expect_exception.clone().unwrap();
                if options.check_exception_names
                    && !exception_is_expected(expected_exception.clone(), &error)
                {
                    eprintln!(
                        "Warning: Returned exception {error:?} does not match expected {expected_exception:?}",
                    );
                }
                // Expected exception matched — block was rejected, but the test may
                // still expect subsequent blocks to be processed (e.g. fork-transition
                // tests where a block at the pre-fork timestamp fails and a block at
                // the post-fork timestamp succeeds, both built on the same parent).
                // Continue with the next block in the fixture.
                continue;
            }
            Ok(_) => {
                if expects_exception {
                    return Err(format!(
                        "Expected transaction execution to fail in test: {test_key} with error: {:?}",
                        block_fixture.expect_exception.clone()
                    ));
                }
                check_flat_state_cache_applied(
                    test_key,
                    index,
                    blockchain,
                    cache_tip_before,
                    &block,
                )?;
                if !head.moves_to(&block.header)? {
                    continue;
                }
                // Advance fork choice to the new head
                apply_fork_choice(store, hash, hash, hash, None)
                    .await
                    .unwrap();
                settle_forkchoice(store, options.store_mode).await;
            }
        }
    }

    // Final post-state verification
    assert_committed_below_head(test_key, store, options.store_mode).await;
    check_poststate_against_db(test_key, test, store).await;
    Ok(())
}

/// Picks the head as a node does without a consensus client: the block with the most total
/// difficulty, the first one imported among equals. A proof-of-stake block, whose difficulty is
/// zero, is always the new head: the fixtures import those in the order their consensus client
/// would name them.
struct HeaviestChain {
    total_difficulty: HashMap<H256, U256>,
    head: U256,
}

impl HeaviestChain {
    fn new(genesis: &CoreBlockHeader) -> Self {
        Self {
            total_difficulty: HashMap::from([(genesis.hash(), genesis.difficulty)]),
            head: genesis.difficulty,
        }
    }

    /// Whether the imported block with this header becomes the head.
    fn moves_to(&mut self, header: &CoreBlockHeader) -> Result<bool, String> {
        let parent = self
            .total_difficulty
            .get(&header.parent_hash)
            .ok_or_else(|| format!("block {} was imported before its parent", header.number))?;
        let total = *parent + header.difficulty;
        self.total_difficulty.insert(header.hash(), total);
        let heavier = header.difficulty.is_zero() || total > self.head;
        if heavier {
            self.head = total;
        }
        Ok(heavier)
    }
}

/// With a flat state cache, its tip once it has applied every queued block: `None` when
/// the run has no cache, `Some(None)` when the cache has no tip yet.
fn flat_state_cache_tip(blockchain: &Blockchain, options: &RunOptions) -> Option<Option<H256>> {
    options.flat_state_cache.is_some().then(|| {
        let cache = blockchain.flat_state_cache();
        cache.settle();
        cache.tip()
    })
}

/// Checks that an imported `block` that extends the flat state cache's tip (or is the
/// first block the cache sees) was applied to it and is its tip. The cache adopts a
/// block's parent when it attaches, so without this a cache that never applied a block
/// would still end at a stored block. A block on another branch may run on a read-only
/// overlay and leave the tip where it was, so only extensions are checked. The cache also
/// drops a single block's changes past its 32 MiB queue cap; fixture blocks are far below
/// it, and the error names it should one ever reach it.
fn check_flat_state_cache_applied(
    test_key: &str,
    index: usize,
    blockchain: &Blockchain,
    tip_before: Option<Option<H256>>,
    block: &CoreBlock,
) -> Result<(), String> {
    let Some(tip_before) = tip_before else {
        return Ok(());
    };
    if tip_before.is_some_and(|tip| tip != block.header.parent_hash) {
        return Ok(());
    }
    let cache = blockchain.flat_state_cache();
    cache.settle();
    let tip_after = cache.tip();
    let hash = block.hash();
    if tip_after != Some(hash) {
        return Err(format!(
            "{test_key}: block {index} ({hash:#x}) extends the flat state cache's tip \
             {tip_before:?} but the cache is at {tip_after:?} after importing it, so the block \
             was not applied to the cache (or its changes exceeded the cache's queue cap)"
        ));
    }
    Ok(())
}

/// In [`StoreMode::FlatCommit`], waits until the persist worker has committed the layer
/// the forkchoice update made committable, so the next block and the post-state check
/// read the flat rows that commit wrote. The forkchoice update only queues the commit.
///
/// A fixture with an empty genesis has no flat tables to generate at setup; its first
/// commit wakes the generator, which builds them from that state. Wait for it too, so
/// the later blocks read the flat tables rather than racing the generator.
async fn settle_forkchoice(store: &Store, mode: StoreMode) {
    if mode != StoreMode::FlatCommit {
        return;
    }
    store
        .wait_for_persistence_idle()
        .await
        .expect("Failed to wait for the persist worker");
    let committed = store
        .disk_state_root_for_test()
        .expect("Failed to read the disk state root")
        != *EMPTY_TRIE_HASH;
    if committed {
        wait_for_flat_tables(store).await;
    }
}

/// In [`StoreMode::FlatCommit`], panics unless the state on disk is the state of the
/// block [`FLAT_COMMIT_THRESHOLD`] below the head, so the post-state check reads the
/// head's layer over committed flat rows rather than layers all the way down.
async fn assert_committed_below_head(test_key: &str, store: &Store, mode: StoreMode) {
    if mode != StoreMode::FlatCommit {
        return;
    }
    let head = store
        .get_latest_block_number()
        .expect("Failed to read the head number");
    let Some(below) = head.checked_sub(FLAT_COMMIT_THRESHOLD as u64) else {
        return;
    };
    let expected = store
        .get_block_header(below)
        .expect("Failed to read a canonical header")
        .expect("a canonical header below the head")
        .state_root;
    let on_disk = store
        .disk_state_root_for_test()
        .expect("Failed to read the state root on disk");
    assert_eq!(
        on_disk, expected,
        "{test_key}: a flat-commit store's disk is not at block {below}'s state"
    );
}

/// Whether the stateless checks can regenerate the fixture's witnesses from the store.
/// Generating a block's witness re-executes it on its parent's state, which
/// [`StoreMode::FlatCommit`] may have committed past; the other modes keep every
/// fixture state. A flat-commit fixture whose parent states are all still there (a
/// single block on its genesis, say) runs the checks as in any mode.
///
/// A block's parent is the one its `rlp` names, as for the import. A block the fixture
/// expects to be rejected needs no witness and may not decode, so it is passed over; any
/// other block that does not decode is an error, not a reason to skip the checks.
fn witnesses_regenerable(test: &TestUnit, store: &Store, mode: StoreMode) -> Result<bool, String> {
    if mode != StoreMode::FlatCommit {
        return Ok(true);
    }
    for block_fixture in &test.blocks {
        if block_fixture.expect_exception.is_some() {
            continue;
        }
        let block = block_fixture.decoded_block()?;
        if !parent_state_available(store, block.header.parent_hash)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the store still holds the state of the block `parent_hash`.
fn parent_state_available(store: &Store, parent_hash: H256) -> Result<bool, String> {
    let Some(parent) = store
        .get_block_header_by_hash(parent_hash)
        .map_err(|e| format!("reading parent header {parent_hash:#x}: {e}"))?
    else {
        return Ok(false);
    };
    store
        .has_state_root(parent.state_root)
        .map_err(|e| format!("reading parent state {:#x}: {e}", parent.state_root))
}

/// In [`StoreMode::FlatCommit`], commits the head's layer too and checks the post-state
/// again, now read from disk alone. The check above reads through the head's layer,
/// which answers for whatever the head changed (a storage wipe in the last block
/// included), so only this one sees the flat rows the head's commit leaves.
///
/// The post-state check reads only the slots the fixture names, so it also runs the
/// store's integrity check over the committed state: every flat row must match a trie
/// leaf, which catches a row a wipe left behind for a slot written during the fixture.
async fn recheck_with_head_committed(
    test_key: &str,
    test: &TestUnit,
    store: &Store,
    mode: StoreMode,
) {
    if mode != StoreMode::FlatCommit {
        return;
    }
    let head = store
        .get_latest_block_number()
        .expect("Failed to read the head number");
    let head_root = store
        .get_block_header(head)
        .expect("Failed to read the head header")
        .expect("the head header is stored")
        .state_root;
    let on_disk = store
        .disk_state_root_for_test()
        .expect("Failed to read the state root on disk");
    if on_disk != head_root {
        store
            .commit_state_root_to_disk(head_root)
            .await
            .unwrap_or_else(|e| panic!("{test_key}: committing the head's layer failed: {e:?}"));
    }
    if head_root == *EMPTY_TRIE_HASH {
        return;
    }
    // On an empty genesis the head's commit may be the first, which wakes the generator.
    wait_for_flat_tables(store).await;
    let report = store
        .check_integrity(&IntegrityOptions {
            chain: false,
            workers: 1,
            progress_interval: None,
            ..Default::default()
        })
        .unwrap_or_else(|e| panic!("{test_key}: the integrity check failed to run: {e:?}"));
    assert!(
        report.is_consistent(),
        "{test_key}: the committed state is inconsistent: {:?}",
        report.problems
    );
    assert_eq!(
        report.stats.leftover_flat_storage, 0,
        "{test_key}: flat storage rows outlive their account's storage"
    );
    check_poststate_against_db(test_key, test, store).await;
}

/// Tracing target of the event the runner emits when it drops a delivered access
/// list, so a report can tell a dropped list from none.
pub const DROPPED_ACCESS_LIST_TARGET: &str = "ef_tests::dropped_access_list";

/// Tracing target of the event the runner emits when it withholds a block's list
/// (`RunOptions::withhold_access_lists`), so a report can tell a withheld list from
/// a block that has none.
pub const WITHHELD_ACCESS_LIST_TARGET: &str = "ef_tests::withheld_access_list";

/// The access list the fixture delivers with `block`, if the header commits to it.
///
/// Off the engine path a delivered list is a hint, not part of the block: one that
/// does not parse, or whose hash as delivered differs from `block_access_list_hash`,
/// is dropped and the block computes its own, as full sync does with a peer's list.
/// A list the header does commit to is attached even if it is malformed, and the
/// block is then judged with it.
pub fn delivered_access_list(
    delivered: Result<Option<BlockAccessList>, String>,
    block: &CoreBlock,
) -> Option<Arc<BlockAccessList>> {
    let bal = match delivered {
        Ok(None) => return None,
        Ok(Some(bal)) => Some(bal),
        Err(_) => None,
    }
    .filter(|bal| block.header.block_access_list_hash == Some(hash_as_delivered(bal)));
    if bal.is_none() {
        tracing::debug!(
            target: DROPPED_ACCESS_LIST_TARGET,
            hash = %format_args!("{:#x}", block.hash()),
            "Dropping the delivered access list"
        );
    }
    bal.map(Arc::new)
}

/// keccak of the list's RLP in the order given, duplicates and all.
/// `BlockAccessList`'s own encoding sorts every list, so a misordered list would
/// hash like the canonical one.
pub fn hash_as_delivered(bal: &BlockAccessList) -> H256 {
    struct Slot<'a>(&'a SlotChange);
    impl RLPEncode for Slot<'_> {
        fn encode(&self, buf: &mut dyn bytes::BufMut) {
            Encoder::new(buf)
                .encode_field(&self.0.slot)
                .encode_field(&self.0.slot_changes)
                .finish();
        }
    }
    struct Account<'a>(&'a AccountChanges);
    impl RLPEncode for Account<'_> {
        fn encode(&self, buf: &mut dyn bytes::BufMut) {
            let slots: Vec<Slot> = self.0.storage_changes.iter().map(Slot).collect();
            Encoder::new(buf)
                .encode_field(&self.0.address)
                .encode_field(&slots)
                .encode_field(&self.0.storage_reads)
                .encode_field(&self.0.balance_changes)
                .encode_field(&self.0.nonce_changes)
                .encode_field(&self.0.code_changes)
                .finish();
        }
    }
    let accounts: Vec<Account> = bal.accounts().iter().map(Account).collect();
    keccak(accounts.encode_to_vec())
}

/// Whether any block of the fixture carries its access list.
#[cfg(not(feature = "stateless"))]
fn delivers_access_lists(test: &TestUnit) -> bool {
    test.blocks.iter().any(|b| {
        b.block()
            .is_some_and(|block| block.block_access_list_data.is_some())
    })
}

/// Two-pass parallel execution check for Amsterdam tests.
///
/// Pass 1 (sequential): runs every block with `add_block_pipeline_bal` to collect the
/// BAL that each block produces.  Pass 2 (parallel): creates a fresh chain and re-runs every
/// block passing the corresponding BAL so the BAL-warmed parallel path is exercised.  The final
/// post-state of pass 2 must match the expected post-state. Both chains run with
/// `options`, like the one `run` imports with.
#[cfg(not(feature = "stateless"))]
async fn run_two_pass_parallel(
    test_key: &str,
    test: &TestUnit,
    options: &RunOptions,
) -> Result<(), String> {
    // ---- Pass 1: sequential, collect BALs ----
    let store1 = build_store_for_test_with_mode(test, options.store_mode).await;
    let blockchain1 = fixture_blockchain(store1.clone(), options);

    let mut bals: Vec<Arc<BlockAccessList>> = Vec::with_capacity(test.blocks.len());

    for (index, block_fixture) in test.blocks.iter().enumerate() {
        // Skip fixtures that expect an exception — the normal run() already verified them.
        if block_fixture.expect_exception.is_some() {
            return Ok(());
        }

        let block = block_fixture.decoded_block()?;
        let hash = block.hash();

        let tip_before = flat_state_cache_tip(&blockchain1, options);
        let produced_bal = blockchain1
            .add_block_pipeline_bal(block.clone(), None)
            .map_err(|e| format!("Two-pass pass-1 failed for test {test_key}: {e:?}"))?;
        check_flat_state_cache_applied(test_key, index, &blockchain1, tip_before, &block)?;

        apply_fork_choice(&store1, hash, hash, hash, None)
            .await
            .map_err(|e| {
                format!("Two-pass pass-1 fork choice failed for test {test_key}: {e:?}")
            })?;
        settle_forkchoice(&store1, options.store_mode).await;

        // If execution produced no BAL (non-Amsterdam block in a transition test), skip pass 2.
        match produced_bal {
            Some(bal) => bals.push(Arc::new(bal)),
            None => return Ok(()),
        }
    }

    // ---- Pass 2: parallel (BAL-driven), verify post-state ----
    let store2 = build_store_for_test_with_mode(test, options.store_mode).await;
    let blockchain2 = fixture_blockchain(store2.clone(), options);

    for (index, (block_fixture, bal)) in test.blocks.iter().zip(bals.iter()).enumerate() {
        let block = block_fixture.decoded_block()?;
        let hash = block.hash();

        let tip_before = flat_state_cache_tip(&blockchain2, options);
        blockchain2
            .add_block_pipeline(block.clone(), Some(Arc::clone(bal)))
            .map_err(|e| format!("Two-pass pass-2 (parallel) failed for test {test_key}: {e:?}"))?;
        check_flat_state_cache_applied(test_key, index, &blockchain2, tip_before, &block)?;

        apply_fork_choice(&store2, hash, hash, hash, None)
            .await
            .map_err(|e| {
                format!("Two-pass pass-2 fork choice failed for test {test_key}: {e:?}")
            })?;
        settle_forkchoice(&store2, options.store_mode).await;
    }

    // Verify post-state matches expected
    assert_committed_below_head(test_key, &store2, options.store_mode).await;
    check_poststate_against_db(test_key, test, &store2).await;
    if options.flat_state_cache.is_some() {
        check_flat_state_cache(test_key, test, &blockchain2, &store2)?;
    }
    recheck_with_head_committed(test_key, test, &store2, options.store_mode).await;
    Ok(())
}

fn exception_is_expected(
    expected_exceptions: Vec<BlockChainExpectedException>,
    returned_error: &ChainError,
) -> bool {
    expected_exceptions.iter().any(|exception| {
        if let (
            BlockChainExpectedException::TxtException(expected_error_msg),
            ChainError::EvmError(EvmError::Transaction(error_msg))
            | ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(error_msg)),
        ) = (exception, returned_error)
        {
            return (expected_error_msg.to_lowercase() == error_msg.to_lowercase())
                || match_expected_regex(expected_error_msg, error_msg);
        }
        matches!(
            (exception, &returned_error),
            (
                BlockChainExpectedException::BlockException(
                    BlockExpectedException::IncorrectBlobGasUsed
                ),
                ChainError::InvalidBlock(InvalidBlockError::BlobGasUsedMismatch)
            ) | (
                BlockChainExpectedException::BlockException(
                    BlockExpectedException::BlobGasUsedAboveLimit
                ),
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::GasUsedGreaterThanGasLimit
                ))
            ) | (
                BlockChainExpectedException::BlockException(
                    BlockExpectedException::IncorrectExcessBlobGas
                ),
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::ExcessBlobGasIncorrect
                ))
            ) | (
                BlockChainExpectedException::BlockException(
                    BlockExpectedException::IncorrectBlockFormat
                ),
                ChainError::InvalidBlock(_)
            ) | (
                BlockChainExpectedException::BlockException(BlockExpectedException::InvalidRequest),
                ChainError::InvalidBlock(InvalidBlockError::RequestsHashMismatch)
            ) | (
                BlockChainExpectedException::BlockException(
                    BlockExpectedException::SystemContractCallFailed
                ),
                ChainError::EvmError(EvmError::SystemContractCallFailed(_))
            ) | (
                BlockChainExpectedException::BlockException(
                    BlockExpectedException::RlpBlockLimitExceeded
                ),
                ChainError::InvalidBlock(InvalidBlockError::MaximumRlpSizeExceeded(_, _))
            ) | (
                // Legacy tx with out-of-range `v` (or out-of-range `r`/`s`): sender
                // recovery rejects the signature during execution.
                BlockChainExpectedException::InvalidSignature,
                ChainError::EvmError(EvmError::Transaction(_))
                    | ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(_))
            ) | (
                BlockChainExpectedException::Other,
                _ //TODO: Decide whether to support more specific errors.
            ),
        )
    })
}

fn match_expected_regex(expected_error_regex: &str, error_msg: &str) -> bool {
    let Ok(regex) = Regex::new(expected_error_regex) else {
        return false;
    };
    regex.is_match(error_msg)
}

/// Tests the rlp decoding of a block
fn exception_in_rlp_decoding(block_fixture: &BlockWithRLP) -> bool {
    // NOTE: There is a test which validates that an EIP-7702 transaction is not allowed to
    // have the "to" field set to null (create).
    // This test expects an exception to be thrown AFTER the Block RLP decoding, when the
    // transaction is validated. This would imply allowing the "to" field of the
    // EIP-7702 transaction to be null and validating it on the `prepare_execution` LEVM hook.
    //
    // Instead, this approach is taken, which allows for the exception to be thrown on
    // RLPDecoding, so the data type EIP7702Transaction correctly describes the requirement of
    // "to" field to be an Address
    // For more information, please read:
    // - https://eips.ethereum.org/EIPS/eip-7702
    // - https://github.com/lambdaclass/ethrex/pull/2425
    //
    // There is another test which validates the same exact thing, but for an EIP-4844 tx.
    // That test also allows for a "BlockException.RLP_..." error to happen, and that's what is being
    // caught.

    // Decoding_exception_cases = [
    // "BlockException.RLP_",
    // "TransactionException.TYPE_4_TX_CONTRACT_CREATION", ];

    let expects_rlp_exception = block_fixture
        .expect_exception
        .as_ref()
        .unwrap_or(&Vec::new())
        .iter()
        .any(|case| matches!(case, BlockChainExpectedException::RLPException));

    // A typed transaction whose `y_parity` is outside {0, 1} is rejected during
    // sender recovery, so `INVALID_SIGNATURE_VRS` is a legitimate reason for the
    // block to be rejected.
    let expects_invalid_signature = block_fixture
        .expect_exception
        .as_ref()
        .unwrap_or(&Vec::new())
        .iter()
        .any(|case| matches!(case, BlockChainExpectedException::InvalidSignature));

    // A transaction nonce of 2^64 or greater does not fit ethrex's `u64` nonce field
    // (the nonce is a `u64` per the yellow paper / EIP-2681), so it is rejected at RLP
    // decoding with an `InvalidLength` error rather than at validation. EEST's
    // `NONCE_IS_MAX` fixtures (e.g. `tx_max_nonce`, nonce = 2^64) therefore fail decoding
    // here — a legitimate reason for the block to be rejected. (`create_transaction_high_nonce`
    // uses nonce = 2^64-1, which fits `u64`, decodes fine, and is caught later at validation.)
    let expects_nonce_too_high = block_fixture
        .expect_exception
        .as_ref()
        .unwrap_or(&Vec::new())
        .iter()
        .any(|case| matches!(case, BlockChainExpectedException::TxtException(msg) if msg == "Nonce is max"));

    match CoreBlock::decode(block_fixture.rlp.as_ref()) {
        Ok(_) => {
            assert!(!expects_rlp_exception);
            false
        }
        Err(_) => {
            assert!(expects_rlp_exception || expects_invalid_signature || expects_nonce_too_high);
            true
        }
    }
}

pub fn parse_tests(path: &Path) -> HashMap<String, TestUnit> {
    let mut all_tests = HashMap::new();

    if path.is_file() {
        let file_tests = parse_json_file(path);
        all_tests.extend(file_tests);
    } else if path.is_dir() {
        for entry in std::fs::read_dir(path).expect("Failed to read directory") {
            let entry = entry.expect("Failed to get DirEntry");
            let path = entry.path();
            if path.is_dir() {
                let sub_tests = parse_tests(&path); // recursion
                all_tests.extend(sub_tests);
            } else if path.extension().and_then(|s| s.to_str()) == Some("json") {
                let file_tests = parse_json_file(&path);
                all_tests.extend(file_tests);
            }
        }
    } else {
        panic!("Invalid path: not a file or directory");
    }

    all_tests
}

fn parse_json_file(path: &Path) -> HashMap<String, TestUnit> {
    let s = std::fs::read_to_string(path).expect("Unable to read file");
    serde_json::from_str(&s).expect("Unable to parse JSON")
}

/// Creates a new in-memory store, adds the genesis state and sets up its flat
/// key-value tables as [`StoreMode::default`] says.
pub async fn build_store_for_test(test: &TestUnit) -> Store {
    build_store_for_test_with_mode(test, StoreMode::default()).await
}

/// Creates a new in-memory store, adds the genesis state and sets up its flat
/// key-value tables as `mode` says. Panics if the store does not end up in that
/// state, so a mode cannot quietly fall back to trie reads.
pub async fn build_store_for_test_with_mode(test: &TestUnit, mode: StoreMode) -> Store {
    build_store_from_genesis(test.get_genesis(), mode).await
}

/// Creates a new in-memory store holding `genesis`, with its flat key-value tables
/// set up as `mode` says. See [`build_store_for_test_with_mode`].
pub async fn build_store_from_genesis(
    genesis: ethrex_common::types::Genesis,
    mode: StoreMode,
) -> Store {
    let mut store =
        Store::new("store.db", EngineType::InMemory).expect("Failed to build DB for testing");
    let partial_frontier = (mode == StoreMode::FlatPartial).then(|| genesis_frontier(&genesis));
    // The generator needs a state root to start from and an empty state has none, so
    // it does not run on a node whose genesis allocates nothing either: such a
    // fixture's blocks read the trie whatever the mode.
    let empty_state = genesis.alloc.is_empty();
    store
        .add_initial_state(genesis)
        .await
        .expect("Failed to add genesis state");
    if mode == StoreMode::FlatCommit {
        store
            .set_commit_threshold_for_test(FLAT_COMMIT_THRESHOLD)
            .expect("Failed to set the commit threshold");
    }
    if mode == StoreMode::Trie {
        // A trie-mode store never commits a layer. Every commit resumes the flat key-value
        // generator, so a fixture long enough to reach the in-memory commit threshold
        // would otherwise start building the tables under its own blocks.
        store
            .set_commit_threshold_for_test(usize::MAX)
            .expect("Failed to set the commit threshold");
    }
    if mode == StoreMode::Trie || empty_state {
        assert_store_mode(&store, StoreMode::Trie);
        return store;
    }
    generate_flat_tables(&store).await;
    if let Some(frontier) = partial_frontier {
        store
            .rewind_flatkeyvalue_frontier_for_test(&frontier)
            .expect("Failed to rewind the flat key-value frontier");
    }
    assert_store_mode(&store, mode);
    store
}

/// How many blocks below the head a [`StoreMode::FlatCommit`] layer is committed to
/// disk at. With 1, the parent of every block is on disk and the block's own layer
/// is in memory, so each block reads through one layer into the committed state.
///
/// A block built on an ancestor below the committed one would find no state to
/// extend in this mode, as one built more than the node's own threshold below the
/// head does on a node. No fixture in the suite has one; every mode runs all of it.
pub const FLAT_COMMIT_THRESHOLD: usize = 1;

/// Runs the node's flat key-value generator over the genesis state and waits for
/// it to finish, as a node started in full sync mode does before importing blocks.
async fn generate_flat_tables(store: &Store) {
    store
        .generate_flatkeyvalue()
        .expect("Failed to start the flat key-value generator");
    wait_for_flat_tables(store).await;
}

/// Waits until the read paths trust the flat tables: for accounts and, through the
/// wipe-clean flag, for storage slots.
async fn wait_for_flat_tables(store: &Store) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    // The in-memory flags, not the durable marker: the generator raises them last,
    // after it has published its final frontier to the read paths.
    while !store.flatkeyvalue_reads_complete_for_test() || !store.storage_flat_reads_wipe_safe() {
        assert!(
            std::time::Instant::now() < deadline,
            "flat key-value generation did not finish within 60s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// The frontier a [`StoreMode::FlatPartial`] store is rewound to: the leaf path of the
/// median genesis account in hashed order, as the generator records it when it stops
/// right after writing that account (64 nibbles and the leaf terminator). The accounts
/// up to and including it are read through the flat tables, and the accounts after it
/// walk the trie. Storage walks the trie in every account until generation finishes.
pub fn genesis_frontier(genesis: &ethrex_common::types::Genesis) -> Vec<u8> {
    let mut hashes: Vec<H256> = genesis.alloc.keys().map(|a| keccak(a.as_bytes())).collect();
    hashes.sort_unstable();
    let median = hashes.get(hashes.len() / 2).copied().unwrap_or_default();
    account_leaf_path(median)
}

/// The path the generator writes an account's flat row at: its hashed address in
/// nibbles, then the leaf terminator.
fn account_leaf_path(hashed_address: H256) -> Vec<u8> {
    let mut path: Vec<u8> = hashed_address
        .as_bytes()
        .iter()
        .flat_map(|b| [b >> 4, b & 0x0f])
        .collect();
    path.push(16);
    path
}

/// Panics unless the store's flat key-value tables are in the state `mode` sets up.
pub fn assert_store_mode(store: &Store, mode: StoreMode) {
    let durable = store
        .flatkeyvalue_fully_generated()
        .expect("Failed to read the flat key-value marker");
    let in_memory = store.flatkeyvalue_reads_complete_for_test();
    let frontier = store
        .last_written()
        .expect("Failed to read the flat key-value frontier");
    match mode {
        StoreMode::Trie => assert!(
            !durable && !in_memory && frontier.iter().all(|&b| b == 0),
            "a trie-mode store has flat tables (frontier {frontier:?})"
        ),
        StoreMode::Flat | StoreMode::FlatCommit => assert!(
            durable && in_memory && frontier.iter().all(|&b| b == 0xff),
            "a {mode} store's flat tables are not complete (frontier {frontier:?})"
        ),
        StoreMode::FlatPartial => assert!(
            !durable
                && !in_memory
                && frontier.len() == 65
                && frontier[..64].iter().all(|&b| b < 16)
                && frontier[64] == 16,
            "a {mode} store's frontier is not part-way (frontier {frontier:?})"
        ),
    }
}

/// Builds the blocks and a self-generated execution witness for a blockchain
/// test, using ethrex's own execution machinery instead of any witness the
/// fixture might carry. This is the ethrex-native counterpart to the
/// external eth-act `witness-generator-cli` path: it turns a plain EEST
/// `blockchain_test` (genesis/`pre` state + blocks, no embedded witness)
/// into a `(blocks, ExecutionWitness)` pair usable for stateless-execution
/// benchmarking.
///
/// Every block is first driven through `add_block_pipeline` (mirroring
/// `run()`), so that for multi-block tests the parent state of block
/// `i > 0` is already committed to the store before
/// `generate_witness_for_blocks` re-executes every block with a
/// `TrieLogger`. `generate_witness_for_blocks` only has the state at the
/// *first* block's parent available for free (from `build_store_for_test`);
/// its own doc comment notes it otherwise fails on the second block of a
/// batch.
///
/// A test whose blocks include an expected exception (invalid-block test) or
/// that decodes to zero blocks is rejected with an `Err` rather than
/// silently producing a partial/incorrect fixture, so batch callers (e.g.
/// `generate-stress`) can skip it and continue.
pub async fn blocks_and_witness_for_test(
    test: &TestUnit,
) -> Result<(Vec<CoreBlock>, ExecutionWitness), String> {
    let store = build_store_for_test(test).await;
    let blockchain = Blockchain::for_test_harness_with_pool(store.clone(), merkle_pool());

    let mut blocks: Vec<CoreBlock> = Vec::with_capacity(test.blocks.len());
    for block_fixture in test.blocks.iter() {
        if block_fixture.expect_exception.is_some() {
            return Err(
                "test has a block expecting an exception; not a witness-generation target"
                    .to_string(),
            );
        }
        let block = block_fixture.decoded_block()?;
        let hash = block.hash();

        blockchain
            .add_block_pipeline(block.clone(), None)
            .map_err(|e| {
                format!(
                    "add_block_pipeline failed for block {}: {e:?}",
                    block.header.number
                )
            })?;
        apply_fork_choice(&store, hash, hash, hash, None)
            .await
            .map_err(|e| {
                format!(
                    "apply_fork_choice failed for block {}: {e:?}",
                    block.header.number
                )
            })?;

        blocks.push(block);
    }

    if blocks.is_empty() {
        return Err("no blocks".to_string());
    }

    let witness = blockchain
        .generate_witness_for_blocks(&blocks)
        .await
        .map_err(|e| format!("witness gen: {e}"))?;

    Ok((blocks, witness))
}

/// Checks db is correct after setting up initial state
/// Panics if any comparison fails
fn check_prestate_against_db(test_key: &str, test: &TestUnit, db: &Store) {
    let block_number = test.genesis_block_header.number.low_u64();
    let db_block_header = db.get_block_header(block_number).unwrap().unwrap();
    let computed_genesis_block_hash = db_block_header.hash();
    // Check genesis block hash
    assert_eq!(test.genesis_block_header.hash, computed_genesis_block_hash);
    // Check genesis state root
    let test_state_root = test.genesis_block_header.state_root;
    assert_eq!(
        test_state_root, db_block_header.state_root,
        "Mismatched genesis state root for database, test: {test_key}"
    );
    assert!(db.has_state_root(test_state_root).unwrap());
}

/// Checks that all accounts in the post-state are present and have the correct values in the DB
/// Panics if any comparison fails
/// Tests that previously failed the validation stage shouldn't be executed with this function.
async fn check_poststate_against_db(test_key: &str, test: &TestUnit, db: &Store) {
    let latest_block_number = db.get_latest_block_number().unwrap();
    if let Some(post_state) = &test.post_state {
        for (addr, account) in post_state {
            let expected_account: CoreAccount = account.clone().into();
            // Check info
            let db_account_info = db
                .get_account_info(latest_block_number, *addr)
                .await
                .expect("Failed to read from DB")
                .unwrap_or_else(|| {
                    panic!("Account info for address {addr} not found in DB, test:{test_key}")
                });
            assert_eq!(
                db_account_info, expected_account.info,
                "Mismatched account info for address {addr} test:{test_key}"
            );
            // Check code
            let code_hash = expected_account.info.code_hash;
            if code_hash != *EMPTY_KECCAK_HASH {
                // We don't want to get account code if there's no code.
                let db_account_code = db
                    .get_account_code(code_hash)
                    .expect("Failed to read from DB")
                    .unwrap_or_else(|| {
                        panic!(
                            "Account code for code hash {code_hash} not found in DB test:{test_key}"
                        )
                    });
                assert_eq!(
                    db_account_code, expected_account.code,
                    "Mismatched account code for code hash {code_hash} test:{test_key}"
                );
            }
            // Check storage
            for (key, value) in expected_account.storage {
                let db_storage_value = db
                    .get_storage_at(latest_block_number, *addr, key)
                    .expect("Failed to read from DB")
                    .unwrap_or_else(|| {
                        panic!("Storage missing for address {addr} key {key} in DB test:{test_key}")
                    });
                assert_eq!(
                    db_storage_value, value,
                    "Mismatched storage value for address {addr}, key {key} test:{test_key}"
                );
            }
        }
    }
    if let Some(post_state) = &test.post_state {
        check_dropped_state_reads_unset(test_key, test, post_state, db, latest_block_number);
    }
    // Check lastblockhash is in store
    let last_block_number = db.get_latest_block_number().unwrap();
    let last_block_header = db.get_block_header(last_block_number).unwrap().unwrap();
    let last_block_hash = last_block_header.hash();
    assert_eq!(
        test.lastblockhash, last_block_hash,
        "Last block number does not match"
    );

    // State root was already validated by `add_block`.
}

/// Checks that what the pre-state holds and the post-state does not reads as unset at
/// the head: an account the post-state does not list is absent, and a slot it does not
/// list reads zero. The post-state is the whole state, so anything else is a stale value
/// that the store still serves, such as a flat row a storage wipe left behind.
///
/// Every slot is read through the store's own lookup (`get_storage_at`) and through
/// `StoreVmDatabase`, both unpinned and over a pinned state view as block execution
/// uses it, since these consult the layer cache and the flat tables in different ways.
fn check_dropped_state_reads_unset(
    test_key: &str,
    test: &TestUnit,
    post_state: &HashMap<ethrex_common::Address, crate::types::Account>,
    db: &Store,
    head_number: u64,
) {
    let head = db
        .get_block_header(head_number)
        .expect("Failed to read from DB")
        .expect("the head header is stored");
    // Block execution reads through a state view it pins afresh at its parent; other
    // callers (RPC simulation, payload building) open one that is not. Read through both.
    let state_view = db
        .extendable_state_view(head.state_root)
        .expect("Failed to open the head state view")
        .expect("the head state is stored");
    let pinned_db =
        StoreVmDatabase::from_state_view(db.clone(), head.clone(), Arc::new(state_view));
    let vm_db = StoreVmDatabase::new(db.clone(), head).expect("Failed to open the head state");
    for (addr, pre_account) in &test.pre {
        let pre_account: CoreAccount = pre_account.clone().into();
        let post_storage = post_state.get(addr).map(|account| {
            let account: CoreAccount = account.clone().into();
            account.storage
        });
        if post_storage.is_none() {
            for (path, vm_db) in [("execution", &vm_db), ("pinned execution", &pinned_db)] {
                let info = vm_db
                    .get_account_state(*addr)
                    .expect("Failed to read from DB");
                assert!(
                    info.is_none(),
                    "Account {addr:#x} is not in the post-state but the {path} read path \
                     returns {info:?} test:{test_key}"
                );
            }
        }
        for key in pre_account.storage.keys() {
            if post_storage
                .as_ref()
                .is_some_and(|storage| storage.get(key).is_some_and(|v| !v.is_zero()))
            {
                continue;
            }
            let rpc = db
                .get_storage_at(head_number, *addr, *key)
                .expect("Failed to read from DB");
            let execution = vm_db
                .get_storage_slot(*addr, *key)
                .expect("Failed to read from DB");
            let pinned = pinned_db
                .get_storage_slot(*addr, *key)
                .expect("Failed to read from DB");
            for (path, value) in [
                ("store", rpc),
                ("execution", execution),
                ("pinned execution", pinned),
            ] {
                assert!(
                    value.is_none_or(|v| v.is_zero()),
                    "Slot {key:#x} of {addr:#x} is not in the post-state but the {path} read \
                     path returns {value:?} test:{test_key}"
                );
            }
        }
    }
}

async fn re_run_stateless(
    blockchain: Blockchain,
    test: &TestUnit,
    test_key: &str,
) -> Result<(), String> {
    if test.blocks.iter().any(|t| t.expect_exception.is_some()) {
        // The normal run() already verified this test fails correctly, a block that does
        // not decode included, so its blocks are not decoded again here.
        // The stateless prover proves valid block execution, not invalid block rejection.
        return Ok(());
    }

    let blocks = test
        .blocks
        .iter()
        .map(|block_fixture| block_fixture.decoded_block())
        .collect::<Result<Vec<CoreBlock>, String>>()?;

    let execution_witness = blockchain
        .generate_witness_for_blocks(&blocks)
        .await
        .map_err(|err| {
            format!("Failed to create witness for a test that should not fail: {err}")
        })?;

    // A generated witness has no spec wire bytes, so this cannot go through the
    // byte entrypoint; `ExecBackend` was also the only backend able to run an
    // in-memory witness, so the dispatch is gone with it.
    let execute_result = ethrex_guest_program::l1::validate_blocks_statelessly(
        &blocks,
        execution_witness,
        std::sync::Arc::new(ethrex_crypto::NativeCrypto),
    );

    if let Err(e) = execute_result {
        return Err(format!(
            "Expected test: {test_key} to succeed but failed with {e}"
        ));
    }
    Ok(())
}

/// Run stateless execution using the execution witness provided directly in the
/// zkevm fixture, instead of generating one from blockchain execution.
///
/// Each block in the fixture has its own `executionWitness` containing the state
/// trie nodes, codes, and ancestor headers needed for that specific block.
/// Following the spec, we execute each block
/// independently with its own witness.
#[cfg(feature = "stateless")]
async fn run_stateless_from_fixture(test: &TestUnit, test_key: &str) -> Result<(), String> {
    let chain_config = test.network.chain_config();

    for block_fixture in test.blocks.iter() {
        // Skip blocks that expect exceptions — those are already validated by the normal path.
        if block_fixture.expect_exception.is_some() {
            continue;
        }

        let Some(block_data) = block_fixture.block() else {
            continue;
        };

        let block = block_fixture.decoded_block()?;
        let block_number = block.header.number;

        // Absent bytes means "expected to succeed"; malformed bytes are a hard error.
        let expected_valid = match block_data.stateless_output_bytes.as_deref() {
            None => true,
            Some(bytes) => parse_expected_valid_flag(bytes).map_err(|e| {
                format!("Malformed statelessOutputBytes for {test_key} block {block_number}: {e}")
            })?,
        };

        // Prefer the spec wire path — the same entrypoint the released guest ELF
        // runs — and compare the whole 43-byte result rather than peeking at the
        // validity byte. Only blocks that carry BOTH the input and the expected
        // output can go this way; the rest fall through to the witness route
        // below, which is why `parse_expected_valid_flag` is still needed.
        if let (Some(input_hex), Some(output_hex)) = (
            block_data.stateless_input_bytes.as_deref(),
            block_data.stateless_output_bytes.as_deref(),
        ) {
            run_stateless_from_input_bytes(test_key, block_number, input_hex, output_hex)?;
            continue;
        }

        let Some(witness_json) = block_data.execution_witness.as_ref() else {
            continue;
        };

        // Parse and conversion errors must always fail; only the execution outcome is
        // matched against `expected_valid` so the (false, Err(_)) arm below cannot
        // absorb regressions in deserialization or witness conversion.
        let rpc_witness: RpcExecutionWitness = serde_json::from_value(witness_json.clone())
            .map_err(|e| {
                format!("executionWitness parse failed for {test_key} block {block_number}: {e}")
            })?;
        let decoded_headers =
            ethrex_common::types::block_execution_witness::decode_witness_headers(
                &rpc_witness.headers,
            )
            .map_err(|e| {
                format!("witness header decode failed for {test_key} block {block_number}: {e}")
            })?;
        let execution_witness = rpc_witness
            .into_execution_witness(
                *chain_config,
                block_number,
                &decoded_headers,
                &ethrex_crypto::NativeCrypto,
            )
            .map_err(|e| {
                format!("witness conversion failed for {test_key} block {block_number}: {e}")
            })?;

        let exec_result = ethrex_guest_program::l1::validate_blocks_statelessly(
            std::slice::from_ref(&block),
            execution_witness,
            std::sync::Arc::new(ethrex_crypto::NativeCrypto),
        );

        match (expected_valid, exec_result) {
            (true, Ok(_)) | (false, Err(_)) => {}
            (true, Err(e)) => {
                return Err(format!(
                    "Stateless execution from fixture failed for {test_key} block {block_number}: {e}"
                ));
            }
            (false, Ok(_)) => {
                return Err(format!(
                    "Stateless execution from fixture succeeded for {test_key} block \
                     {block_number} but fixture expected it to fail (invalid executionWitness)"
                ));
            }
        }
    }

    Ok(())
}

/// Check the witness *generation* side: for every valid block carrying an
/// `executionWitness`, generate ethrex's own witness from the (already
/// executed) chain and diff its state/codes/headers sections against the
/// fixture's expected witness. `run_stateless_from_fixture` only proves the
/// fixture witness suffices for stateless execution; this proves ethrex
/// would have produced the canonical witness itself.
///
/// Blocks whose `statelessOutputBytes` mark the fixture witness as invalid
/// are skipped — their witness is deliberately corrupted and not a
/// generation target.
#[cfg(feature = "stateless")]
async fn check_witness_generation_against_fixture(
    blockchain: &Blockchain,
    test: &TestUnit,
    test_key: &str,
    mode: StoreMode,
) -> Result<(), String> {
    use std::collections::BTreeSet;

    const MAX_REPORTED_ITEMS: usize = 8;

    // `errors` fail the test; `differences` are reported only. See the note at
    // the comparison below for why a witness need not equal the fixture's.
    let mut errors: Vec<String> = Vec::new();
    let mut differences: Vec<String> = Vec::new();
    for block_fixture in test.blocks.iter() {
        if block_fixture.expect_exception.is_some() {
            continue;
        }
        let Some(block_data) = block_fixture.block() else {
            continue;
        };
        let Some(witness_json) = block_data.execution_witness.as_ref() else {
            continue;
        };
        let expected_valid = match block_data.stateless_output_bytes.as_deref() {
            None => true,
            Some(bytes) => parse_expected_valid_flag(bytes)?,
        };
        if !expected_valid {
            continue;
        }

        let expected: RpcExecutionWitness = serde_json::from_value(witness_json.clone())
            .map_err(|e| format!("executionWitness parse failed for {test_key}: {e}"))?;

        let block = block_fixture.decoded_block()?;
        let block_number = block.header.number;
        // flat-commit may have committed past this block's parent (see
        // `witnesses_regenerable`); the other blocks are still checked.
        if mode == StoreMode::FlatCommit
            && !parent_state_available(blockchain.store(), block.header.parent_hash)
                .map_err(|e| format!("{test_key} block {block_number}: {e}"))?
        {
            continue;
        }
        let generated_witness = blockchain
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .map_err(|e| {
                format!("witness generation failed for {test_key} block {block_number}: {e}")
            })?;

        // Sufficiency: the generated witness must support stateless re-execution
        // of the block on its own, independent of how close it is to canonical.
        let exec_result = ethrex_guest_program::l1::validate_blocks_statelessly(
            std::slice::from_ref(&block),
            generated_witness.clone(),
            std::sync::Arc::new(ethrex_crypto::NativeCrypto),
        );
        if let Err(e) = exec_result {
            errors.push(format!(
                "{test_key} block {block_number}: generated witness INSUFFICIENT for \
                 stateless execution: {e}"
            ));
        }

        let generated = RpcExecutionWitness::try_from(generated_witness).map_err(|e| {
            format!("witness conversion failed for {test_key} block {block_number}: {e}")
        })?;

        for (section, got, exp) in [
            ("state", &generated.state, &expected.state),
            ("codes", &generated.codes, &expected.codes),
            ("headers", &generated.headers, &expected.headers),
        ] {
            // Order-insensitive comparison: canonical ordering is enforced at
            // serialization (`RpcExecutionWitness::try_from`), and some
            // fixtures (witness_validation `*_unsorted_but_complete`)
            // deliberately ship non-canonical order to test consumer leniency.
            let mut got_sorted: Vec<&[u8]> = got.iter().map(|b| b.as_ref()).collect();
            let mut exp_sorted: Vec<&[u8]> = exp.iter().map(|b| b.as_ref()).collect();
            got_sorted.sort();
            exp_sorted.sort();
            if got_sorted == exp_sorted {
                continue;
            }
            let got_set: BTreeSet<&[u8]> = got_sorted.iter().copied().collect();
            let exp_set: BTreeSet<&[u8]> = exp_sorted.iter().copied().collect();
            let missing: Vec<&&[u8]> = exp_set.difference(&got_set).collect();
            let extra: Vec<&&[u8]> = got_set.difference(&exp_set).collect();
            if missing.is_empty() && extra.is_empty() {
                differences.push(format!(
                    "{test_key} block {block_number} {section}: same item set but \
                     different multiplicity (generated {}, fixture {})",
                    got.len(),
                    exp.len()
                ));
                continue;
            }
            let fmt_items = |items: &[&&[u8]]| {
                let shown: Vec<String> = items
                    .iter()
                    .take(MAX_REPORTED_ITEMS)
                    .map(|b| describe_witness_item(section, b))
                    .collect();
                let suffix = if items.len() > MAX_REPORTED_ITEMS {
                    format!(" …and {} more", items.len() - MAX_REPORTED_ITEMS)
                } else {
                    String::new()
                };
                format!("{}{}", shown.join(", "), suffix)
            };
            let mut msg = format!(
                "{test_key} block {block_number} {section}: generated {} items, fixture {}.",
                got.len(),
                exp.len()
            );
            if !missing.is_empty() {
                msg.push_str(&format!(
                    " missing from generated: [{}]",
                    fmt_items(&missing)
                ));
            }
            if !extra.is_empty() {
                msg.push_str(&format!(" extra in generated: [{}]", fmt_items(&extra)));
            }
            // Reported, not failed. A witness only has to be *sufficient*, which
            // is asserted above by re-executing with it; it does not have to
            // equal the fixture's. EEST ships `validation_codes_extra_unused_bytecode`
            // (and the `state`/`headers` equivalents) precisely to pin that a
            // witness carrying extra unused items is valid, so neither direction
            // of this difference is a defect. Upstream bundles differ in policy
            // too: the zkevm conformance set excludes bytecode created inside the
            // block, while the zkevm-benchmark set includes it, so requiring
            // equality fails whichever one the client does not happen to mirror.
            differences.push(msg);
        }
    }

    if !differences.is_empty() {
        eprintln!(
            "note: {test_key} witness differs from the fixture's (both valid; the \
             generated one is proven sufficient above):\n{}",
            differences.join("\n")
        );
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "generated witness is not usable for stateless execution:\n{}",
            errors.join("\n")
        ))
    }
}

/// Render a witness item for mismatch reports: headers decode to their block
/// number, other sections show a hex prefix and length.
#[cfg(feature = "stateless")]
fn describe_witness_item(section: &str, bytes: &[u8]) -> String {
    if section == "headers"
        && let Ok(header) = CoreBlockHeader::decode(bytes)
    {
        return format!("header #{} ({} bytes)", header.number, bytes.len());
    }
    let prefix = hex::encode(&bytes[..bytes.len().min(8)]);
    format!("0x{prefix}… ({} bytes)", bytes.len())
}

/// Check every `engineNewPayloads` entry of a `blockchain_test_engine` fixture
/// file that carries stateless bytes: its `statelessInputBytes` must produce its
/// `statelessOutputBytes`.
///
/// Engine fixtures are a superset of the `blockchain_test` ones for stateless
/// purposes. They carry every stateless input the RLP-block fixtures do, plus the
/// payload mutations that only exist at the Engine API layer, such as a tampered
/// block access list or slot number, which cannot be expressed as an RLP block.
/// Only the bytes contract is checked here: the node-side execution of the same
/// payloads is the engine runner's job.
#[cfg(feature = "stateless")]
pub fn check_engine_stateless_bytes(path: &Path) -> datatest_stable::Result<()> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EngineFixture {
        #[serde(default)]
        engine_new_payloads: Vec<EnginePayload>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EnginePayload {
        #[serde(default)]
        params: Vec<serde_json::Value>,
        stateless_input_bytes: Option<String>,
        stateless_output_bytes: Option<String>,
    }

    let raw = std::fs::read_to_string(path)?;
    let fixtures: HashMap<String, EngineFixture> = serde_json::from_str(&raw)?;

    let mut failures = Vec::new();
    for (test_key, fixture) in &fixtures {
        for payload in &fixture.engine_new_payloads {
            let (Some(input), Some(output)) = (
                payload.stateless_input_bytes.as_deref(),
                payload.stateless_output_bytes.as_deref(),
            ) else {
                continue;
            };
            // `params[0]` is the execution payload; its block number only labels
            // a failure, so an unreadable one falls back to 0 rather than failing.
            let block_number = payload
                .params
                .first()
                .and_then(|execution_payload| execution_payload.get("blockNumber"))
                .and_then(|number| number.as_str())
                .and_then(|hex| u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok())
                .unwrap_or_default();
            if let Err(e) = run_stateless_from_input_bytes(test_key, block_number, input, output) {
                failures.push(e);
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n").into())
    }
}

/// Run a fixture's `statelessInputBytes` (2-byte BE schema-id followed by
/// SSZ-encoded `SszStatelessInput`) through the canonical-input path the
/// production guest binary uses.
#[cfg(feature = "stateless")]
fn run_stateless_from_input_bytes(
    test_key: &str,
    block_number: u64,
    input_hex: &str,
    expected_output_hex: &str,
) -> Result<(), String> {
    use ethrex_guest_program::l1::run_stateless_guest;

    let decode = |label: &str, hex_str: &str| {
        let trimmed = hex_str.strip_prefix("0x").unwrap_or(hex_str);
        hex::decode(trimmed).map_err(|e| {
            format!("{label} hex decode failed for {test_key} block {block_number}: {e}")
        })
    };

    let input = decode("statelessInputBytes", input_hex)?;
    let expected = decode("statelessOutputBytes", expected_output_hex)?;

    let actual = run_stateless_guest(&input, std::sync::Arc::new(ethrex_crypto::NativeCrypto));

    if actual != expected {
        return Err(format!(
            "statelessOutputBytes mismatch for {test_key} block {block_number}:\n  \
             expected 0x{}\n  actual   0x{}",
            hex::encode(&expected),
            hex::encode(&actual),
        ));
    }
    Ok(())
}

/// Decode the `valid` byte (index 32) from a zkevm-fixture `statelessOutputBytes` hex
/// string, encoded as `new_payload_request_root (32 B) ++ valid (1 B) ++ padding`.
#[cfg(feature = "stateless")]
fn parse_expected_valid_flag(hex: &str) -> Result<bool, String> {
    let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
    let byte_hex = trimmed.get(64..66).ok_or_else(|| {
        format!(
            "expected at least 33 bytes (66 hex chars), got {} hex chars",
            trimmed.len()
        )
    })?;
    let byte = u8::from_str_radix(byte_hex, 16)
        .map_err(|e| format!("invalid hex at byte 32 ({byte_hex:?}): {e}"))?;
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        n => Err(format!(
            "invalid validity byte 0x{n:02x} (expected 0x00 or 0x01)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::{
        H160, H256,
        types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
    };

    fn amsterdam_genesis() -> Genesis {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/l1-bal.json"
        ));
        Genesis::try_from(genesis_path).expect("Failed to load genesis")
    }

    async fn amsterdam_store() -> Store {
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(amsterdam_genesis())
            .await
            .expect("Failed to add genesis");
        store
    }

    /// The values of `EF_TESTS_FLAT_STATE_CACHE` the runner accepts and rejects.
    #[test]
    fn flat_state_cache_env_values() {
        assert_eq!(parse_flat_state_cache(""), Ok(None));
        assert_eq!(parse_flat_state_cache("  "), Ok(None));
        assert_eq!(
            parse_flat_state_cache("tiny"),
            Ok(Some(TINY_FLAT_STATE_CACHE))
        );
        assert_eq!(
            parse_flat_state_cache("51200, 0"),
            Ok(Some(FlatStateCacheBudget {
                slot_bytes: 51200,
                account_bytes: 0,
            }))
        );
        assert!(parse_flat_state_cache("0,0").is_err());
        assert!(parse_flat_state_cache("small").is_err());
        assert!(parse_flat_state_cache("1,x").is_err());
    }

    /// The `tiny` budget gives the fixture's blockchain a cache of one slot and one account
    /// a shard: enough to run, small enough that a second key in a shard evicts the first.
    /// Fails if the cache's entry or table sizes change so that `tiny` holds none, or more
    /// than one, of either.
    #[tokio::test]
    async fn tiny_flat_state_cache_holds_one_entry_a_shard() {
        let options = RunOptions {
            flat_state_cache: Some(TINY_FLAT_STATE_CACHE),
            ..RunOptions::default()
        };
        let blockchain = fixture_blockchain(amsterdam_store().await, &options);
        let cache = blockchain.flat_state_cache();
        assert_eq!(cache.budget(), TINY_FLAT_STATE_CACHE);
        let debug = format!("{cache:?}");
        assert!(
            debug.contains("slot_max_entries: 1,") && debug.contains("account_max_entries: 1,"),
            "{debug}"
        );
        // Without the option the in-memory store's default leaves the cache off.
        let blockchain = fixture_blockchain(amsterdam_store().await, &RunOptions::default());
        assert!(!blockchain.flat_state_cache().is_enabled());
    }

    /// An empty Amsterdam block on top of genesis and the access list it commits to.
    async fn amsterdam_block() -> (CoreBlock, BlockAccessList) {
        let store = amsterdam_store().await;
        let blockchain = Blockchain::for_test_harness_with_pool(store.clone(), merkle_pool());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: Some(1),
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let block_template = create_payload(&args, &store, Bytes::new()).unwrap();
        let result = blockchain.build_payload(block_template).unwrap();
        let bal = result
            .block_access_list
            .expect("an Amsterdam block records an access list");
        (result.payload, bal)
    }

    async fn import(
        block: &CoreBlock,
        bal: Option<Arc<BlockAccessList>>,
        bal_parallel_exec: bool,
    ) -> Result<(), ChainError> {
        let mut blockchain =
            Blockchain::for_test_harness_with_pool(amsterdam_store().await, merkle_pool());
        blockchain.options.bal_parallel_exec_enabled = bal_parallel_exec;
        blockchain
            .add_block_pipeline(block.clone(), bal)
            .map(|_| ())
    }

    /// A delivered list the header does not commit to as delivered is dropped, and the
    /// block imports without it in both modes. One the header does commit to is
    /// attached, even out of order, and then judged with the block.
    #[tokio::test]
    async fn a_mismatched_delivered_list_is_dropped_and_the_block_imports() {
        let (block, bal) = amsterdam_block().await;
        // The block-start system calls touch several accounts, so the list can be
        // both shortened and reordered.
        assert!(bal.accounts().len() >= 2);
        let mut dropped = bal.accounts().to_vec();
        dropped.pop();
        let dropped = BlockAccessList::from_accounts(dropped);
        let mut reordered = bal.accounts().to_vec();
        reordered.reverse();
        let reordered = BlockAccessList::from_accounts(reordered);

        // For a list in canonical order the hash as delivered is the commitment.
        assert_eq!(
            Some(hash_as_delivered(&bal)),
            block.header.block_access_list_hash
        );
        assert!(delivered_access_list(Ok(Some(bal)), &block).is_some());
        // Attached, the shortened list fails the block on the parallel executor; that
        // is what dropping it avoids.
        assert!(
            import(&block, Some(Arc::new(dropped.clone())), true)
                .await
                .is_err()
        );

        for (name, delivered) in [
            ("an account dropped", Ok(Some(dropped))),
            ("accounts reordered", Ok(Some(reordered.clone()))),
            ("a list that does not parse", Err("unparseable".to_string())),
        ] {
            let used = delivered_access_list(delivered, &block);
            assert!(used.is_none(), "{name}: the list must be dropped");
            for parallel in [true, false] {
                let result = import(&block, used.clone(), parallel).await;
                assert!(
                    result.is_ok(),
                    "{name}, parallel={parallel}: the block must import, got {result:?}"
                );
            }
        }

        // A header committing to the reordered bytes gets the reordered list, which
        // makes the block invalid.
        let mut committed = block.clone();
        committed.header.block_access_list_hash = Some(hash_as_delivered(&reordered));
        let used = delivered_access_list(Ok(Some(reordered)), &committed);
        assert!(
            used.is_some(),
            "a list the header commits to must be attached"
        );
        for parallel in [true, false] {
            let result = import(&committed, used.clone(), parallel).await;
            assert!(
                result.is_err(),
                "parallel={parallel}: a block committing to a misordered list must be rejected"
            );
        }
    }

    /// `header` in a fixture's JSON header encoding.
    fn fixture_header(header: &CoreBlockHeader) -> serde_json::Value {
        let quantity = |value: u64| ethrex_common::U256::from(value);
        serde_json::json!({
            "bloom": header.logs_bloom,
            "coinbase": header.coinbase,
            "difficulty": header.difficulty,
            "extraData": format!("0x{}", hex::encode(&header.extra_data)),
            "gasLimit": quantity(header.gas_limit),
            "gasUsed": quantity(header.gas_used),
            "hash": header.hash(),
            "mixHash": header.prev_randao,
            "nonce": ethrex_common::H64::from_low_u64_be(header.nonce),
            "number": quantity(header.number),
            "parentHash": header.parent_hash,
            "receiptTrie": header.receipts_root,
            "stateRoot": header.state_root,
            "timestamp": quantity(header.timestamp),
            "transactionsTrie": header.transactions_root,
            "uncleHash": header.ommers_hash,
            "baseFeePerGas": header.base_fee_per_gas.map(quantity),
            "withdrawalsRoot": header.withdrawals_root,
            "blobGasUsed": header.blob_gas_used.map(quantity),
            "excessBlobGas": header.excess_blob_gas.map(quantity),
            "parentBeaconBlockRoot": header.parent_beacon_block_root,
            "requestsHash": header.requests_hash,
            "blockAccessListHash": header.block_access_list_hash,
            "slotNumber": header.slot_number.map(quantity),
        })
    }

    /// A fixture with `blocks` on the Amsterdam genesis, whose head is `last_block_hash`.
    fn fixture(blocks: serde_json::Value, last_block_hash: H256) -> TestUnit {
        let genesis = amsterdam_genesis();
        let genesis_block = genesis.get_block();
        serde_json::from_value(serde_json::json!({
            "blocks": blocks,
            "genesisBlockHeader": fixture_header(&genesis_block.header),
            "genesisRLP": format!("0x{}", hex::encode(genesis_block.encode_to_vec())),
            "lastblockhash": last_block_hash,
            "network": "Amsterdam",
            "pre": genesis.alloc,
            "sealEngine": "NoProof",
        }))
        .expect("the fixture parses")
    }

    /// `block`, which has no transactions, as a fixture block whose JSON header names
    /// `json_parent` as its parent whatever its RLP names.
    fn fixture_block(block: &CoreBlock, json_parent: H256) -> serde_json::Value {
        let mut header = fixture_header(&block.header);
        header["parentHash"] = serde_json::json!(json_parent);
        serde_json::json!({
            "rlp": format!("0x{}", hex::encode(block.encode_to_vec())),
            "blockHeader": header,
            "transactions": [],
            "withdrawals": [],
        })
    }

    /// The block a fixture's `rlp` encodes is the one imported; the decoded fields beside
    /// it are informational. Here the block's JSON lists a transaction that its RLP body
    /// does not hold, so the fixture passes only if the runner imports the RLP block: the
    /// JSON block's transactions do not match its header, and it is rejected.
    #[tokio::test]
    async fn the_runner_imports_the_block_its_rlp_encodes_not_its_json() {
        let (block, _) = amsterdam_block().await;
        assert!(block.body.transactions.is_empty());
        let transaction = serde_json::json!({
            "type": "0x00",
            "nonce": "0x00",
            "gasPrice": "0x0a",
            "gasLimit": "0x5208",
            "to": "0x00000000000000000000000000000000000000aa",
            "value": "0x01",
            "data": "0x",
            "v": "0x1b",
            "r": "0x01",
            "s": "0x01",
        });
        let test = fixture(
            serde_json::json!([{
                "rlp": format!("0x{}", hex::encode(block.encode_to_vec())),
                "blockHeader": fixture_header(&block.header),
                "transactions": [transaction],
                "withdrawals": [],
            }]),
            block.hash(),
        );

        let block_fixture = &test.blocks[0];
        let json_block: CoreBlock = block_fixture
            .block()
            .expect("the block's JSON parses")
            .clone()
            .into();
        assert_eq!(json_block.body.transactions.len(), 1);
        assert_eq!(block_fixture.decoded_block(), Ok(block.clone()));
        assert!(
            import(&json_block, None, false).await.is_err(),
            "the JSON block must be invalid, or this test cannot tell the two apart"
        );

        let options = RunOptions::default();
        let store = amsterdam_store().await;
        let blockchain = fixture_blockchain(store.clone(), &options);
        let mut rejections = Vec::new();
        let result = run(
            "rlp_body",
            &test,
            &blockchain,
            &store,
            &options,
            &mut rejections,
        )
        .await;
        assert_eq!(result, Ok(()), "rejections: {rejections:?}");
        assert!(rejections.is_empty(), "{rejections:?}");
    }

    /// The stateless re-run leaves a fixture that expects a block to be rejected to the
    /// stateful run, before decoding any block: a block that is expected not to decode is
    /// no error of the fixture.
    #[tokio::test]
    async fn the_stateless_rerun_skips_a_fixture_expecting_a_block_not_to_decode() {
        let test = fixture(
            serde_json::json!([{
                "rlp": "0xdeadbeef",
                "expectException": "BlockException.RLP_STRUCTURES_ENCODING",
            }]),
            H256::zero(),
        );
        assert!(test.blocks[0].decoded_block().is_err());

        let blockchain =
            Blockchain::for_test_harness_with_pool(amsterdam_store().await, merkle_pool());
        assert_eq!(
            re_run_stateless(blockchain, &test, "undecodable_block").await,
            Ok(())
        );
    }

    /// Whether a flat-commit run can regenerate its witnesses depends on the parents the
    /// blocks' RLP names. Here the JSON names one the store does not have, and going by it
    /// would skip the stateless re-run. A block expected to be rejected is passed over
    /// without decoding it, while one expected to import that does not decode is an error.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_flat_commit_run_looks_up_the_parent_the_rlp_names_not_the_json() {
        let (block, _) = amsterdam_block().await;
        let mut test = fixture(
            serde_json::json!([
                fixture_block(&block, H256::repeat_byte(0xab)),
                {
                    "rlp": "0xdeadbeef",
                    "expectException": "BlockException.RLP_STRUCTURES_ENCODING",
                },
            ]),
            block.hash(),
        );
        let mode = StoreMode::FlatCommit;
        let store = build_store_for_test_with_mode(&test, mode).await;

        let json_header = &test.blocks[0].block().unwrap().block_header;
        assert_eq!(
            parent_state_available(&store, json_header.parent_hash),
            Ok(false),
            "the JSON parent must be unknown, or this test cannot tell the two apart"
        );
        assert_eq!(witnesses_regenerable(&test, &store, mode), Ok(true));

        test.blocks[1].expect_exception = None;
        assert!(witnesses_regenerable(&test, &store, mode).is_err());
    }

    /// A flat-commit run whose JSON names an unknown parent still re-runs its blocks
    /// statelessly. Two blocks on the same parent show it: each of them imports, so the
    /// stateful run passes, but one does not follow the other, so the re-run cannot make a
    /// witness for them. A run that skipped the re-run would pass both fixtures.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_flat_commit_run_reruns_statelessly_whatever_parent_the_json_names() {
        let (block, _) = amsterdam_block().await;
        let mut sibling = block.clone();
        sibling.header.extra_data = Bytes::from_static(b"sibling");
        // The clone also holds the hash cached for `block`.
        sibling.header.hash = Default::default();
        assert_ne!(sibling.hash(), block.hash());

        let options = RunOptions {
            store_mode: StoreMode::FlatCommit,
            ..RunOptions::default()
        };
        let unknown_parent = H256::repeat_byte(0xab);
        let run_blocks = async |blocks: &[&CoreBlock]| {
            let json: Vec<_> = blocks
                .iter()
                .map(|block| fixture_block(block, unknown_parent))
                .collect();
            let head = blocks.last().unwrap().hash();
            let test = fixture(serde_json::json!(json), head);
            run_ef_test("unknown_parent", &test, true, &options, &mut Vec::new()).await
        };

        assert_eq!(run_blocks(&[&block]).await, Ok(()));
        let error = run_blocks(&[&block, &sibling]).await.unwrap_err();
        assert!(
            error.starts_with("Failed to create witness for a test that should not fail"),
            "the error must come from the stateless re-run, got: {error}"
        );
    }

    /// A genesis with `n` accounts, each with code and a few storage slots, so the
    /// flat tables hold account and storage rows on both sides of the frontier.
    fn genesis_with_storage(n: u64) -> Genesis {
        let mut genesis = Genesis::default();
        for i in 1..=n {
            let account = ethrex_common::types::GenesisAccount {
                code: Bytes::from_static(&[0x60, 0x00, 0x54, 0x00]),
                storage: (1..=3u64)
                    .map(|slot| {
                        (
                            ethrex_common::U256::from(slot),
                            ethrex_common::U256::from(i * 10 + slot),
                        )
                    })
                    .collect(),
                balance: ethrex_common::U256::from(i),
                nonce: 1,
            };
            genesis.alloc.insert(H160::from_low_u64_be(i), account);
        }
        genesis
    }

    // The drift guard: the EF suite runs with flat tables unless asked not to, and
    // each mode really leaves the store's flat tables where it says. If the store
    // stops building them, or the runner stops asking for them, these fail rather
    // than the suite quietly going back to trie-only reads.
    #[test]
    fn the_suite_runs_on_complete_flat_tables_by_default() {
        assert_eq!(StoreMode::default(), StoreMode::Flat);
        assert_eq!(RunOptions::default().store_mode, StoreMode::Flat);
    }

    #[test]
    fn store_modes_parse_from_their_names() {
        for mode in StoreMode::ALL {
            assert_eq!(mode.name().parse::<StoreMode>(), Ok(mode));
        }
        assert!("flat_partial".parse::<StoreMode>().is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_store_mode_sets_up_the_flat_tables_it_names() {
        let genesis = genesis_with_storage(8);
        for mode in StoreMode::ALL {
            // Panics if the flat tables are not in the state `mode` names.
            let store = build_store_from_genesis(genesis.clone(), mode).await;
            assert_store_mode(&store, mode);

            // Whatever the mode, every read returns the genesis state.
            for (address, account) in &genesis.alloc {
                let info = store
                    .get_account_info(0, *address)
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("{mode}: account {address:#x} missing"));
                assert_eq!(info.balance, account.balance, "{mode}: {address:#x}");
                for (slot, value) in &account.storage {
                    let read = store
                        .get_storage_at(0, *address, H256(slot.to_big_endian()))
                        .unwrap();
                    assert_eq!(read, Some(*value), "{mode}: {address:#x} slot {slot}");
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_genesis_state_reads_the_trie_in_every_mode() {
        for mode in StoreMode::ALL {
            let store = build_store_from_genesis(Genesis::default(), mode).await;
            assert_store_mode(&store, StoreMode::Trie);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_partial_frontier_splits_the_genesis_accounts() {
        let genesis = genesis_with_storage(8);
        let frontier = genesis_frontier(&genesis);
        let mut paths: Vec<Vec<u8>> = genesis
            .alloc
            .keys()
            .map(|a| account_leaf_path(keccak(a.as_bytes())))
            .collect();
        paths.sort();
        let flat = paths.iter().filter(|p| **p <= frontier).count();
        assert_eq!(
            flat, 5,
            "the accounts up to and including the median are read through the flat tables"
        );
        // The frontier is an account the generator wrote, as when it stops between two
        // accounts: that account's own row stays, and its slots walk the trie.
        assert!(paths.contains(&frontier));

        let store = build_store_from_genesis(genesis, StoreMode::FlatPartial).await;
        assert_eq!(store.last_written().unwrap(), frontier);
    }
}
