//! The evm-test vectors (`<name>.bin`) and their expected output (`<name>.out`), in the evm-test
//! layout that [`encode_state_test`] and [`encode_frame`] write. The host tests and the ZisK guest
//! (`bin/zisk`, feature `evm-test`) both call [`run`], so their outputs are the same bytes.
//!
//! Parsing reads the input in place: codes, storage lists and the transaction stay slices of
//! it. The account list is the one allocation, sized from its count once the count is checked
//! against the bytes left, so no count can ask for more memory than the input holds. Anything
//! off the layout (a short field, a nonzero padding byte, an account or slot out of order, a
//! byte after the last record) is an [`InputError`]: a malformed input, never
//! [`Outcome::Blocked`].
//!
//! A state test runs its transaction as `t8n` runs a state test: `process_transaction` on the
//! pre-state, no system calls. Its output is the full post-state root (the pre-state's when the
//! transaction is rejected), the hash of its logs and whether it was rejected. Its frames run
//! every opcode and precompile, so it is never blocked.
//!
//! A bare frame runs on the interpreter with no state around it (no value transfer, no
//! precompile, no state opcode); its executed output is [`FRAME_OUTPUT_LEN`] bytes:
//!
//! ```text
//!  0  status 0 (executed)
//!  1  result: 0 success (STOP, RETURN, or the end of the code), 1 revert, 2 exceptional halt
//!  2  zero (2 bytes)
//!  4  output length (u32 little-endian): the RETURN or REVERT data, empty after a halt
//!  8  gas left (u64 little-endian): 0 after an exceptional halt, which consumes it all
//! 16  keccak256 of the output (32 bytes); ZisK publishes at most 256 bytes
//! ```
//!
//! A frame that reaches an opcode the interpreter does not run there is blocked on it (feature
//! kind 2, the opcode as the detail).

use alloc::vec::Vec;

use crypto::Crypto;
use primitives::{Address, B256, U256, rlp};
use trie::{Account, EMPTY_TRIE_ROOT, StateError};

use crate::code::Code;
use crate::execution::{self, BlockEnv, BlockGas, TxError};
use crate::fork;
use crate::gas;
use crate::interpreter::{self, Halt, MAX_FRAME_GAS, Pool};
use crate::logs::Logs;
use crate::state::{SlotKey, State, StateSource};
use crate::transaction::decode_transaction;

pub use crate::execution::Feature;

pub const MAGIC: [u8; 4] = *b"evmt";
pub const VERSION: u8 = 1;
pub const KIND_STATE_TEST: u8 = 1;
pub const KIND_FRAME: u8 = 2;

pub const STATUS_EXECUTED: u8 = 0;
pub const STATUS_BLOCKED: u8 = 1;
pub const STATUS_MALFORMED: u8 = 2;
/// A blocked output: status, feature kind, feature detail and the pre-state root.
pub const BLOCKED_LEN: usize = 36;
/// An executed state test's output: status, post-state root, logs hash and the rejected flag.
pub const STATE_OUTPUT_LEN: usize = 66;
/// An executed bare frame's output.
pub const FRAME_OUTPUT_LEN: usize = 48;

/// An account record with no code and no storage: its 32-byte header, nonce and balance.
const MIN_ACCOUNT_LEN: usize = 32 + 2 * 32;
const SLOT_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fork {
    /// The test-only instantiation of BPO2's rules with Osaka's blob schedule.
    Osaka,
    Amsterdam,
}

impl Fork {
    /// The fork by its index in the vector's header: 0x12 Osaka, 0x15 Amsterdam.
    pub fn from_index(index: u8) -> Option<Self> {
        match index {
            0x12 => Some(Self::Osaka),
            0x15 => Some(Self::Amsterdam),
            _ => None,
        }
    }

    pub fn index(self) -> u8 {
        match self {
            Self::Osaka => 0x12,
            Self::Amsterdam => 0x15,
        }
    }
}

/// Why an input cannot be run; the byte after the malformed status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InputError {
    /// The input ends inside a field, or a count or length announces more than is left.
    Truncated = 1,
    /// The magic, the version, the kind, the fork or the reserved header byte.
    Header = 2,
    /// A padding byte is not zero.
    Padding = 3,
    /// Two accounts out of strictly increasing address order, or two slots of one account out
    /// of strictly increasing key order.
    Order = 4,
    /// Bytes after the last record.
    Trailing = 5,
    /// A trie value would be empty, which the spec's root refuses. No parsed input gets here:
    /// a zero slot is left out and an account leaf is never empty.
    EmptyLeaf = 6,
    /// A bare frame's gas is above [`MAX_FRAME_GAS`], 2^63 - 1, the interpreter's counter.
    Gas = 7,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Vector<'a> {
    StateTest(StateTest<'a>),
    Frame(Frame<'a>),
}

/// One post entry of a state test.
#[derive(Debug, PartialEq, Eq)]
pub struct StateTest<'a> {
    pub fork: Fork,
    pub env: Env<'a>,
    /// In strictly increasing address order.
    pub accounts: Vec<AccountRecord<'a>>,
    /// The signed transaction, as a block carries it. Decoding it is part of running the test:
    /// one that does not decode is rejected, not malformed.
    pub transaction: &'a [u8],
}

/// The environment, read where it lies: the coinbase and twelve words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Env<'a> {
    pub coinbase: Address,
    words: &'a [[u8; 32]; 12],
}

impl Env<'_> {
    pub fn chain_id(&self) -> U256 {
        U256::from_be_bytes(&self.words[0])
    }

    pub fn gas_limit(&self) -> U256 {
        U256::from_be_bytes(&self.words[1])
    }

    pub fn number(&self) -> U256 {
        U256::from_be_bytes(&self.words[2])
    }

    pub fn timestamp(&self) -> U256 {
        U256::from_be_bytes(&self.words[3])
    }

    pub fn prev_randao(&self) -> B256 {
        B256(self.words[4])
    }

    pub fn difficulty(&self) -> U256 {
        U256::from_be_bytes(&self.words[5])
    }

    pub fn base_fee(&self) -> U256 {
        U256::from_be_bytes(&self.words[6])
    }

    pub fn excess_blob_gas(&self) -> U256 {
        U256::from_be_bytes(&self.words[7])
    }

    pub fn slot_number(&self) -> U256 {
        U256::from_be_bytes(&self.words[8])
    }

    pub fn blob_target(&self) -> U256 {
        U256::from_be_bytes(&self.words[9])
    }

    pub fn blob_max(&self) -> U256 {
        U256::from_be_bytes(&self.words[10])
    }

    pub fn blob_base_fee_update_fraction(&self) -> U256 {
        U256::from_be_bytes(&self.words[11])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountRecord<'a> {
    pub address: Address,
    pub nonce: U256,
    pub balance: U256,
    pub code: &'a [u8],
    /// Key and value words, 64 bytes a slot, keys strictly increasing.
    storage: &'a [u8],
}

