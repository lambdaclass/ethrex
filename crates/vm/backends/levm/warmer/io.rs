use super::discovery::WarmMisses;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::seeded_hash::SeededHashSet;
use ethrex_common::types::Code;
use ethrex_common::{Address, H256};
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::db::{Database, FetchedState};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Threads reading state for warming. They wait on the disk rather than compute, so there
/// are far more of them than cores: a drive answers many reads at once, and each thread has
/// one in flight.
#[cfg(feature = "rayon")]
const WARM_IO_THREADS: usize = 64;

#[cfg(feature = "rayon")]
type WarmIoJob = Box<dyn FnOnce() + Send + 'static>;

/// Plain threads sleeping on a queue, rather than a rayon pool: idle rayon workers spin
/// looking for work, and with this many of them the spinning would take cores from
/// execution.
#[cfg(feature = "rayon")]
fn spawn_io_threads(name: &str, count: usize) -> Option<std::sync::mpsc::Sender<WarmIoJob>> {
    let (sender, receiver) = std::sync::mpsc::channel::<WarmIoJob>();
    let receiver = Arc::new(std::sync::Mutex::new(receiver));
    for i in 0..count {
        let receiver = receiver.clone();
        std::thread::Builder::new()
            .name(format!("{name}-{i}"))
            .spawn(move || {
                loop {
                    let job = match receiver.lock() {
                        Ok(receiver) => receiver.recv(),
                        Err(_) => return,
                    };
                    let Ok(job) = job else { return };
                    // A failed read only leaves a key cold; keep the thread.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .ok()?;
    }
    Some(sender)
}

/// Queue for the reads warming waits on (discovery fetches).
#[cfg(feature = "rayon")]
fn warm_io_queue() -> Option<&'static std::sync::mpsc::Sender<WarmIoJob>> {
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::Sender<WarmIoJob>>> =
        std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| spawn_io_threads("warm-io", WARM_IO_THREADS))
        .as_ref()
}

/// Threads for warming nobody waits on, such as trie paths. Kept apart from
/// [`warm_io_queue`] so its large batches never sit ahead of a discovery fetch.
#[cfg(feature = "rayon")]
const BACKGROUND_IO_THREADS: usize = 16;

#[cfg(feature = "rayon")]
fn background_io_queue() -> Option<&'static std::sync::mpsc::Sender<WarmIoJob>> {
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::Sender<WarmIoJob>>> =
        std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| spawn_io_threads("warm-bg", BACKGROUND_IO_THREADS))
        .as_ref()
}

/// Runs `task` on the warming I/O threads without waiting for it: for cache warming whose
/// result nobody waits on, such as reading the trie paths a block will write.
#[cfg(feature = "rayon")]
pub fn spawn_warm_io(task: impl FnOnce() + Send + 'static) {
    let job: WarmIoJob = Box::new(task);
    if let Some(queue) = background_io_queue().or_else(warm_io_queue)
        && let Err(std::sync::mpsc::SendError(job)) = queue.send(job)
    {
        job();
    }
}

/// Counts outstanding warming reads; the last one to finish (or unwind) wakes the waiter.
#[cfg(feature = "rayon")]
struct WarmIoLatch {
    pending: std::sync::Mutex<usize>,
    done: std::sync::Condvar,
}

#[cfg(feature = "rayon")]
struct WarmIoLatchGuard(Arc<WarmIoLatch>);

#[cfg(feature = "rayon")]
impl Drop for WarmIoLatchGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.0.pending.lock() {
            *pending = pending.saturating_sub(1);
            if *pending == 0 {
                self.0.done.notify_all();
            }
        }
    }
}

/// Called with the storage slots and accounts a warming unit wrote, as it finishes.
#[cfg(feature = "rayon")]
pub type WarmWritesSink<'a> = &'a (dyn Fn(Vec<(Address, H256)>, Vec<Address>) + Sync);