impl<'a> AccountRecord<'a> {
    /// The slots as the fixture lists them, a zero value included.
    pub fn slots(&self) -> impl Iterator<Item = (&'a [u8; 32], &'a [u8; 32])> + use<'a> {
        let words: &'a [[u8; 32]] = self.storage.as_chunks::<32>().0;
        words
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[key, value]| (key, value))
    }

    pub fn slot_count(&self) -> usize {
        self.storage.len() / SLOT_LEN
    }

    /// The fixture's value of `key`, zero when it lists none.
    pub fn slot(&self, key: &B256) -> U256 {
        let records: &[[u8; SLOT_LEN]] = self.storage.as_chunks::<SLOT_LEN>().0;
        records
            .binary_search_by(|record| record[..32].cmp(&key.0[..]))
            .ok()
            .and_then(|index| records.get(index))
            .and_then(|record| record.last_chunk::<32>())
            .map_or(U256::ZERO, U256::from_be_bytes)
    }
}

/// One call frame and no transaction around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub fork: Fork,
    pub gas: u64,
    pub code: &'a [u8],
    pub calldata: &'a [u8],
}

/// A blocked feature's kind and big-endian detail, as the output layout gives them.
fn encode_feature(feature: Feature) -> [u8; 3] {
    match feature {
        Feature::Opcode(op) => [2, 0, op],
    }
}

/// How a bare frame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameResult {
    Success = 0,
    Revert = 1,
    /// An exceptional halt.
    Halt = 2,
}

/// An executed bare frame, in the layout of the module documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameOutput {
    pub result: FrameResult,
    pub gas_left: u64,
    pub output_len: u32,
    pub output_hash: B256,
}

/// An executed state test, in the evm-test output layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateOutput {
    pub post_state_root: B256,
    /// `keccak256(rlp(logs))`.
    pub logs_hash: B256,
    /// The transaction was rejected, which leaves the pre-state.
    pub rejected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    State(StateOutput),
    Frame(FrameOutput),
    Blocked {
        feature: Feature,
        pre_state_root: B256,
    },
    Malformed(InputError),
}

impl Outcome {
    /// The output bytes, in the evm-test output layout.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::State(state) => {
                let mut out = Vec::with_capacity(STATE_OUTPUT_LEN);
                out.push(STATUS_EXECUTED);
                out.extend_from_slice(&state.post_state_root.0);
                out.extend_from_slice(&state.logs_hash.0);
                out.push(u8::from(state.rejected));
                out
            }
            Self::Frame(frame) => {
                let mut out = Vec::with_capacity(FRAME_OUTPUT_LEN);
                out.extend_from_slice(&[STATUS_EXECUTED, frame.result as u8, 0, 0]);
                out.extend_from_slice(&frame.output_len.to_le_bytes());
                out.extend_from_slice(&frame.gas_left.to_le_bytes());
                out.extend_from_slice(&frame.output_hash.0);
                out
            }
            Self::Blocked {
                feature,
                pre_state_root,
            } => {
                let mut out = Vec::with_capacity(BLOCKED_LEN);
                out.push(STATUS_BLOCKED);
                out.extend_from_slice(&encode_feature(*feature));
                out.extend_from_slice(&pre_state_root.0);
                out
            }
            Self::Malformed(error) => alloc::vec![STATUS_MALFORMED, *error as u8],
        }
    }
}

/// Reads `input` and runs it.
pub fn run<C: Crypto>(input: &[u8], crypto: &C) -> Outcome {
    match parse(input) {
        Err(error) => Outcome::Malformed(error),
        Ok(Vector::StateTest(test)) => match test.fork {
            Fork::Osaka => run_state_test::<fork::Osaka, C>(&test, crypto),
            Fork::Amsterdam => run_state_test::<fork::Amsterdam, C>(&test, crypto),
        },
        Ok(Vector::Frame(frame)) if frame.gas > MAX_FRAME_GAS => {
            Outcome::Malformed(InputError::Gas)
        }
        Ok(Vector::Frame(frame)) => match frame.fork {
            Fork::Osaka => run_frame::<fork::Osaka, C>(&frame, crypto),
            Fork::Amsterdam => run_frame::<fork::Amsterdam, C>(&frame, crypto),
        },
    }
}

/// One frame from `pc` 0 with the frame's gas, settled as `process_call` settles it: an
/// exceptional halt forfeits the gas and the output.
fn run_frame<F: fork::Fork, C: Crypto>(frame: &Frame<'_>, crypto: &C) -> Outcome {
    let code = Code::new(frame.code);
    let mut pool = Pool::default();
    let mut machine = interpreter::Frame::new(&code, frame.gas, pool.take());
    let (result, gas_left, output) = match machine.run::<F>() {
        Halt::Unsupported(op) => {
            return Outcome::Blocked {
                feature: Feature::Opcode(op),
                pre_state_root: EMPTY_TRIE_ROOT,
            };
        }
        Halt::Stop | Halt::Return => (FrameResult::Success, machine.gas_left(), machine.output()),
        Halt::Revert => (FrameResult::Revert, machine.gas_left(), machine.output()),
        // A bare frame reads no state and calls nothing, so nothing can abort it or wait on a
        // child; were it to, nothing it did would stand.
        Halt::Exception(_) | Halt::Abort(_) | Halt::Child => (FrameResult::Halt, 0, &[][..]),
    };
    Outcome::Frame(FrameOutput {
        result,
        gas_left,
        output_len: u32::try_from(output.len()).unwrap_or(u32::MAX),
        output_hash: crypto.keccak256(output),
    })
}