/// The slots and accounts whose values a warming run changed from the parent state.
#[cfg(feature = "rayon")]
pub(super) fn speculative_writes(db: &GeneralizedDatabase) -> (Vec<(Address, H256)>, Vec<Address>) {
    let mut slots = Vec::new();
    let mut accounts = Vec::new();
    for (address, account) in db.current_accounts_state.iter() {
        if account.is_unmodified() {
            continue;
        }
        let initial = db.initial_accounts_state.get(address);
        let written_before = slots.len();
        for (key, value) in &account.storage {
            if initial.and_then(|initial| initial.storage.get(key)) != Some(value) {
                slots.push((*address, *key));
            }
        }
        let info_changed = initial.is_none_or(|initial| {
            initial.info.balance != account.info.balance
                || initial.info.nonce != account.info.nonce
                || initial.info.code_hash != account.info.code_hash
        });
        if info_changed || slots.len() > written_before {
            accounts.push(*address);
        }
    }
    (slots, accounts)
}

/// Share of recent warming reads that went to the disk, in parts per million: a moving average
/// that starts at all of them, so a node assumes its store is cold until reads say otherwise.
#[cfg(feature = "rayon")]
static DISK_READ_SHARE_PPM: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1_000_000);

/// Read time above which a read is taken to have gone to the disk rather than to memory.
#[cfg(feature = "rayon")]
const DISK_READ_NANOS: u128 = 50_000;

/// Share of disk reads above which warming runs discovery passes.
#[cfg(feature = "rayon")]
const COLD_STORE_SHARE_PPM: u64 = 50_000;

#[cfg(feature = "rayon")]
fn record_read_latency(elapsed: std::time::Duration) {
    let sample = if elapsed.as_nanos() > DISK_READ_NANOS {
        1_000_000
    } else {
        0
    };
    let _ = DISK_READ_SHARE_PPM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |share| {
        Some(share - share / 64 + sample / 64)
    });
}

/// The share of recent warming reads that went to the disk, in parts per million.
#[cfg(feature = "rayon")]
pub(super) fn disk_read_share_ppm() -> u64 {
    DISK_READ_SHARE_PPM.load(Ordering::Relaxed)
}

/// Whether warming reads have lately been going to the disk, which is when discovery passes
/// pay for rerunning transactions.
#[cfg(feature = "rayon")]
pub(super) fn store_reads_are_cold() -> bool {
    DISK_READ_SHARE_PPM.load(Ordering::Relaxed) > COLD_STORE_SHARE_PPM
}

/// Below this many keys of one kind, a discovery round reads each key in its own job. A
/// batch read answers its keys only once all of them are read: on a cold store, 20 keys
/// read in batches of 16 took twice as long as 20 separate reads.
#[cfg(feature = "rayon")]
const DISCOVERY_POINT_READS_BELOW: usize = 64;

/// Keys per job once a round has [`DISCOVERY_POINT_READS_BELOW`] keys of one kind, taken in
/// key order and read with the store's batch read. On a cold store, from 100 keys up, batches
/// of 16 slots of the same accounts took 0.73 to 0.89 of the time of separate reads, since
/// they share the store's data blocks, and batches of scattered slots 1.01 to 1.26 of it.
/// One batch for the whole round, or batches of 256 keys, took 1.5 to 24 times as long as
/// separate reads: each batch is one read in flight.
#[cfg(feature = "rayon")]
const DISCOVERY_SHARD_KEYS: usize = 16;

/// What the jobs of one discovery round share while they read.
#[cfg(feature = "rayon")]
struct FetchRound {
    /// Where the jobs read: the cache's backing store, so the cache is written once for the
    /// whole round, or the cache itself when it has none.
    reader: Arc<dyn Database>,
    cache: Arc<dyn Database>,
    /// Code hashes some job of the round reads, so a code shared by several of the round's
    /// accounts is read once.
    claimed_codes: Mutex<SeededHashSet<H256>>,
    /// Bytecode the round may read before the cache holds its code budget.
    code_room: u64,
    code_bytes: AtomicU64,
    /// Codes the round read.
    codes_read: AtomicUsize,
    /// Jobs of the round that panicked.
    panics: AtomicUsize,
    /// Read times the round fed to [`record_read_latency`], and how many of them went to the
    /// disk.
    read_samples: AtomicUsize,
    slow_read_samples: AtomicUsize,
    fetched: Mutex<FetchedState>,
}

/// What one round fetched, for the block's warming metrics.
#[cfg(feature = "rayon")]
pub(super) struct FetchCounts {
    pub(super) accounts: usize,
    pub(super) codes: usize,
    pub(super) panics: usize,
    pub(super) read_samples: usize,
    pub(super) slow_read_samples: usize,
}