/// The state test's transaction on its pre-state, as `t8n` runs a state test: one
/// `process_transaction` at index 0 of a block with the test's environment.
fn run_state_test<F: fork::Fork, C: Crypto>(test: &StateTest<'_>, crypto: &C) -> Outcome {
    let source = PreState::new(&test.accounts, crypto);
    let slots = test.accounts.iter().map(AccountRecord::slot_count).sum();
    let tx = decode_transaction(test.transaction).ok();
    let (accounts, slots) =
        execution::overlay_capacity::<F>(tx.as_ref(), test.accounts.len(), slots);
    let mut state = State::new(source, accounts, slots);
    if !F::BLOCK_ACCESS_LIST {
        state.without_access_list();
    }
    let excess_blob_gas = test.env.excess_blob_gas().to_u64().unwrap_or(u64::MAX);
    // No ancestor hashes. The spec's state-test loader passes `blockHashes = {"0": previousHash}`
    // (`tests/json_loader/helpers/load_state_tests.py:91`), but the evm-test format carries no
    // `previousHash` (no v21 fixture has one), so a BLOCKHASH within the window here makes the
    // block invalid and the test reports a rejected transaction.
    let env = BlockEnv {
        chain_id: test.env.chain_id(),
        coinbase: test.env.coinbase,
        number: test.env.number().to_u64().unwrap_or(u64::MAX),
        timestamp: test.env.timestamp().to_u64().unwrap_or(u64::MAX),
        prev_randao: test.env.prev_randao(),
        gas_limit: test.env.gas_limit().to_u64().unwrap_or(u64::MAX),
        base_fee_per_gas: test.env.base_fee(),
        excess_blob_gas,
        blob_base_fee: gas::blob_base_fee::<F>(excess_blob_gas),
        slot_number: test.env.slot_number().to_u64().unwrap_or(u64::MAX),
        block_hashes: &[],
    };
    let mut logs = Logs::new();
    let mut pool = Pool::default();
    let result = execution::process_transaction::<F, _, C>(
        &mut state,
        &env,
        &mut BlockGas::default(),
        &mut logs,
        &mut pool,
        0,
        test.transaction,
        crypto,
    );
    let executed = match result {
        Ok(_) => true,
        // A block whose state the spec cannot finish is invalid, which a state test reports
        // as a rejected transaction; no in-memory pre-state gets here.
        Err(TxError::Invalid) | Err(TxError::Fatal(_)) => false,
        Err(TxError::Blocked(feature)) => {
            return match test.pre_state_root(crypto) {
                Some(pre_state_root) => Outcome::Blocked {
                    feature,
                    pre_state_root,
                },
                None => Outcome::Malformed(InputError::EmptyLeaf),
            };
        }
    };
    let root = if executed {
        full_state_root(&test.accounts, Some(&state), crypto)
    } else {
        test.pre_state_root(crypto)
    };
    if !executed {
        logs.clear();
    }
    let Some(post_state_root) = root else {
        return Outcome::Malformed(InputError::EmptyLeaf);
    };
    Outcome::State(StateOutput {
        post_state_root,
        logs_hash: logs.hash(&mut Vec::new(), crypto),
        rejected: !executed,
    })
}

/// The fixture's pre-state as the overlay's source: accounts and slots found by binary search
/// in their sorted records, codes by their hashes, computed once.
struct PreState<'a, 't> {
    accounts: &'t [AccountRecord<'a>],
    code_hashes: Vec<B256>,
}

impl<'a, 't> PreState<'a, 't> {
    fn new<C: Crypto>(accounts: &'t [AccountRecord<'a>], crypto: &C) -> Self {
        let mut code_hashes = Vec::with_capacity(accounts.len());
        code_hashes.extend(
            accounts
                .iter()
                .map(|account| crypto.keccak256(account.code)),
        );
        Self {
            accounts,
            code_hashes,
        }
    }

    fn index(&self, address: &Address) -> Option<usize> {
        self.accounts
            .binary_search_by(|account| account.address.cmp(address))
            .ok()
    }
}

impl<'a> StateSource<'a> for PreState<'a, '_> {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        let Some(index) = self.index(address) else {
            return Ok(None);
        };
        let (Some(record), Some(code_hash)) =
            (self.accounts.get(index), self.code_hashes.get(index))
        else {
            return Ok(None);
        };
        Ok(Some(Account {
            nonce: record.nonce,
            balance: record.balance,
            code_hash: *code_hash,
        }))
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        _: &C,
    ) -> Result<U256, StateError> {
        Ok(self
            .index(address)
            .and_then(|index| self.accounts.get(index))
            .map_or(U256::ZERO, |record| record.slot(key)))
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'a [u8], StateError> {
        self.code_hashes
            .iter()
            .zip(self.accounts)
            .find(|(hash, _)| *hash == code_hash)
            .map(|(_, record)| record.code)
            .ok_or(StateError::MissingCode)
    }
}

/// `state_root` (`state_mpt.py`) of the records with `overlay` applied: an account the overlay
/// read takes its current value (absent ones are left out), and its storage is the records'
/// slots, unless a clear hides them, under the overlay's live writes. Every account is a leaf
/// keyed by `keccak256(address)`, whose value is `encode_account` of its nonce, balance,
/// storage root and code hash; a storage root is that of the account's non-zero slots keyed by
/// `keccak256(key)`. Both tries go through the sorted-key root builder. `None` only for an
/// empty leaf, which no account encodes to.
fn full_state_root<'a, S: StateSource<'a>, C: Crypto>(
    records: &[AccountRecord<'_>],
    overlay: Option<&State<'a, S>>,
    crypto: &C,
) -> Option<B256> {
    let writes = overlay
        .map(execution::sorted_storage_writes)
        .unwrap_or_default();
    // Accounts the overlay read that the records do not hold, in address order.
    let mut new_accounts: Vec<(Address, Account)> = overlay
        .into_iter()
        .flat_map(State::accounts)
        .filter_map(|(address, value)| Some((address, value??)))
        .filter(|(address, _)| {
            records
                .binary_search_by(|record| record.address.cmp(address))
                .is_err()
        })
        .collect();
    new_accounts.sort_unstable_by_key(|(address, _)| *address);

    let overlay_value = |address: &Address| -> Option<Option<Account>> {
        overlay?
            .accounts()
            .find(|(touched, _)| touched == address)
            .and_then(|(_, value)| value)
    };
    let most_slots = records
        .iter()
        .map(AccountRecord::slot_count)
        .max()
        .unwrap_or(0)
        .saturating_add(writes.len());
    // Both lists are sized once, for the largest storage and for all accounts: the ZisK
    // allocator never frees, so growing by doubling would pay for each size again.
    let mut slots: Vec<([u8; 32], Leaf<STORAGE_LEAF_MAX>)> = Vec::with_capacity(most_slots);
    let mut leaves: Vec<([u8; 32], Leaf<ACCOUNT_LEAF_MAX>)> =
        Vec::with_capacity(records.len() + new_accounts.len());

    let accounts = records
        .iter()
        .map(|record| {
            let pre = Account {
                nonce: record.nonce,
                balance: record.balance,
                code_hash: crypto.keccak256(record.code),
            };
            let value = match overlay_value(&record.address) {
                Some(value) => value,
                None => Some(pre),
            };
            (record.address, value, Some(record))
        })
        .chain(
            new_accounts
                .iter()
                .map(|(address, account)| (*address, Some(*account), None)),
        );
    for (address, value, record) in accounts {
        let Some(account) = value else {
            continue;
        };
        let cleared = overlay.is_some_and(|state| state.storage_cleared(&address));
        let first = writes.partition_point(|(key, _)| key.address < address);
        let last = writes.partition_point(|(key, _)| key.address <= address);
        let account_writes = writes.get(first..last).unwrap_or_default();
        slots.clear();
        let mut push = |key: &[u8; 32], value: &U256| {
            if !value.is_zero() {
                slots.push((crypto.keccak256(key).0, storage_leaf(value)));
            }
        };
        if let Some(record) = record.filter(|_| !cleared) {
            for (key, value) in record.slots() {
                let written = account_writes
                    .binary_search_by(|(write, _)| write.key.0.cmp(key))
                    .is_ok();
                if !written {
                    push(key, &U256::from_be_bytes(value));
                }
            }
        }
        for (SlotKey { key, .. }, value) in account_writes {
            push(&key.0, value);
        }
        let storage_root = trie::root(&mut slots, crypto)?;
        leaves.push((
            crypto.keccak256(&address.0).0,
            account_leaf(
                &account.nonce,
                &account.balance,
                &storage_root,
                &account.code_hash,
            ),
        ));
    }
    trie::root(&mut leaves, crypto)
}

/// A bare frame's `.bin`, in the evm-test layout.
pub fn encode_frame(fork: Fork, gas: u64, code: &[u8], calldata: &[u8]) -> Vec<u8> {
    let padded = |len: usize| len.next_multiple_of(8);
    let mut out = Vec::with_capacity(24 + padded(code.len()) + padded(calldata.len()));
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&[VERSION, KIND_FRAME, fork.index(), 0]);
    out.extend_from_slice(&gas.to_le_bytes());
    out.extend_from_slice(&u32::try_from(code.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(calldata.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    for bytes in [code, calldata] {
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

/// A pre-state account for [`encode_state_test`]: its slots as key and value words, keys
/// strictly increasing.
#[derive(Clone, Copy, Debug)]
pub struct PreAccount<'a> {
    pub address: Address,
    pub nonce: U256,
    pub balance: U256,
    pub code: &'a [u8],
    pub storage: &'a [([u8; 32], [u8; 32])],
}

/// A state test's `.bin`, in the evm-test layout: `env` holds the twelve words after the coinbase
/// in their order there (chain id, gas limit, number, timestamp, prev randao, difficulty, base fee,
/// excess blob gas, slot number, blob target, blob max, blob base fee update fraction), and
/// `accounts` are in strictly increasing address order.
pub fn encode_state_test(
    fork: Fork,
    coinbase: &Address,
    env: &[[u8; 32]; 12],
    accounts: &[PreAccount<'_>],
    transaction: &[u8],
) -> Vec<u8> {
    let u32_le = |len: usize| u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes();
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&[VERSION, KIND_STATE_TEST, fork.index(), 0]);
    out.extend_from_slice(&coinbase.0);
    out.extend_from_slice(&[0; 4]);
    env.iter().for_each(|word| out.extend_from_slice(word));
    out.extend_from_slice(&u32_le(accounts.len()));
    out.extend_from_slice(&[0; 4]);
    for account in accounts {
        out.extend_from_slice(&account.address.0);
        out.extend_from_slice(&u32_le(account.code.len()));
        out.extend_from_slice(&u32_le(account.storage.len()));
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&account.nonce.to_be_bytes());
        out.extend_from_slice(&account.balance.to_be_bytes());
        out.extend_from_slice(account.code);
        out.resize(out.len().next_multiple_of(8), 0);
        for (key, value) in account.storage {
            out.extend_from_slice(key);
            out.extend_from_slice(value);
        }
    }
    out.extend_from_slice(&u32_le(transaction.len()));
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(transaction);
    out.resize(out.len().next_multiple_of(8), 0);
    out
}

pub fn parse(input: &[u8]) -> Result<Vector<'_>, InputError> {
    let mut reader = Reader(input);
    let [m0, m1, m2, m3, version, kind, fork, reserved] = *reader.array::<8>()?;
    if [m0, m1, m2, m3] != MAGIC || version != VERSION || reserved != 0 {
        return Err(InputError::Header);
    }
    let fork = Fork::from_index(fork).ok_or(InputError::Header)?;
    let vector = match kind {
        KIND_STATE_TEST => Vector::StateTest(state_test(&mut reader, fork)?),
        KIND_FRAME => Vector::Frame(frame(&mut reader, fork)?),
        _ => return Err(InputError::Header),
    };
    if !reader.0.is_empty() {
        return Err(InputError::Trailing);
    }
    Ok(vector)
}

fn state_test<'a>(reader: &mut Reader<'a>, fork: Fork) -> Result<StateTest<'a>, InputError> {
    let coinbase = Address(*reader.array::<20>()?);
    reader.zeros(4)?;
    let words: &'a [[u8; 32]] = reader.array::<{ 12 * 32 }>()?.as_chunks::<32>().0;
    let env = Env {
        coinbase,
        words: words.try_into().map_err(|_| InputError::Truncated)?,
    };

    let accounts = accounts(reader)?;

    let transaction_len = reader.u32()?;
    reader.zeros(4)?;
    let transaction = reader.padded(transaction_len)?;
    Ok(StateTest {
        fork,
        env,
        accounts,
        transaction,
    })
}

/// A pre-state in the evm-test layout at the start of `input`, which a blockchain test (kind 3)
/// also carries, and the bytes after it.
pub fn parse_accounts(input: &[u8]) -> Result<(Vec<AccountRecord<'_>>, &[u8]), InputError> {
    let mut reader = Reader(input);
    let accounts = accounts(&mut reader)?;
    Ok((accounts, reader.0))
}