#[cfg(feature = "rayon")]
impl FetchRound {
    fn read_accounts(&self, addresses: &[Address]) {
        #[cfg(test)]
        if addresses.contains(&super::discovery::panic_in_io_job_address()) {
            panic!("injected panic in a discovery I/O job");
        }
        let start = Instant::now();
        let states = match addresses {
            [address] => self
                .reader
                .get_account_state(*address)
                .map(|state| vec![state]),
            _ => batch_read(|| self.reader.get_account_states_batch(addresses)),
        };
        self.record_reads(start.elapsed(), addresses.len());
        let Ok(states) = states else { return };
        // A transaction reads an account's code right after the account when it calls it;
        // reading both here saves a pass per call level.
        let code_hashes: Vec<H256> = states
            .iter()
            .map(|state| state.code_hash)
            .filter(|code_hash| self.claim_code(*code_hash))
            .collect();
        self.keep(|fetched| {
            fetched
                .accounts
                .extend(addresses.iter().copied().zip(states))
        });
        self.read_codes(&code_hashes);
    }

    fn read_slots(&self, keys: &[(Address, H256)]) {
        let start = Instant::now();
        let values = match keys {
            [(address, key)] => self
                .reader
                .get_storage_value(*address, *key)
                .map(|value| vec![value]),
            _ => batch_read(|| self.reader.get_storage_values_batch(keys)),
        };
        self.record_reads(start.elapsed(), keys.len());
        let Ok(values) = values else { return };
        self.keep(|fetched| fetched.storage.extend(keys.iter().copied().zip(values)));
    }

    fn read_codes(&self, code_hashes: &[H256]) {
        if code_hashes.is_empty() || self.code_bytes.load(Ordering::Relaxed) >= self.code_room {
            return;
        }
        let start = Instant::now();
        let codes = match code_hashes {
            [code_hash] => self
                .reader
                .get_account_code(*code_hash)
                .map(|code| vec![Some(code)]),
            _ => batch_read(|| self.reader.get_account_codes_batch(code_hashes)),
        };
        self.record_reads(start.elapsed(), code_hashes.len());
        let Ok(codes) = codes else { return };
        let codes: Vec<(H256, Code)> = code_hashes
            .iter()
            .copied()
            .zip(codes)
            .filter_map(|(code_hash, code)| Some((code_hash, code?)))
            .collect();
        let bytes = codes
            .iter()
            .map(|(_, code)| u64::try_from(code.size()).unwrap_or(u64::MAX))
            .fold(0, u64::saturating_add);
        self.code_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.codes_read.fetch_add(codes.len(), Ordering::Relaxed);
        self.keep(|fetched| fetched.code.extend(codes));
    }

    /// Whether `code_hash` names code that the cache lacks and no job of the round reads yet;
    /// the caller then reads it.
    fn claim_code(&self, code_hash: H256) -> bool {
        code_hash != *EMPTY_KECCAK_HASH
            && self.cache.cached_account_code(code_hash).is_none()
            && self
                .claimed_codes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(code_hash)
    }

    /// Feeds [`record_read_latency`] one sample per key, each with the whole read's time. Keys
    /// of one account share the store's data blocks, so a cold batch can take less than the
    /// disk threshold per key while every key still came from the disk; a batch read from
    /// memory stays well under the threshold as a whole.
    fn record_reads(&self, elapsed: Duration, keys: usize) {
        for _ in 0..keys {
            record_read_latency(elapsed);
        }
        self.read_samples.fetch_add(keys, Ordering::Relaxed);
        if elapsed.as_nanos() > DISK_READ_NANOS {
            self.slow_read_samples.fetch_add(keys, Ordering::Relaxed);
        }
    }

    fn keep(&self, add: impl FnOnce(&mut FetchedState)) {
        let mut fetched = self.fetched.lock().unwrap_or_else(PoisonError::into_inner);
        add(&mut fetched);
    }
}

/// Runs a store's batch read on the BAL warming pool. A batch read may spread its keys over
/// the current rayon pool, which from an I/O thread is the global pool, where every thread
/// may be a warming worker waiting for this round to end.
#[cfg(feature = "rayon")]
fn batch_read<T: Send>(read: impl FnOnce() -> T + Send) -> T {
    super::bal_warm_pool().install(read)
}