fn accounts<'a>(reader: &mut Reader<'a>) -> Result<Vec<AccountRecord<'a>>, InputError> {
    let count = reader.u32()?;
    reader.zeros(4)?;
    if count > reader.0.len() / MIN_ACCOUNT_LEN {
        return Err(InputError::Truncated);
    }
    let mut accounts: Vec<AccountRecord<'a>> = Vec::with_capacity(count);
    for _ in 0..count {
        let address = Address(*reader.array::<20>()?);
        let code_len = reader.u32()?;
        let slot_count = reader.u32()?;
        reader.zeros(4)?;
        let nonce = reader.word()?;
        let balance = reader.word()?;
        let code = reader.padded(code_len)?;
        let storage_len = slot_count
            .checked_mul(SLOT_LEN)
            .ok_or(InputError::Truncated)?;
        let storage = reader.bytes(storage_len)?;
        if accounts
            .last()
            .is_some_and(|previous| previous.address >= address)
        {
            return Err(InputError::Order);
        }
        let account = AccountRecord {
            address,
            nonce,
            balance,
            code,
            storage,
        };
        let mut keys = account.slots().map(|(key, _)| key);
        let mut previous = keys.next();
        for key in keys {
            if previous.is_some_and(|previous| previous >= key) {
                return Err(InputError::Order);
            }
            previous = Some(key);
        }
        accounts.push(account);
    }
    Ok(accounts)
}

fn frame<'a>(reader: &mut Reader<'a>, fork: Fork) -> Result<Frame<'a>, InputError> {
    let gas = u64::from_le_bytes(*reader.array::<8>()?);
    let code_len = reader.u32()?;
    let calldata_len = reader.u32()?;
    let code = reader.padded(code_len)?;
    let calldata = reader.padded(calldata_len)?;
    Ok(Frame {
        fork,
        gas,
        code,
        calldata,
    })
}

impl StateTest<'_> {
    /// `state_root` (`state_mpt.py`) of the state that `set_account` and `set_storage` build
    /// from the records, a zero slot left out (`set_storage` deletes it). `None` only for an
    /// empty leaf, which no record encodes to.
    pub fn pre_state_root<C: Crypto>(&self, crypto: &C) -> Option<B256> {
        full_state_root::<PreState<'_, '_>, C>(&self.accounts, None, crypto)
    }
}

/// `rlp.encode(value)` of a storage value: at most a one-byte header and 32 digits.
const STORAGE_LEAF_MAX: usize = 33;
/// `encode_account`: a two-byte list header, two integers of at most 33 bytes and two 33-byte
/// hashes.
const ACCOUNT_LEAF_MAX: usize = 2 + 4 * 33;

/// A trie value's RLP, held inline.
#[derive(Clone, Copy)]
struct Leaf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Leaf<N> {
    fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    fn push_u256(&mut self, value: &U256) {
        let bytes = value.to_be_bytes();
        let digits = bytes
            .get(32usize.saturating_sub(value.byte_len())..)
            .unwrap_or_default();
        match digits {
            [] => self.push(0x80),
            [digit] if *digit < 0x80 => self.push(*digit),
            _ => {
                self.push(0x80 + digits.len() as u8);
                digits.iter().for_each(|digit| self.push(*digit));
            }
        }
    }

    fn push_hash(&mut self, hash: &B256) {
        self.push(0x80 + 32);
        hash.0.iter().for_each(|byte| self.push(*byte));
    }
}

impl<const N: usize> AsRef<[u8]> for Leaf<N> {
    fn as_ref(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

fn storage_leaf(value: &U256) -> Leaf<STORAGE_LEAF_MAX> {
    let mut leaf = Leaf::new();
    leaf.push_u256(value);
    leaf
}

fn account_leaf(
    nonce: &U256,
    balance: &U256,
    storage_root: &B256,
    code_hash: &B256,
) -> Leaf<ACCOUNT_LEAF_MAX> {
    let payload = rlp::u256_len(nonce) + rlp::u256_len(balance) + 2 * 33;
    let mut leaf = Leaf::new();
    // The payload is 68 to 132 bytes: a long list header with a one-byte length.
    leaf.push(0xf8);
    leaf.push(payload as u8);
    leaf.push_u256(nonce);
    leaf.push_u256(balance);
    leaf.push_hash(storage_root);
    leaf.push_hash(code_hash);
    leaf
}

/// The unread rest of the input.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn array<const N: usize>(&mut self) -> Result<&'a [u8; N], InputError> {
        let (head, rest) = self
            .0
            .split_first_chunk::<N>()
            .ok_or(InputError::Truncated)?;
        self.0 = rest;
        Ok(head)
    }