/// Queues the reads of `keys`: one job per key below [`DISCOVERY_POINT_READS_BELOW`] keys,
/// otherwise one per [`DISCOVERY_SHARD_KEYS`] consecutive keys. A job that panics is counted
/// and leaves its keys cold.
#[cfg(feature = "rayon")]
fn add_jobs<K: Clone + Send + Sync + 'static>(
    jobs: &mut Vec<WarmIoJob>,
    round: &Arc<FetchRound>,
    keys: Vec<K>,
    read: fn(&FetchRound, &[K]),
) {
    let per_job = if keys.len() < DISCOVERY_POINT_READS_BELOW {
        1
    } else {
        DISCOVERY_SHARD_KEYS
    };
    for chunk in keys.chunks(per_job) {
        let round = round.clone();
        let chunk = chunk.to_vec();
        jobs.push(Box::new(move || {
            let reading = std::panic::AssertUnwindSafe(|| read(&round, &chunk));
            if std::panic::catch_unwind(reading).is_err() {
                round.panics.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
}

/// Runs `jobs` on the warming I/O threads, one read in flight per thread, and waits for all
/// of them. A job that fails or panics only loses its own reads.
#[cfg(feature = "rayon")]
fn run_jobs(jobs: Vec<WarmIoJob>) {
    let Some(queue) = warm_io_queue() else {
        jobs.into_iter().for_each(|job| job());
        return;
    };
    let latch = Arc::new(WarmIoLatch {
        pending: std::sync::Mutex::new(jobs.len()),
        done: std::sync::Condvar::new(),
    });
    for job in jobs {
        let guard = WarmIoLatchGuard(latch.clone());
        let job: WarmIoJob = Box::new(move || {
            let _guard = guard;
            job();
        });
        if let Err(std::sync::mpsc::SendError(job)) = queue.send(job) {
            job();
        }
    }
    if let Ok(mut pending) = latch.pending.lock() {
        while *pending > 0 {
            match latch.done.wait(pending) {
                Ok(next) => pending = next,
                Err(_) => return,
            }
        }
    }
}

/// Reads every missed key the cache does not hold yet from the cache's backing store, on the
/// I/O threads, then adds them all to the cache under one write lock per kind, so the
/// executor's reads wait once per round instead of once per key. A code length is answered
/// by its code, so a missed length reads the code; code reads stop once the cache would hold
/// its code budget. Errors are dropped: a key whose read fails stays cold and is read again
/// by whoever needs it.
#[cfg(feature = "rayon")]
pub(super) fn fetch_misses(store: &Arc<dyn Database>, misses: WarmMisses) -> FetchCounts {
    let mut accounts: Vec<Address> = misses
        .accounts
        .into_iter()
        .filter(|address| store.cached_account_state(*address).is_none())
        .collect();
    let mut slots: Vec<(Address, H256)> = misses
        .slots
        .into_iter()
        .filter(|&(address, key)| store.cached_storage_value(address, key).is_none())
        .collect();
    let mut codes: Vec<H256> = misses
        .codes
        .into_iter()
        .chain(misses.code_lengths)
        .filter(|code_hash| store.cached_account_code(*code_hash).is_none())
        .collect();
    accounts.sort_unstable();
    slots.sort_unstable();
    codes.sort_unstable();
    codes.dedup();
    let round = Arc::new(FetchRound {
        reader: store.backing_store().unwrap_or_else(|| store.clone()),
        cache: store.clone(),
        claimed_codes: Mutex::new(codes.iter().copied().collect()),
        code_room: store
            .code_cache_budget_bytes()
            .saturating_sub(store.cached_code_bytes()),
        code_bytes: AtomicU64::new(0),
        codes_read: AtomicUsize::new(0),
        panics: AtomicUsize::new(0),
        read_samples: AtomicUsize::new(0),
        slow_read_samples: AtomicUsize::new(0),
        fetched: Mutex::new(FetchedState::default()),
    });
    let accounts_fetched = accounts.len();
    let mut jobs = Vec::new();
    add_jobs(&mut jobs, &round, accounts, FetchRound::read_accounts);
    add_jobs(&mut jobs, &round, codes, FetchRound::read_codes);
    add_jobs(&mut jobs, &round, slots, FetchRound::read_slots);
    run_jobs(jobs);
    let fetched =
        std::mem::take(&mut *round.fetched.lock().unwrap_or_else(PoisonError::into_inner));
    store.insert_fetched(fetched);
    FetchCounts {
        accounts: accounts_fetched,
        codes: round.codes_read.load(Ordering::Relaxed),
        panics: round.panics.load(Ordering::Relaxed),
        read_samples: round.read_samples.load(Ordering::Relaxed),
        slow_read_samples: round.slow_read_samples.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod fetch_round_tests {
    use super::*;
    use bytes::Bytes;
    use ethrex_common::U256;
    use ethrex_common::types::{AccountState, ChainConfig, CodeMetadata};
    use ethrex_levm::db::CachingDatabase;
    use ethrex_levm::errors::DatabaseError;
    use std::sync::atomic::AtomicUsize;

    fn address(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    /// The code of account `n` and of no other.
    fn code_hash(n: u64) -> H256 {
        H256::from_low_u64_be(1_000 + n)
    }

    fn value(address: Address, key: H256) -> U256 {
        U256::from(address.to_low_u64_be() * 1_000 + key.to_low_u64_be())
    }

    /// Account `n` has nonce `n` and its own code; a slot's value encodes its key. A batch
    /// read of slots holding `failing` fails, and one holding `panicking` panics.
    #[derive(Default)]
    struct Backing {
        point_reads: AtomicUsize,
        batch_reads: AtomicUsize,
        failing: Option<(Address, H256)>,
        panicking: Option<(Address, H256)>,
    }

    impl Database for Backing {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            self.point_reads.fetch_add(1, Ordering::Relaxed);
            let n = address.to_low_u64_be();
            Ok(AccountState {
                nonce: n,
                code_hash: code_hash(n),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            self.point_reads.fetch_add(1, Ordering::Relaxed);
            Ok(value(address, key))
        }
        fn get_storage_values_batch(
            &self,
            keys: &[(Address, H256)],
        ) -> Result<Vec<U256>, DatabaseError> {
            self.batch_reads.fetch_add(1, Ordering::Relaxed);
            if self.failing.is_some_and(|key| keys.contains(&key)) {
                return Err(DatabaseError::Custom("failed batch".to_string()));
            }
            if self.panicking.is_some_and(|key| keys.contains(&key)) {
                panic!("panicking batch");
            }
            Ok(keys
                .iter()
                .map(|&(address, key)| value(address, key))
                .collect())
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(Code::from_bytecode_unchecked(
                Bytes::from(vec![0x5b; 4]),
                code_hash,
            ))
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 4 })
        }
    }

    /// A block's cache that counts how a round reaches it: every write to the cache goes
    /// through a read on a miss or through `insert_fetched`.
    struct Counting {
        cache: CachingDatabase,
        inserts: AtomicUsize,
        reads: AtomicUsize,
    }

    impl Counting {
        fn new(backing: Arc<Backing>) -> Arc<Self> {
            Arc::new(Self {
                cache: CachingDatabase::new(backing, false),
                inserts: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
            })
        }
    }

    impl Database for Counting {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.cache.get_account_state(address)
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.cache.get_storage_value(address, key)
        }
        fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
            self.cache.get_block_hash(block_number)
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            self.cache.get_chain_config()
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.cache.get_account_code(code_hash)
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.cache.get_code_metadata(code_hash)
        }
        fn cached_account_state(&self, address: Address) -> Option<AccountState> {
            self.cache.cached_account_state(address)
        }
        fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
            self.cache.cached_storage_value(address, key)
        }
        fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
            self.cache.cached_account_code(code_hash)
        }
        fn cached_code_bytes(&self) -> u64 {
            self.cache.cached_code_bytes()
        }
        fn code_cache_budget_bytes(&self) -> u64 {
            self.cache.code_cache_budget_bytes()
        }
        fn backing_store(&self) -> Option<Arc<dyn Database>> {
            self.cache.backing_store()
        }
        fn insert_fetched(&self, fetched: FetchedState) {
            self.inserts.fetch_add(1, Ordering::Relaxed);
            self.cache.insert_fetched(fetched);
        }
    }

    fn slot_misses(keys: impl IntoIterator<Item = (Address, H256)>) -> WarmMisses {
        let mut misses = WarmMisses::default();
        misses.slots.extend(keys);
        misses
    }

    /// A round SHALL leave every missed key in the cache with the backing store's value, an
    /// account's code included, and SHALL write the cache once: no key is read through the
    /// cache, and one `insert_fetched` takes each kind's write lock once.
    #[test]
    fn a_round_fetches_every_missed_key_and_writes_the_cache_once() {
        let counting = Counting::new(Arc::new(Backing::default()));
        let store: Arc<dyn Database> = counting.clone();
        let mut misses = slot_misses((0..100).map(|n| (address(n % 4), slot(n))));
        misses.accounts.extend([address(1), address(2)]);
        misses.codes.insert(code_hash(7));
        misses.code_lengths.insert(code_hash(8));

        let fetched = fetch_misses(&store, misses);

        // One read-time sample per key read: 100 slots, 2 accounts and 4 codes.
        assert_eq!(fetched.read_samples, 106);
        assert!(fetched.slow_read_samples <= fetched.read_samples);
        assert_eq!(counting.inserts.load(Ordering::Relaxed), 1);
        assert_eq!(counting.reads.load(Ordering::Relaxed), 0);
        for n in 0..100 {
            let key = (address(n % 4), slot(n));
            assert_eq!(
                store.cached_storage_value(key.0, key.1),
                Some(value(key.0, key.1))
            );
        }
        for n in [1, 2] {
            assert_eq!(store.cached_account_state(address(n)).unwrap().nonce, n);
        }
        for n in [1, 2, 7, 8] {
            assert!(store.cached_account_code(code_hash(n)).is_some());
        }
    }

    /// A key the cache already holds SHALL keep its value and SHALL not be read again.
    #[test]
    fn a_cached_value_is_neither_read_nor_overwritten() {
        let backing = Arc::new(Backing::default());
        let cache = CachingDatabase::new(backing.clone(), false);
        let mut cached = ethrex_levm::db::CarriedEntries::default();
        cached
            .storage
            .insert((address(1), slot(1)), U256::from(999));
        cached.accounts.insert(
            address(1),
            AccountState {
                nonce: 77,
                ..Default::default()
            },
        );
        cache.seed_entries(cached);
        let store: Arc<dyn Database> = Arc::new(cache);
        let mut misses = slot_misses([(address(1), slot(1)), (address(1), slot(2))]);
        misses.accounts.insert(address(1));

        fetch_misses(&store, misses);

        assert_eq!(backing.point_reads.load(Ordering::Relaxed), 1);
        assert_eq!(
            store.cached_storage_value(address(1), slot(1)),
            Some(U256::from(999))
        );
        assert_eq!(
            store.cached_storage_value(address(1), slot(2)),
            Some(value(address(1), slot(2)))
        );
        assert_eq!(store.cached_account_state(address(1)).unwrap().nonce, 77);
    }

    /// A batch whose read fails or panics SHALL leave only its own keys cold.
    #[test]
    fn a_failed_or_panicking_batch_leaves_only_its_keys_cold() {
        let backing = Arc::new(Backing {
            failing: Some((address(1), slot(20))),
            panicking: Some((address(1), slot(50))),
            ..Default::default()
        });
        let store: Arc<dyn Database> = Arc::new(CachingDatabase::new(backing, false));

        fetch_misses(&store, slot_misses((0..80).map(|n| (address(1), slot(n)))));

        for n in 0..80 {
            let cached = store.cached_storage_value(address(1), slot(n));
            if (16..32).contains(&n) || (48..64).contains(&n) {
                assert_eq!(cached, None, "slot {n}");
            } else {
                assert_eq!(cached, Some(value(address(1), slot(n))), "slot {n}");
            }
        }
    }

    /// Fewer than `DISCOVERY_POINT_READS_BELOW` keys SHALL be read one by one, and from it on
    /// in batches of `DISCOVERY_SHARD_KEYS`.
    #[test]
    fn keys_are_read_one_by_one_below_the_threshold_and_in_batches_from_it() {
        for (keys, point_reads, batch_reads) in [(63, 63, 0), (64, 0, 4)] {
            let backing = Arc::new(Backing::default());
            let store: Arc<dyn Database> = Arc::new(CachingDatabase::new(backing.clone(), false));

            fetch_misses(
                &store,
                slot_misses((0..keys).map(|n| (address(1), slot(n)))),
            );

            assert_eq!(backing.point_reads.load(Ordering::Relaxed), point_reads);
            assert_eq!(backing.batch_reads.load(Ordering::Relaxed), batch_reads);
        }
    }
}