    fn bytes(&mut self, len: usize) -> Result<&'a [u8], InputError> {
        let (head, rest) = self.0.split_at_checked(len).ok_or(InputError::Truncated)?;
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self) -> Result<usize, InputError> {
        Ok(u32::from_le_bytes(*self.array::<4>()?) as usize)
    }

    fn word(&mut self) -> Result<U256, InputError> {
        Ok(U256::from_be_bytes(self.array::<32>()?))
    }

    fn zeros(&mut self, len: usize) -> Result<(), InputError> {
        if self.bytes(len)?.iter().all(|byte| *byte == 0) {
            Ok(())
        } else {
            Err(InputError::Padding)
        }
    }

    /// `len` bytes, then the zero padding to the next multiple of 8.
    fn padded(&mut self, len: usize) -> Result<&'a [u8], InputError> {
        let bytes = self.bytes(len)?;
        self.zeros(len.wrapping_neg() % 8)?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::{HostCrypto, KECCAK_EMPTY};
    use primitives::hex;

    /// The fields of one account record, written by [`state_test_bin`].
    struct Account {
        address: [u8; 20],
        nonce: u64,
        balance: u64,
        code: Vec<u8>,
        storage: Vec<([u8; 32], [u8; 32])>,
    }

    fn word(value: u64) -> [u8; 32] {
        U256::from_u64(value).to_be_bytes()
    }

    fn padded(bytes: &[u8]) -> Vec<u8> {
        let mut out = bytes.to_vec();
        out.resize(bytes.len().next_multiple_of(8), 0);
        out
    }

    fn header(kind: u8) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend([VERSION, kind, 0x15, 0]);
        out
    }

    /// A state test in the evm-test layout, with every environment word set to its position (1 for
    /// the chain id, 2 for the gas limit, ...).
    fn state_test_bin(accounts: &[Account], transaction: &[u8]) -> Vec<u8> {
        let mut out = header(KIND_STATE_TEST);
        out.extend([0xc0; 20]);
        out.extend([0; 4]);
        for position in 1..=12 {
            out.extend(word(position));
        }
        out.extend((accounts.len() as u32).to_le_bytes());
        out.extend([0; 4]);
        for account in accounts {
            out.extend(account.address);
            out.extend((account.code.len() as u32).to_le_bytes());
            out.extend((account.storage.len() as u32).to_le_bytes());
            out.extend([0; 4]);
            out.extend(word(account.nonce));
            out.extend(word(account.balance));
            out.extend(padded(&account.code));
            for (key, value) in &account.storage {
                out.extend(key);
                out.extend(value);
            }
        }
        out.extend((transaction.len() as u32).to_le_bytes());
        out.extend([0; 4]);
        out.extend(padded(transaction));
        out
    }

    #[test]
    fn the_state_test_encoder_writes_the_documented_layout() {
        let accounts = sample_accounts();
        let records: Vec<PreAccount<'_>> = accounts
            .iter()
            .map(|account| PreAccount {
                address: Address(account.address),
                nonce: U256::from_u64(account.nonce),
                balance: U256::from_u64(account.balance),
                code: &account.code,
                storage: &account.storage,
            })
            .collect();
        let env: [[u8; 32]; 12] = core::array::from_fn(|position| word(position as u64 + 1));
        for transaction in [&[][..], &[0x02, 0xc0, 0x80], &[0xf8; 9]] {
            let encoded = encode_state_test(
                Fork::Amsterdam,
                &Address([0xc0; 20]),
                &env,
                &records,
                transaction,
            );
            assert_eq!(encoded, state_test_bin(&accounts, transaction));
            let Ok(Vector::StateTest(test)) = parse(&encoded) else {
                panic!("{transaction:02x?}");
            };
            assert_eq!(test.transaction, transaction);
            assert_eq!(test.accounts.len(), 3);
        }
    }

    fn frame_bin(gas: u64, code: &[u8], calldata: &[u8]) -> Vec<u8> {
        let mut out = header(KIND_FRAME);
        out.extend(gas.to_le_bytes());
        out.extend((code.len() as u32).to_le_bytes());
        out.extend((calldata.len() as u32).to_le_bytes());
        out.extend(padded(code));
        out.extend(padded(calldata));
        out
    }

    fn key(value: u64) -> [u8; 32] {
        word(value)
    }

    /// Two accounts with code and storage (a zero slot among them) and an empty one.
    fn sample_accounts() -> Vec<Account> {
        vec![
            Account {
                address: [0x10; 20],
                nonce: 1,
                balance: 0,
                code: vec![0x60, 0x01, 0x60, 0x00, 0x55],
                storage: vec![(key(0), word(1)), (key(1), word(0)), (key(7), word(300))],
            },
            Account {
                address: [0x20; 20],
                nonce: 0,
                balance: 0,
                code: Vec::new(),
                storage: Vec::new(),
            },
            Account {
                address: [0xf0; 20],
                nonce: u64::MAX,
                balance: 10u64.pow(18),
                code: vec![0x00; 9],
                storage: vec![(key(2), [0xff; 32])],
            },
        ]
    }

    fn sample() -> Vec<u8> {
        state_test_bin(&sample_accounts(), &[0x02, 0xc1, 0x80])
    }

    fn state_test(input: &[u8]) -> StateTest<'_> {
        match parse(input) {
            Ok(Vector::StateTest(test)) => test,
            other => panic!("not a state test: {other:?}"),
        }
    }

    #[test]
    fn a_state_test_reads_back_every_field() {
        let input = sample();
        let test = state_test(&input);
        assert_eq!(test.fork, Fork::Amsterdam);
        assert_eq!(test.env.coinbase, Address([0xc0; 20]));
        let env = test.env;
        let words = [
            env.chain_id(),
            env.gas_limit(),
            env.number(),
            env.timestamp(),
            U256::from_be_bytes(&env.prev_randao().0),
            env.difficulty(),
            env.base_fee(),
            env.excess_blob_gas(),
            env.slot_number(),
            env.blob_target(),
            env.blob_max(),
            env.blob_base_fee_update_fraction(),
        ];
        for (position, value) in words.iter().enumerate() {
            assert_eq!(
                *value,
                U256::from_u64(position as u64 + 1),
                "word {position}"
            );
        }
        assert_eq!(test.accounts.len(), 3);
        let first = &test.accounts[0];
        assert_eq!(first.address, Address([0x10; 20]));
        assert_eq!(first.nonce, U256::ONE);
        assert_eq!(first.code, [0x60, 0x01, 0x60, 0x00, 0x55]);
        let slots: Vec<_> = first.slots().collect();
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[1], (&key(1), &word(0)));
        assert_eq!(slots[2], (&key(7), &word(300)));
        assert_eq!(test.accounts[1].slot_count(), 0);
        assert!(test.accounts[1].code.is_empty());
        let last = &test.accounts[2];
        assert_eq!(last.nonce, U256::from_u64(u64::MAX));
        assert_eq!(last.balance, U256::from_u64(10u64.pow(18)));
        assert_eq!(last.code, [0u8; 9]);
        assert_eq!(test.transaction, [0x02, 0xc1, 0x80]);
    }

    #[test]
    fn a_bare_frame_reads_back_and_runs() {
        let input = frame_bin(30_000, &[0x60, 0x01], &[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(
            parse(&input),
            Ok(Vector::Frame(Frame {
                fork: Fork::Amsterdam,
                gas: 30_000,
                code: &[0x60, 0x01],
                calldata: &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            }))
        );
        assert_eq!(
            encode_frame(
                Fork::Amsterdam,
                30_000,
                &[0x60, 0x01],
                &[1, 2, 3, 4, 5, 6, 7, 8, 9]
            ),
            input
        );
        // PUSH1 1 and the end of the code: 3 gas, no output.
        let outcome = run(&input, &HostCrypto);
        assert_eq!(
            outcome,
            Outcome::Frame(FrameOutput {
                result: FrameResult::Success,
                gas_left: 29_997,
                output_len: 0,
                output_hash: KECCAK_EMPTY,
            })
        );
        let output = outcome.encode();
        assert_eq!(output.len(), FRAME_OUTPUT_LEN);
        assert_eq!(output[..8], [STATUS_EXECUTED, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(output[8..16], 29_997u64.to_le_bytes());
        assert_eq!(output[16..], KECCAK_EMPTY.0);
    }

    #[test]
    fn frames_return_revert_halt_and_block() {
        // MSTORE 0x2a at 0, RETURN its last byte: four PUSH1s, MSTORE and its one word of
        // memory, 3 gas each; RETURN expands nothing.
        let code = [0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x01, 0x60, 0x1f, 0xf3];
        let returned = run(&frame_bin(100, &code, &[]), &HostCrypto);
        assert_eq!(
            returned,
            Outcome::Frame(FrameOutput {
                result: FrameResult::Success,
                gas_left: 100 - 18,
                output_len: 1,
                output_hash: HostCrypto.keccak256(&[0x2a]),
            })
        );
        let mut reverting = code;
        reverting[9] = 0xfd;
        let Outcome::Frame(reverted) = run(&frame_bin(100, &reverting, &[]), &HostCrypto) else {
            panic!("not executed");
        };
        assert_eq!(
            (reverted.result, reverted.gas_left, reverted.output_len),
            (FrameResult::Revert, 82, 1)
        );
        // POP on an empty stack: the halt forfeits the gas and the output.
        assert_eq!(
            run(&frame_bin(100, &[0x50], &[]), &HostCrypto),
            Outcome::Frame(FrameOutput {
                result: FrameResult::Halt,
                gas_left: 0,
                output_len: 0,
                output_hash: KECCAK_EMPTY,
            })
        );
        // ADDRESS needs the transaction layer.
        let blocked = run(&frame_bin(100, &[0x60, 0x01, 0x30], &[]), &HostCrypto);
        assert_eq!(
            blocked,
            Outcome::Blocked {
                feature: Feature::Opcode(0x30),
                pre_state_root: EMPTY_TRIE_ROOT,
            }
        );
        assert_eq!(blocked.encode()[..4], [STATUS_BLOCKED, 2, 0, 0x30]);
        // Gas past the interpreter's counter is a malformed vector.
        assert_eq!(
            run(&frame_bin(MAX_FRAME_GAS + 1, &[], &[]), &HostCrypto),
            Outcome::Malformed(InputError::Gas)
        );
        assert_eq!(
            run(&frame_bin(MAX_FRAME_GAS, &[0x5a], &[]), &HostCrypto),
            Outcome::Frame(FrameOutput {
                result: FrameResult::Success,
                gas_left: MAX_FRAME_GAS - 2,
                output_len: 0,
                output_hash: KECCAK_EMPTY,
            })
        );
    }

    #[test]
    fn a_transaction_that_does_not_decode_is_rejected_on_the_pre_state() {
        let input = sample();
        let root = state_test(&input).pre_state_root(&HostCrypto).unwrap();
        assert_ne!(root, EMPTY_TRIE_ROOT);
        let outcome = run(&input, &HostCrypto);
        // keccak256(rlp([])): a rejected transaction logs nothing.
        let no_logs = Logs::new().hash(&mut Vec::new(), &HostCrypto);
        assert_eq!(
            outcome,
            Outcome::State(StateOutput {
                post_state_root: root,
                logs_hash: no_logs,
                rejected: true,
            })
        );
        let output = outcome.encode();
        assert_eq!(output.len(), STATE_OUTPUT_LEN);
        assert_eq!(output[0], STATUS_EXECUTED);
        assert_eq!(output[1..33], root.0);
        assert_eq!(output[33..65], no_logs.0);
        assert_eq!(output[65], 1);
    }

    #[test]
    fn the_empty_pre_state_has_the_empty_trie_root() {
        let input = state_test_bin(&[], &[]);
        let test = state_test(&input);
        assert!(test.accounts.is_empty());
        assert!(test.transaction.is_empty());
        assert_eq!(test.pre_state_root(&HostCrypto), Some(EMPTY_TRIE_ROOT));
    }

    #[test]
    fn a_zero_slot_is_left_out_of_the_storage_trie() {
        let mut without_zero = sample_accounts();
        without_zero[0].storage.remove(1);
        let with_zero = state_test_bin(&sample_accounts(), &[]);
        let without_zero = state_test_bin(&without_zero, &[]);
        assert_eq!(
            state_test(&with_zero).pre_state_root(&HostCrypto),
            state_test(&without_zero).pre_state_root(&HostCrypto)
        );
        // An account whose slots are all zero has the empty storage trie: the same root as with
        // no slots at all.
        let mut all_zero = sample_accounts();
        all_zero[2].storage = vec![(key(9), word(0))];
        let mut no_slots = sample_accounts();
        no_slots[2].storage.clear();
        assert_eq!(
            state_test(&state_test_bin(&all_zero, &[])).pre_state_root(&HostCrypto),
            state_test(&state_test_bin(&no_slots, &[])).pre_state_root(&HostCrypto)
        );
    }

    #[test]
    fn the_root_is_the_trie_of_the_encoded_accounts() {
        // One empty account: the state trie holds one leaf, rlp([0, 0, empty root, empty
        // code hash]) under keccak256(address).
        let account = Account {
            address: [0x20; 20],
            nonce: 0,
            balance: 0,
            code: Vec::new(),
            storage: Vec::new(),
        };
        let input = state_test_bin(&[account], &[]);
        let leaf = hex::decode(&format!(
            "f8448080a0{}a0{}",
            hex::encode(&EMPTY_TRIE_ROOT.0),
            hex::encode(&KECCAK_EMPTY.0)
        ))
        .unwrap();
        let mut entries = vec![(HostCrypto.keccak256(&[0x20; 20]).0, leaf)];
        assert_eq!(
            state_test(&input).pre_state_root(&HostCrypto),
            trie::root(&mut entries, &HostCrypto)
        );
    }

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn random_u256(state: &mut u64) -> U256 {
        // Every byte length from 0 to 32, so each RLP integer form shows up.
        let bits = next(state) % 257;
        let value = U256([next(state), next(state), next(state), next(state)]);
        match bits {
            0 => U256::ZERO,
            256 => value,
            _ => value.shift_right(U256::from_u64(256 - bits)),
        }
    }

    #[test]
    fn leaves_match_the_rlp_encoder() {
        let mut state = 0x5eed_u64;
        for _ in 0..2000 {
            let nonce = random_u256(&mut state);
            let balance = random_u256(&mut state);
            let storage_root = B256(random_u256(&mut state).to_be_bytes());
            let code_hash = B256(random_u256(&mut state).to_be_bytes());

            let mut expected = Vec::new();
            rlp::write_u256(&mut expected, &nonce);
            assert_eq!(storage_leaf(&nonce).as_ref(), expected.as_slice());

            let mut payload = Vec::new();
            rlp::write_u256(&mut payload, &nonce);
            rlp::write_u256(&mut payload, &balance);
            rlp::write_bytes(&mut payload, &storage_root.0);
            rlp::write_bytes(&mut payload, &code_hash.0);
            let mut expected = Vec::new();
            rlp::write_list_header(&mut expected, payload.len());
            expected.extend(payload);
            let leaf = account_leaf(&nonce, &balance, &storage_root, &code_hash);
            assert_eq!(leaf.as_ref(), expected.as_slice(), "{nonce:?} {balance:?}");
        }
    }

    #[test]
    fn every_truncation_is_malformed() {
        for input in [sample(), frame_bin(1, &[1, 2, 3], &[4])] {
            for len in 0..input.len() {
                let outcome = run(&input[..len], &HostCrypto);
                assert!(
                    matches!(outcome, Outcome::Malformed(_)),
                    "{len} of {}: {outcome:?}",
                    input.len()
                );
            }
        }
        // A cut on a field boundary leaves a well-formed prefix: only a short read reports it.
        let input = sample();
        assert_eq!(parse(&input[..8 + 408]), Err(InputError::Truncated));
    }

    #[test]
    fn a_byte_after_the_last_record_is_malformed() {
        for mut input in [sample(), frame_bin(1, &[], &[])] {
            input.push(0);
            assert_eq!(parse(&input), Err(InputError::Trailing));
            assert_eq!(
                run(&input, &HostCrypto).encode(),
                [STATUS_MALFORMED, InputError::Trailing as u8]
            );
        }
    }

    #[test]
    fn the_header_is_checked() {
        let good = sample();
        for (position, value) in [
            (0, b'E'),
            (4, 2),
            (5, 3),
            (5, 0),
            (6, 0x14),
            (6, 0x13),
            (6, 0x16),
            (7, 1),
        ] {
            let mut input = good.clone();
            input[position] = value;
            assert_eq!(parse(&input), Err(InputError::Header), "byte {position}");
        }
        // Osaka's index names the test-only Osaka instantiation.
        let mut osaka = good.clone();
        osaka[6] = 0x12;
        assert!(matches!(
            parse(&osaka),
            Ok(Vector::StateTest(StateTest {
                fork: Fork::Osaka,
                ..
            }))
        ));
    }

    #[test]
    fn nonzero_padding_is_malformed() {
        let accounts = sample_accounts();
        let good = state_test_bin(&accounts, &[0x02, 0xc1, 0x80]);
        // The coinbase's padding, the account count's, the first account header's, its code's
        // (5 bytes, padded to 8), the transaction length's and the transaction's.
        let first_account = 8 + 408 + 8;
        let code_padding = first_account + 32 + 64 + 5;
        let transaction = good.len() - 16;
        for position in [
            8 + 20,
            8 + 408 + 4,
            first_account + 28,
            code_padding,
            code_padding + 2,
            transaction + 4,
            transaction + 8 + 3,
        ] {
            let mut input = good.clone();
            assert_eq!(input[position], 0, "byte {position} is padding");
            input[position] = 1;
            assert_eq!(parse(&input), Err(InputError::Padding), "byte {position}");
        }
        let frame = frame_bin(1, &[0xaa], &[0xbb]);
        for position in [8 + 16 + 1, 8 + 16 + 8 + 7] {
            let mut input = frame.clone();
            input[position] = 1;
            assert_eq!(
                parse(&input),
                Err(InputError::Padding),
                "frame byte {position}"
            );
        }
    }

    #[test]
    fn accounts_and_slots_must_strictly_increase() {
        let mut swapped = sample_accounts();
        swapped.swap(0, 1);
        assert_eq!(
            parse(&state_test_bin(&swapped, &[])),
            Err(InputError::Order)
        );
        let mut duplicated = sample_accounts();
        duplicated[1].address = duplicated[0].address;
        assert_eq!(
            parse(&state_test_bin(&duplicated, &[])),
            Err(InputError::Order)
        );
        let mut slots_swapped = sample_accounts();
        slots_swapped[0].storage.swap(0, 2);
        assert_eq!(
            parse(&state_test_bin(&slots_swapped, &[])),
            Err(InputError::Order)
        );
        let mut slot_twice = sample_accounts();
        slot_twice[0].storage[1].0 = slot_twice[0].storage[0].0;
        assert_eq!(
            parse(&state_test_bin(&slot_twice, &[])),
            Err(InputError::Order)
        );
    }

    #[test]
    fn counts_and_lengths_past_the_input_are_truncated_without_allocating() {
        let good = sample();
        let count_at = 8 + 408;
        let first_account = count_at + 8;
        // Each field set to u32::MAX: the account count, the first account's code length and
        // slot count, and the transaction length.
        for position in [
            count_at,
            first_account + 20,
            first_account + 24,
            good.len() - 16,
        ] {
            let mut input = good.clone();
            input[position..position + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_eq!(parse(&input), Err(InputError::Truncated), "byte {position}");
        }
        // One account more than the records hold: the transaction section is too short for it.
        let mut input = good.clone();
        input[count_at..count_at + 4].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(parse(&input), Err(InputError::Truncated));
    }

    #[test]
    fn no_byte_flip_panics_or_blocks_a_changed_layout() {
        let input = sample();
        let reference = run(&input, &HostCrypto);
        for position in 0..input.len() {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut mutated = input.clone();
                mutated[position] ^= flip;
                let outcome = run(&mutated, &HostCrypto);
                match outcome {
                    Outcome::Malformed(error) => assert_ne!(error, InputError::EmptyLeaf),
                    // A flip inside a value (a word, the code, the transaction) keeps the layout,
                    // and no flip makes the three transaction bytes a transaction: it stays
                    // rejected, and one in the transaction leaves the pre-state root as it was.
                    Outcome::State(output) => {
                        assert!(output.rejected, "byte {position}");
                        if position >= input.len() - 8 {
                            assert_eq!(outcome, reference, "byte {position}");
                        }
                    }
                    Outcome::Blocked { feature, .. } => {
                        panic!("byte {position} blocked on {feature:?}")
                    }
                    // No flip turns the kind byte (1) into a frame's (2).
                    Outcome::Frame(frame) => panic!("byte {position} ran a frame: {frame:?}"),
                }
            }
        }
    }

    #[test]
    fn malformed_outputs_carry_the_error_code() {
        assert_eq!(
            run(&[], &HostCrypto).encode(),
            [STATUS_MALFORMED, InputError::Truncated as u8]
        );
        assert_eq!(
            run(b"evmt\x01\x09\x15\x00", &HostCrypto).encode(),
            [STATUS_MALFORMED, InputError::Header as u8]
        );
    }
}
