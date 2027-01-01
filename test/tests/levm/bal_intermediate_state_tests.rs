//! EIP-7928: the block access list of a block certifies the state after every position
//! of its body.
//!
//! EIP-7928 numbers the positions of a body: `0` for the system calls before the
//! transactions, `1..=n` for its `n` transactions, and `n + 1` for the withdrawals and
//! the system calls after them. Each block below is built by the payload builder and
//! imported through `Blockchain::add_block`, so its header commits to its list. The
//! certificate then checks that:
//!
//! - `keccak256(rlp(list))` is the `block_access_list_hash` of the header;
//! - for every `i` in `0..=n + 1`, the state after position `i` equals the state that
//!   `list.up_to(i)` rebuilds on the state before the block, in the balance, the nonce,
//!   the code hash and every storage slot of every checked account;
//! - the state after the block equals the state that the whole list rebuilds.
//!
//! The list comes from `Evm::execute_block`. The states after each position come from a
//! second run that goes through the phases of `LEVM::execute_block` one at a time. That
//! run records its own list, receipts and requests, which must equal those of the first
//! one, so its states are those of the execution that produced the list.
//!
//! The checked accounts and slots are the union of the genesis allocation, of every
//! account and slot that the checked list names, and of the caches of every execution
//! snapshot: the state before the block, the state after each position of the second run
//! and the state after the whole block. A change that the list leaves out, and a change
//! that it makes up for an account or slot the execution never touched, fail the
//! certificate just like a change that it gets wrong.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::BufReader,
    path::PathBuf,
    sync::Arc,
};

use bytes::Bytes;
use ethereum_types::BigEndianHash;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    payload::{BuildPayloadArgs, create_payload},
    vm::StoreVmDatabase,
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    evm::calculate_create_address,
    types::{
        AuthorizationTuple, Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction,
        EIP7702Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Receipt, Transaction,
        TxKind, Withdrawal,
        block_access_list::{
            AccountChanges, BalanceChange, BlockAccessList, CodeChange, SlotChange, StorageChange,
        },
        compute_receipts_root_and_logs_bloom,
        requests::Requests,
    },
    utils::{keccak, u256_to_h256},
};
use ethrex_crypto::NativeCrypto;
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_levm::{constants::SET_CODE_DELEGATION_BYTES, db::gen_db::GeneralizedDatabase};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store};
use ethrex_vm::{
    Evm,
    backends::{
        VMType,
        levm::{LEVM, extract_all_requests_levm},
    },
};
use secp256k1::{Message as SecpMessage, SECP256K1, SecretKey};

// ==================== Accounts, contracts and transactions ====================

const GWEI: u64 = 1_000_000_000;
const ETHER: u64 = 1_000_000_000_000_000_000;
const MAX_FEE_PER_GAS: u64 = 10 * GWEI;
const CALL_GAS_LIMIT: u64 = 1_000_000;
const COINBASE: Address = H160([0xc0; 20]);
const BEACON_ROOT: H256 = H256([0xbe; 32]);

/// Contract addresses, far from the genesis allocation and the precompiles.
const STORE: Address = H160([0x51; 20]);
const STORE_THEN_REVERT: Address = H160([0x52; 20]);
const FACTORY: Address = H160([0x53; 20]);
const OLD_SELFDESTRUCT: Address = H160([0x54; 20]);
const FACTORY_THEN_CALL: Address = H160([0x55; 20]);
/// Plain accounts that receive value and never send a transaction.
const RECIPIENT_1: Address = H160([0xa1; 20]);
const RECIPIENT_2: Address = H160([0xa2; 20]);
const RECIPIENT_3: Address = H160([0xa3; 20]);
const BENEFICIARY: Address = H160([0xbe; 20]);

/// `SSTORE(calldata[0..32], calldata[32..64])`.
const STORE_CODE: [u8; 8] = [0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00];
/// `SSTORE(calldata[0..32], calldata[32..64])`, then `REVERT(0, 0)`.
const STORE_THEN_REVERT_CODE: [u8; 12] = [
    0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x60, 0x00, 0x60, 0x00, 0xfd,
];
/// `CREATE2` with the call value, the salt `calldata[0..32]` and the init code
/// `calldata[32..]`, then `SSTORE(0, created address)`.
const FACTORY_CODE: [u8; 23] = [
    0x36, // CALLDATASIZE
    0x60, 0x20, // PUSH1 32
    0x90, // SWAP1
    0x03, // SUB: init code size
    0x80, // DUP1
    0x60, 0x20, // PUSH1 32
    0x60, 0x00, // PUSH1 0
    0x37, // CALLDATACOPY(0, 32, size)
    0x60, 0x00, // PUSH1 0
    0x35, // CALLDATALOAD: salt
    0x90, // SWAP1
    0x60, 0x00, // PUSH1 0
    0x34, // CALLVALUE
    0xf5, // CREATE2(value, 0, size, salt)
    0x60, 0x00, // PUSH1 0
    0x55, // SSTORE(0, address)
    0x00, // STOP
];
/// The `CREATE2` of [`FACTORY_CODE`], then `SSTORE(0, created address)`, a call to the
/// created address with no value and no data, and `SSTORE(1, success of the call)`.
const FACTORY_THEN_CALL_CODE: [u8; 40] = [
    0x36, // CALLDATASIZE
    0x60, 0x20, // PUSH1 32
    0x90, // SWAP1
    0x03, // SUB: init code size
    0x80, // DUP1
    0x60, 0x20, // PUSH1 32
    0x60, 0x00, // PUSH1 0
    0x37, // CALLDATACOPY(0, 32, size)
    0x60, 0x00, // PUSH1 0
    0x35, // CALLDATALOAD: salt
    0x90, // SWAP1
    0x60, 0x00, // PUSH1 0
    0x34, // CALLVALUE
    0xf5, // CREATE2(value, 0, size, salt)
    0x80, // DUP1
    0x60, 0x00, // PUSH1 0
    0x55, // SSTORE(0, address)
    0x60, 0x00, // PUSH1 0: return size
    0x60, 0x00, // PUSH1 0: return offset
    0x60, 0x00, // PUSH1 0: argument size
    0x60, 0x00, // PUSH1 0: argument offset
    0x60, 0x00, // PUSH1 0: value
    0x85, // DUP6: address
    0x5a, // GAS
    0xf1, // CALL
    0x60, 0x01, // PUSH1 1
    0x55, // SSTORE(1, success)
    0x00, // STOP
];

/// `SELFDESTRUCT(beneficiary)`.
fn selfdestruct_code(beneficiary: Address) -> Bytes {
    let mut code = vec![0x73];
    code.extend_from_slice(beneficiary.as_bytes());
    code.push(0xff);
    Bytes::from(code)
}

/// Init code that deploys `runtime`, at most 32 bytes long.
fn init_code_for(runtime: &[u8]) -> Bytes {
    let length = u8::try_from(runtime.len()).expect("runtime fits a PUSH");
    assert!((1..=32).contains(&length), "runtime must fit a single word");
    let mut code = vec![0x5f + length];
    code.extend_from_slice(runtime);
    // MSTORE(0, runtime), RETURN(32 - length, length)
    code.extend_from_slice(&[0x60, 0x00, 0x52, 0x60, length, 0x60, 32 - length, 0xf3]);
    Bytes::from(code)
}

/// Call data that makes [`STORE_CODE`] write `value` to `slot`.
fn store_call(slot: u64, value: u64) -> Bytes {
    let mut data = U256::from(slot).to_big_endian().to_vec();
    data.extend_from_slice(&U256::from(value).to_big_endian());
    Bytes::from(data)
}

/// Call data that makes [`FACTORY_CODE`] run `CREATE2` with `salt` and `init_code`.
fn factory_call(salt: u64, init_code: &[u8]) -> Bytes {
    let mut data = U256::from(salt).to_big_endian().to_vec();
    data.extend_from_slice(init_code);
    Bytes::from(data)
}

/// The EIP-7702 delegation indicator to `target`.
fn delegation_to(target: Address) -> Bytes {
    let mut code = SET_CODE_DELEGATION_BYTES.to_vec();
    code.extend_from_slice(target.as_bytes());
    Bytes::from(code)
}

fn contract(code: &[u8], balance: U256, storage: &[(u64, u64)]) -> GenesisAccount {
    GenesisAccount {
        code: Bytes::copy_from_slice(code),
        storage: storage
            .iter()
            .map(|&(slot, value)| (U256::from(slot), U256::from(value)))
            .collect(),
        balance,
        nonce: 1,
    }
}

fn funded(balance: U256) -> GenesisAccount {
    GenesisAccount {
        code: Bytes::new(),
        storage: BTreeMap::new(),
        balance,
        nonce: 0,
    }
}

/// A key that signs transactions or authorizations, with its address.
struct Key {
    secret: SecretKey,
    signer: Signer,
    address: Address,
}

impl Key {
    fn new(byte: u8) -> Self {
        let secret = SecretKey::from_slice(&[byte; 32]).expect("valid secret key");
        let local = LocalSigner::new(secret);
        let address = local.address;
        Self {
            secret,
            signer: local.into(),
            address,
        }
    }

    async fn call(
        &self,
        chain_id: u64,
        nonce: u64,
        tip: u64,
        to: TxKind,
        value: U256,
        data: Bytes,
    ) -> Transaction {
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: tip,
            max_fee_per_gas: MAX_FEE_PER_GAS,
            gas_limit: CALL_GAS_LIMIT,
            to,
            value,
            data,
            ..Default::default()
        });
        tx.sign_inplace(&self.signer)
            .await
            .expect("sign transaction");
        tx
    }

    async fn transfer(
        &self,
        chain_id: u64,
        nonce: u64,
        tip: u64,
        to: Address,
        value: u64,
    ) -> Transaction {
        self.call(
            chain_id,
            nonce,
            tip,
            TxKind::Call(to),
            value.into(),
            Bytes::new(),
        )
        .await
    }

    async fn set_code(
        &self,
        chain_id: u64,
        nonce: u64,
        to: Address,
        data: Bytes,
        authorization: AuthorizationTuple,
    ) -> Transaction {
        let mut tx = Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: GWEI,
            max_fee_per_gas: MAX_FEE_PER_GAS,
            gas_limit: CALL_GAS_LIMIT,
            to,
            value: U256::zero(),
            data,
            access_list: Vec::new(),
            authorization_list: vec![authorization],
            ..Default::default()
        });
        tx.sign_inplace(&self.signer)
            .await
            .expect("sign set-code transaction");
        tx
    }

    /// An EIP-7702 authorization of this key: `keccak(0x05 || rlp([chain_id, address, nonce]))`.
    fn authorize(&self, chain_id: u64, target: Address, nonce: u64) -> AuthorizationTuple {
        let mut message = vec![0x05];
        (U256::from(chain_id), target, nonce).encode(&mut message);
        let digest = SecpMessage::from_digest(keccak(&message).0);
        let (recovery_id, signature) = SECP256K1
            .sign_ecdsa_recoverable(&digest, &self.secret)
            .serialize_compact();
        AuthorizationTuple {
            chain_id: U256::from(chain_id),
            address: target,
            nonce,
            y_parity: U256::from(i32::from(recovery_id) as u64),
            r_signature: U256::from_big_endian(&signature[..32]),
            s_signature: U256::from_big_endian(&signature[32..]),
        }
    }
}

// ==================== Building and importing a block ====================

fn genesis_with(accounts: &[(Address, GenesisAccount)]) -> Genesis {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures/genesis/l1-bal.json");
    let file = File::open(path).expect("open the Amsterdam genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse the Amsterdam genesis");
    for (address, account) in accounts {
        assert!(
            genesis.alloc.insert(*address, account.clone()).is_none(),
            "{address:#x} is already in the genesis allocation"
        );
    }
    genesis
}

async fn store_for(genesis: &Genesis) -> Store {
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("add the genesis state");
    store
}

/// Builds block 1 with the payload builder from `transactions` and `withdrawals`, and
/// imports it on a fresh store, which checks its header: state root, receipts and the
/// hash of its block access list.
async fn build_and_import(
    genesis: &Genesis,
    transactions: Vec<Transaction>,
    withdrawals: Vec<Withdrawal>,
) -> Block {
    let store = store_for(genesis).await;
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    let expected = transactions
        .iter()
        .map(|tx| tx.hash(&NativeCrypto))
        .collect::<Vec<_>>();
    for tx in transactions {
        blockchain
            .add_transaction_to_pool(tx)
            .await
            .expect("transaction enters the pool");
    }
    let parent = store.get_block_header(0).unwrap().expect("genesis header");
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: COINBASE,
        random: H256::zero(),
        withdrawals: Some(withdrawals),
        beacon_root: Some(BEACON_ROOT),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, &store, Bytes::new()).expect("create the payload");
    let block = blockchain
        .build_payload(payload)
        .expect("build the payload")
        .payload;
    let included = block
        .body
        .transactions
        .iter()
        .map(|tx| tx.hash(&NativeCrypto))
        .collect::<Vec<_>>();
    assert_eq!(
        included, expected,
        "the builder must include every transaction, in the scenario's order"
    );
    Blockchain::new(store_for(genesis).await, BlockchainOptions::default())
        .add_block(block.clone())
        .expect("the built block imports");
    block
}

// ==================== Reading states ====================

/// The checked fields of one account.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountView {
    balance: U256,
    nonce: u64,
    code_hash: H256,
    storage: BTreeMap<U256, U256>,
}

/// The checked accounts of a state; a missing account reads as the empty account.
type StateView = BTreeMap<Address, AccountView>;

/// The checked addresses, each with its checked slots.
type Universe = BTreeMap<Address, BTreeSet<U256>>;

fn read_state(snapshot: &GeneralizedDatabase, universe: &Universe) -> StateView {
    let mut db = snapshot.clone();
    universe
        .iter()
        .map(|(&address, slots)| {
            let info = db.get_account(address).expect("read account").info.clone();
            let storage = slots
                .iter()
                .map(|&slot| {
                    let value = db
                        .storage_value(address, u256_to_h256(slot))
                        .expect("read slot");
                    (slot, value)
                })
                .collect();
            let view = AccountView {
                balance: info.balance,
                nonce: info.nonce,
                code_hash: info.code_hash,
                storage,
            };
            (address, view)
        })
        .collect()
}

/// The databases that hold the state before the block, after each position `0..=n + 1`
/// and after the whole block. [`read_state`] reads a copy, so reading leaves them as
/// they are.
struct Snapshots {
    pre: GeneralizedDatabase,
    after: Vec<GeneralizedDatabase>,
    post: GeneralizedDatabase,
}

impl Snapshots {
    fn all(&self) -> impl Iterator<Item = &GeneralizedDatabase> {
        std::iter::once(&self.pre)
            .chain(&self.after)
            .chain(std::iter::once(&self.post))
    }
}

/// Every account and slot in the genesis allocation or in the caches of any snapshot.
///
/// Taking every snapshot, not only the last ones, keeps what an earlier position loaded
/// even if a later position drops it from the caches. `SELFDESTRUCT` takes the cached
/// storage of the accounts it destroys, though EIP-6780 limits those to accounts created
/// in the same transaction, whose storage no earlier snapshot holds.
fn universe_of(genesis: &Genesis, snapshots: &Snapshots) -> Universe {
    let mut universe = Universe::new();
    for (&address, account) in &genesis.alloc {
        universe
            .entry(address)
            .or_default()
            .extend(account.storage.keys().copied());
    }
    for db in snapshots.all() {
        for cache in [&db.current_accounts_state, &db.initial_accounts_state] {
            for (&address, account) in cache {
                universe
                    .entry(address)
                    .or_default()
                    .extend(account.storage.keys().map(|key| key.into_uint()));
            }
        }
    }
    universe
}

/// `universe` with every account and slot that `bal` names, written or read.
fn with_list(universe: &Universe, bal: &BlockAccessList) -> Universe {
    let mut universe = universe.clone();
    for account in bal.accounts() {
        universe
            .entry(account.address)
            .or_default()
            .extend(account.all_storage_slots());
    }
    universe
}

// ==================== The certificate ====================

/// A position of the certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Position {
    /// After the system calls and the first `i` transactions, rebuilt from `up_to(i)`;
    /// `n + 1` is after the withdrawals and the system calls after the transactions.
    After(u32),
    /// After the whole block, rebuilt from the whole list.
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Balance,
    Nonce,
    CodeHash,
    Storage(U256),
}

/// A field whose value the list does not rebuild.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Mismatch {
    position: Position,
    address: Address,
    field: Field,
    rebuilt: U256,
    state: U256,
}

#[derive(Debug, PartialEq, Eq)]
struct CertificateFailure {
    /// The header's commitment and the hash of the list, when they differ.
    hash: Option<(Option<H256>, H256)>,
    mismatches: Vec<Mismatch>,
}

impl CertificateFailure {
    /// Where the state checks fail, without the values.
    fn located(&self) -> Vec<(Position, Address, Field)> {
        self.mismatches
            .iter()
            .map(|m| (m.position, m.address, m.field))
            .collect()
    }
}

/// The fields of `state` that `list` does not rebuild from `pre`.
fn mismatches_at(
    position: Position,
    list: &BlockAccessList,
    pre: &StateView,
    state: &StateView,
) -> Vec<Mismatch> {
    let mut found = Vec::new();
    for (&address, account) in state {
        let before = &pre[&address];
        let mut check = |field, rebuilt: U256, state: U256| {
            if rebuilt != state {
                found.push(Mismatch {
                    position,
                    address,
                    field,
                    rebuilt,
                    state,
                });
            }
        };
        check(
            Field::Balance,
            list.balance_after(address, before.balance),
            account.balance,
        );
        check(
            Field::Nonce,
            list.nonce_after(address, before.nonce).into(),
            account.nonce.into(),
        );
        check(
            Field::CodeHash,
            list.code_hash_after(address, before.code_hash).into_uint(),
            account.code_hash.into_uint(),
        );
        for (&slot, &value) in &account.storage {
            check(
                Field::Storage(slot),
                list.storage_after(address, slot, before.storage[&slot]),
                value,
            );
        }
    }
    found
}

/// Checks that `bal` is the list the header commits to, that `bal.up_to(i)` rebuilds the
/// state after every position `i` from the state before the block, and that the whole
/// list rebuilds the state after the block.
///
/// The states are read on `universe` with every account and slot that `bal` names, so a
/// list that writes to an account or slot that the execution never touched is checked
/// there too, against the value the snapshots hold: the empty account and the zero word.
fn certify(
    header: &BlockHeader,
    bal: &BlockAccessList,
    universe: &Universe,
    snapshots: &Snapshots,
) -> Result<(), CertificateFailure> {
    let list_hash = bal.compute_hash(&NativeCrypto);
    let hash = (header.block_access_list_hash != Some(list_hash))
        .then_some((header.block_access_list_hash, list_hash));
    let universe = with_list(universe, bal);
    let pre = read_state(&snapshots.pre, &universe);
    let mut mismatches = Vec::new();
    for (index, snapshot) in snapshots.after.iter().enumerate() {
        let index = u32::try_from(index).expect("position fits u32");
        mismatches.extend(mismatches_at(
            Position::After(index),
            &bal.up_to(index),
            &pre,
            &read_state(snapshot, &universe),
        ));
    }
    mismatches.extend(mismatches_at(
        Position::Block,
        bal,
        &pre,
        &read_state(&snapshots.post, &universe),
    ));
    if hash.is_none() && mismatches.is_empty() {
        Ok(())
    } else {
        Err(CertificateFailure { hash, mismatches })
    }
}

/// A certified block: its list and the snapshots that the certificate reads.
struct Certified {
    block: Block,
    bal: BlockAccessList,
    receipts: Vec<Receipt>,
    /// The accounts and slots of the genesis allocation and of the caches of every
    /// snapshot. The certificate adds those of the list it checks.
    universe: Universe,
    snapshots: Snapshots,
    /// The state after each position `0..=n + 1`, on the universe and the block's list.
    after: Vec<StateView>,
}

impl Certified {
    fn certify_list(&self, bal: &BlockAccessList) -> Result<(), CertificateFailure> {
        certify(&self.block.header, bal, &self.universe, &self.snapshots)
    }

    /// Certifies `bal` against a header that commits to it, so only the state checks can
    /// fail.
    fn certify_committed(&self, bal: &BlockAccessList) -> Result<(), CertificateFailure> {
        let mut header = self.block.header.clone();
        header.block_access_list_hash = Some(bal.compute_hash(&NativeCrypto));
        certify(&header, bal, &self.universe, &self.snapshots)
    }

    fn after(&self, index: usize, address: Address) -> &AccountView {
        &self.after[index][&address]
    }

    fn last_position(&self) -> u32 {
        u32::try_from(self.block.body.transactions.len() + 1).expect("position fits u32")
    }
}

/// The states after each position, from a run that goes through the phases of
/// `LEVM::execute_block` one at a time, with the list, receipts and requests that run
/// records.
struct Replay {
    after: Vec<GeneralizedDatabase>,
    bal: BlockAccessList,
    receipts: Vec<Receipt>,
    requests: Vec<Requests>,
}

fn replay_by_position(store: &Store, parent: &BlockHeader, block: &Block) -> Replay {
    let vm_db = StoreVmDatabase::new(store.clone(), parent.clone()).expect("parent state");
    let mut evm = Evm::new_for_l1(vm_db, Arc::new(NativeCrypto));
    let db = &mut evm.db;

    db.enable_bal_recording();
    db.set_bal_index(0);
    LEVM::prepare_block(block, db, VMType::L1, &NativeCrypto).expect("system calls");
    let mut after = vec![db.clone()];

    let mut receipts = Vec::new();
    let mut cumulative_gas_spent = 0;
    let transactions = block
        .body
        .get_transactions_with_sender(&NativeCrypto)
        .expect("recover senders");
    for (index, (tx, sender)) in (1u32..).zip(transactions) {
        db.set_bal_index(index);
        db.bal_recorder_mut()
            .expect("recording is on")
            .record_touched_address(sender);
        let report = LEVM::execute_tx(
            tx,
            sender,
            &block.header,
            db,
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .expect("execute transaction");
        cumulative_gas_spent += report.gas_spent;
        receipts.push(Receipt::new(
            tx.tx_type(),
            report.is_success(),
            cumulative_gas_spent,
            report.logs,
        ));
        after.push(db.clone());
    }

    let withdrawals = block.body.withdrawals.clone().unwrap_or_default();
    db.set_bal_index(u32::try_from(block.body.transactions.len() + 1).expect("fits u32"));
    db.bal_recorder_mut()
        .expect("recording is on")
        .extend_touched_addresses(withdrawals.iter().map(|w| w.address));
    LEVM::process_withdrawals(db, &withdrawals).expect("withdrawals");
    let requests =
        extract_all_requests_levm(&receipts, db, &block.header, VMType::L1, &NativeCrypto)
            .expect("system calls after the transactions");
    after.push(db.clone());

    let bal = db.take_bal().expect("recording is on");
    Replay {
        after,
        bal,
        receipts,
        requests,
    }
}

/// The EIP-7685 encoding of each request list, which is what the header commits to.
fn encoded(requests: &[Requests]) -> Vec<Bytes> {
    requests.iter().map(|request| request.encode().0).collect()
}

/// Builds, imports and certifies a block, and checks that the certificate is not
/// vacuous: the list writes at position 0 and the replay is the block's execution.
async fn certify_block(
    name: &str,
    genesis: &Genesis,
    transactions: Vec<Transaction>,
    withdrawals: Vec<Withdrawal>,
) -> Certified {
    let block = build_and_import(genesis, transactions, withdrawals).await;
    let store = store_for(genesis).await;
    let parent = store.get_block_header(0).unwrap().expect("genesis header");

    let vm_db = StoreVmDatabase::new(store.clone(), parent.clone()).expect("parent state");
    let mut whole = Evm::new_for_l1(vm_db, Arc::new(NativeCrypto));
    let (result, bal) = whole.execute_block(&block).expect("execute the block");
    let bal = bal.expect("an Amsterdam block records its list");
    bal.validate_ordering().expect("the list is canonical");

    // The replay is the block's execution: the same list, entry by entry and in the same
    // order, not only the same encoding, which sorts; the same receipts, so the same
    // statuses, cumulative gas and logs, hence the header's receipts root and bloom; and
    // the same requests.
    let replay = replay_by_position(&store, &parent, &block);
    assert_eq!(
        replay.bal, bal,
        "the replay must record the list of the block"
    );
    assert_eq!(
        replay.bal.compute_hash(&NativeCrypto),
        bal.compute_hash(&NativeCrypto)
    );
    assert_eq!(
        replay.receipts, result.receipts,
        "the replay must give the receipts of the block"
    );
    assert_eq!(
        compute_receipts_root_and_logs_bloom(&replay.receipts, &NativeCrypto),
        (block.header.receipts_root, block.header.logs_bloom)
    );
    assert_eq!(
        encoded(&replay.requests),
        encoded(&result.requests),
        "the replay must give the requests of the block"
    );

    let before_block = Evm::new_for_l1(
        StoreVmDatabase::new(store, parent).expect("parent state"),
        Arc::new(NativeCrypto),
    );
    let snapshots = Snapshots {
        pre: before_block.db,
        after: replay.after,
        post: whole.db,
    };
    let universe = universe_of(genesis, &snapshots);
    let checked = with_list(&universe, &bal);
    let after: Vec<StateView> = snapshots
        .after
        .iter()
        .map(|snapshot| read_state(snapshot, &checked))
        .collect();
    assert_eq!(
        after.last(),
        Some(&read_state(&snapshots.post, &checked)),
        "the replay must end in the state of the block"
    );

    let certified = Certified {
        block,
        bal,
        receipts: result.receipts,
        universe,
        snapshots,
        after,
    };
    assert_eq!(certified.certify_list(&certified.bal), Ok(()));
    assert!(
        certified.bal.accounts().iter().any(|account| account
            .storage_changes
            .iter()
            .any(|slot| slot.slot_changes.iter().any(|c| c.block_access_index == 0))),
        "the system calls before the transactions must write at position 0"
    );
    // Hex of the canonical encoding, to check against other implementations of EIP-7928.
    println!(
        "BAL_EXPORT {name} {:#x} 0x{}",
        certified.bal.compute_hash(&NativeCrypto),
        hex::encode(certified.bal.encode_to_vec())
    );
    certified
}

fn chain_id_of(genesis: &Genesis) -> u64 {
    genesis.config.chain_id
}

fn account_of(bal: &BlockAccessList, address: Address) -> &AccountChanges {
    bal.accounts()
        .iter()
        .find(|account| account.address == address)
        .unwrap_or_else(|| panic!("{address:#x} must be in the list"))
}

fn balance_indices(bal: &BlockAccessList, address: Address) -> Vec<u32> {
    account_of(bal, address)
        .balance_changes
        .iter()
        .map(|c| c.block_access_index)
        .collect()
}

// ==================== Scenarios ====================

/// Four transfers from one sender and one from another, each paying a priority fee to
/// the coinbase, so the coinbase balance grows at every position.
async fn transfers_block() -> (Certified, Key, Key) {
    let alice = Key::new(0x11);
    let bob = Key::new(0x12);
    let genesis = genesis_with(&[
        (alice.address, funded(U256::from(100) * ETHER)),
        (bob.address, funded(U256::from(100) * ETHER)),
    ]);
    let chain_id = chain_id_of(&genesis);
    let transactions = vec![
        alice
            .transfer(chain_id, 0, 2 * GWEI, RECIPIENT_1, ETHER)
            .await,
        alice
            .transfer(chain_id, 1, 2 * GWEI, RECIPIENT_2, 2 * ETHER)
            .await,
        alice.transfer(chain_id, 2, 2 * GWEI, RECIPIENT_3, 3).await,
        alice.transfer(chain_id, 3, 2 * GWEI, RECIPIENT_1, 4).await,
        bob.transfer(chain_id, 0, GWEI, RECIPIENT_2, 5).await,
    ];
    let certified = certify_block("transfers", &genesis, transactions, Vec::new()).await;
    (certified, alice, bob)
}

#[tokio::test]
async fn transfers_and_coinbase_fees_rebuild_at_every_position() {
    let (certified, alice, bob) = transfers_block().await;
    let bal = &certified.bal;
    // Each transfer logs its value (EIP-7708), so the replay's receipts match on logs.
    assert!(certified.receipts.iter().all(|r| !r.logs.is_empty()));

    let coinbase: Vec<U256> = (0..=5)
        .map(|i| certified.after(i, COINBASE).balance)
        .collect();
    assert!(
        coinbase.windows(2).all(|pair| pair[0] < pair[1]),
        "every transaction must pay the coinbase: {coinbase:?}"
    );
    assert_eq!(balance_indices(bal, COINBASE), vec![1, 2, 3, 4, 5]);
    assert_eq!(balance_indices(bal, alice.address), vec![1, 2, 3, 4]);
    assert_eq!(balance_indices(bal, bob.address), vec![5]);
    assert_eq!(balance_indices(bal, RECIPIENT_1), vec![1, 4]);
    assert_eq!(balance_indices(bal, RECIPIENT_2), vec![2, 5]);
    assert_eq!(certified.after(3, RECIPIENT_1).balance, ETHER.into());
    assert_eq!(
        certified.after(4, RECIPIENT_1).balance,
        U256::from(ETHER + 4)
    );
    for i in 0..=4 {
        assert_eq!(certified.after(i, alice.address).nonce, i as u64);
    }
}

/// One slot goes non-zero, non-zero, zero; another goes from its value before the block
/// to a new value and back, each write in its own transaction.
#[tokio::test]
async fn storage_write_overwrite_and_reset_rebuild_at_every_position() {
    let sender = Key::new(0x21);
    let genesis = genesis_with(&[
        (sender.address, funded(U256::from(100) * ETHER)),
        (STORE, contract(&STORE_CODE, U256::zero(), &[(1, 5)])),
    ]);
    let chain_id = chain_id_of(&genesis);
    let mut transactions = Vec::new();
    for (nonce, (slot, value)) in [(0, 1), (0, 2), (0, 0), (1, 7), (1, 5)]
        .into_iter()
        .enumerate()
    {
        transactions.push(
            sender
                .call(
                    chain_id,
                    nonce as u64,
                    GWEI,
                    TxKind::Call(STORE),
                    U256::zero(),
                    store_call(slot, value),
                )
                .await,
        );
    }
    let certified = certify_block("storage", &genesis, transactions, Vec::new()).await;

    let slots = &account_of(&certified.bal, STORE).storage_changes;
    let changes = |slot: u64| -> Vec<(u32, U256)> {
        slots
            .iter()
            .find(|s| s.slot == U256::from(slot))
            .expect("slot is written")
            .slot_changes
            .iter()
            .map(|c| (c.block_access_index, c.post_value))
            .collect()
    };
    assert_eq!(
        changes(0),
        vec![(1, 1.into()), (2, 2.into()), (3, U256::zero())]
    );
    assert_eq!(changes(1), vec![(4, 7.into()), (5, 5.into())]);
    let slot_0: Vec<U256> = (0..=6)
        .map(|i| certified.after(i, STORE).storage[&U256::zero()])
        .collect();
    let expected: Vec<U256> = [0, 1, 2, 0, 0, 0, 0].map(U256::from).to_vec();
    assert_eq!(slot_0, expected);
}

/// A reverted call between two successful ones: its sender still pays and bumps its
/// nonce, while its value transfer and storage write never reach the list.
#[tokio::test]
async fn reverted_transaction_keeps_only_fee_and_nonce() {
    let sender = Key::new(0x31);
    let genesis = genesis_with(&[
        (sender.address, funded(U256::from(100) * ETHER)),
        (STORE, contract(&STORE_CODE, U256::zero(), &[])),
        (
            STORE_THEN_REVERT,
            contract(&STORE_THEN_REVERT_CODE, U256::zero(), &[]),
        ),
    ]);
    let chain_id = chain_id_of(&genesis);
    let transactions = vec![
        sender
            .call(
                chain_id,
                0,
                GWEI,
                TxKind::Call(STORE),
                U256::zero(),
                store_call(0, 1),
            )
            .await,
        sender
            .call(
                chain_id,
                1,
                GWEI,
                TxKind::Call(STORE_THEN_REVERT),
                U256::from(1000),
                store_call(0, 99),
            )
            .await,
        sender
            .call(
                chain_id,
                2,
                GWEI,
                TxKind::Call(STORE),
                U256::zero(),
                store_call(0, 2),
            )
            .await,
    ];
    let certified = certify_block("revert", &genesis, transactions, Vec::new()).await;

    let statuses: Vec<bool> = certified.receipts.iter().map(|r| r.succeeded).collect();
    assert_eq!(statuses, vec![true, false, true]);
    let reverter = account_of(&certified.bal, STORE_THEN_REVERT);
    assert!(reverter.storage_changes.is_empty());
    assert!(reverter.balance_changes.is_empty());
    assert_eq!(reverter.storage_reads, vec![U256::zero()]);
    assert_eq!(
        balance_indices(&certified.bal, sender.address),
        vec![1, 2, 3]
    );
    let nonces: Vec<u32> = account_of(&certified.bal, sender.address)
        .nonce_changes
        .iter()
        .map(|c| c.block_access_index)
        .collect();
    assert_eq!(nonces, vec![1, 2, 3]);
    assert!(
        certified.after(2, sender.address).balance < certified.after(1, sender.address).balance
    );
    assert_eq!(certified.after(2, STORE_THEN_REVERT).balance, U256::zero());
}

/// `CREATE` then a call to the new contract, a `CREATE2` whose init code destroys the
/// child in the same transaction, a persistent `CREATE2` child and a call to it, a
/// `SELFDESTRUCT` of a contract created before the block, which EIP-6780 turns into a
/// plain balance transfer that keeps its code and storage, and a `CREATE2` child that
/// installs its runtime code and is then called, in the same transaction, into a
/// `SELFDESTRUCT` that removes that code.
#[tokio::test]
async fn creations_and_selfdestructs_rebuild_at_every_position() {
    let sender = Key::new(0x41);
    let (old_slot, old_word) = (1, 0x5eed);
    let genesis = genesis_with(&[
        (sender.address, funded(U256::from(100) * ETHER)),
        (FACTORY, contract(&FACTORY_CODE, U256::zero(), &[])),
        (
            OLD_SELFDESTRUCT,
            contract(
                &selfdestruct_code(BENEFICIARY),
                U256::from(777),
                &[(old_slot, old_word)],
            ),
        ),
        (
            FACTORY_THEN_CALL,
            contract(&FACTORY_THEN_CALL_CODE, U256::zero(), &[]),
        ),
    ]);
    let chain_id = chain_id_of(&genesis);
    let created = calculate_create_address(sender.address, 0);
    let doomed_init = selfdestruct_code(BENEFICIARY);
    let doomed = create2_address(FACTORY, 0, &doomed_init);
    let child_init = init_code_for(&STORE_CODE);
    let child = create2_address(FACTORY, 1, &child_init);
    let installed_init = init_code_for(&selfdestruct_code(BENEFICIARY));
    let installed = create2_address(FACTORY_THEN_CALL, 0, &installed_init);
    let none = U256::zero();
    let transactions = vec![
        sender
            .call(
                chain_id,
                0,
                GWEI,
                TxKind::Create,
                none,
                init_code_for(&STORE_CODE),
            )
            .await,
        sender
            .call(
                chain_id,
                1,
                GWEI,
                TxKind::Call(created),
                none,
                store_call(0, 0x42),
            )
            .await,
        sender
            .call(
                chain_id,
                2,
                GWEI,
                TxKind::Call(FACTORY),
                U256::from(1000),
                factory_call(0, &doomed_init),
            )
            .await,
        sender
            .call(
                chain_id,
                3,
                GWEI,
                TxKind::Call(FACTORY),
                none,
                factory_call(1, &child_init),
            )
            .await,
        sender
            .call(
                chain_id,
                4,
                GWEI,
                TxKind::Call(child),
                none,
                store_call(5, 0x55),
            )
            .await,
        sender
            .call(
                chain_id,
                5,
                GWEI,
                TxKind::Call(OLD_SELFDESTRUCT),
                none,
                Bytes::new(),
            )
            .await,
        sender
            .call(
                chain_id,
                6,
                GWEI,
                TxKind::Call(FACTORY_THEN_CALL),
                U256::from(2000),
                factory_call(0, &installed_init),
            )
            .await,
    ];
    let certified = certify_block("creations", &genesis, transactions, Vec::new()).await;
    assert!(certified.receipts.iter().all(|r| r.succeeded));
    let last = certified.last_position() as usize;
    assert_eq!(last, 8);

    let store_hash = keccak(STORE_CODE);
    assert_eq!(certified.after(0, created).code_hash, *EMPTY_KECCAK_HASH);
    assert_eq!(certified.after(1, created).code_hash, store_hash);
    assert_eq!(certified.after(1, created).nonce, 1);
    assert_eq!(
        certified.after(2, created).storage[&U256::zero()],
        0x42.into()
    );

    // The child created and destroyed in one transaction leaves no trace in the state,
    // and the list names it with no nonce, code or balance change.
    let doomed_view = certified.after(3, doomed);
    assert_eq!(
        (
            doomed_view.balance,
            doomed_view.nonce,
            doomed_view.code_hash
        ),
        (U256::zero(), 0, *EMPTY_KECCAK_HASH)
    );
    let doomed_changes = account_of(&certified.bal, doomed);
    assert!(doomed_changes.nonce_changes.is_empty());
    assert!(doomed_changes.code_changes.is_empty());
    assert!(doomed_changes.balance_changes.is_empty());
    assert_eq!(
        certified.after(3, FACTORY).storage[&U256::zero()],
        U256::from_big_endian(doomed.as_bytes())
    );

    assert_eq!(certified.after(4, child).code_hash, store_hash);
    assert_eq!(
        certified.after(5, child).storage[&U256::from(5)],
        0x55.into()
    );
    assert_eq!(certified.after(5, FACTORY).nonce, 3);

    // EIP-6780: a contract from before the transaction keeps its code and storage.
    let old = certified.after(6, OLD_SELFDESTRUCT);
    assert_eq!(old.balance, U256::zero());
    assert_eq!(old.code_hash, keccak(selfdestruct_code(BENEFICIARY)));
    for i in 0..=last {
        assert_eq!(
            certified.after(i, OLD_SELFDESTRUCT).storage[&U256::from(old_slot)],
            U256::from(old_word)
        );
    }
    assert!(
        account_of(&certified.bal, OLD_SELFDESTRUCT)
            .storage_changes
            .is_empty()
    );
    assert_eq!(certified.after(6, BENEFICIARY).balance, U256::from(1777));

    // The child installs its runtime code, which the call then runs: the call succeeds
    // and only that code's SELFDESTRUCT moves the endowment to BENEFICIARY. Created in the
    // same transaction, the child is removed with its code, and the list names it with
    // no nonce, code or balance change.
    let factory = certified.after(7, FACTORY_THEN_CALL);
    assert_eq!(
        factory.storage[&U256::zero()],
        U256::from_big_endian(installed.as_bytes())
    );
    assert_eq!(factory.storage[&U256::one()], U256::one());
    assert_eq!(factory.nonce, 2);
    for i in [6, 7, last] {
        let view = certified.after(i, installed);
        assert_eq!(
            (view.balance, view.nonce, view.code_hash),
            (U256::zero(), 0, *EMPTY_KECCAK_HASH)
        );
    }
    let installed_changes = account_of(&certified.bal, installed);
    assert!(installed_changes.nonce_changes.is_empty());
    assert!(installed_changes.code_changes.is_empty());
    assert!(installed_changes.balance_changes.is_empty());
    assert_eq!(balance_indices(&certified.bal, BENEFICIARY), vec![3, 6, 7]);
    assert_eq!(certified.after(7, BENEFICIARY).balance, U256::from(3777));
}

fn create2_address(deployer: Address, salt: u64, init_code: &[u8]) -> Address {
    let mut preimage = vec![0xff];
    preimage.extend_from_slice(deployer.as_bytes());
    preimage.extend_from_slice(&U256::from(salt).to_big_endian());
    preimage.extend_from_slice(keccak(init_code).as_bytes());
    Address::from_slice(&keccak(preimage).as_bytes()[12..])
}

/// An EIP-7702 delegation that runs in its own transaction, a later call through it, a
/// clearing authorization, and a call after the clearing.
async fn delegation_block() -> (Certified, Key) {
    let sponsor = Key::new(0x51);
    let authority = Key::new(0x52);
    let genesis = genesis_with(&[
        (sponsor.address, funded(U256::from(100) * ETHER)),
        (authority.address, funded(ETHER.into())),
        (STORE, contract(&STORE_CODE, U256::zero(), &[])),
    ]);
    let chain_id = chain_id_of(&genesis);
    let transactions = vec![
        sponsor
            .set_code(
                chain_id,
                0,
                authority.address,
                store_call(1, 0x11),
                authority.authorize(chain_id, STORE, 0),
            )
            .await,
        sponsor
            .call(
                chain_id,
                1,
                GWEI,
                TxKind::Call(authority.address),
                U256::from(5),
                store_call(2, 0x22),
            )
            .await,
        sponsor
            .set_code(
                chain_id,
                2,
                RECIPIENT_1,
                Bytes::new(),
                authority.authorize(chain_id, Address::zero(), 1),
            )
            .await,
        sponsor
            .call(
                chain_id,
                3,
                GWEI,
                TxKind::Call(authority.address),
                U256::from(7),
                store_call(3, 0x33),
            )
            .await,
    ];
    let certified = certify_block("delegation", &genesis, transactions, Vec::new()).await;
    (certified, authority)
}

#[tokio::test]
async fn delegation_set_and_cleared_rebuild_at_every_position() {
    let (certified, authority) = delegation_block().await;
    let address = authority.address;
    assert!(certified.receipts.iter().all(|r| r.succeeded));

    let delegated = keccak(delegation_to(STORE));
    let code_hashes: Vec<H256> = (0..=5)
        .map(|i| certified.after(i, address).code_hash)
        .collect();
    assert_eq!(
        code_hashes,
        vec![
            *EMPTY_KECCAK_HASH,
            delegated,
            delegated,
            *EMPTY_KECCAK_HASH,
            *EMPTY_KECCAK_HASH,
            *EMPTY_KECCAK_HASH
        ]
    );
    let nonces: Vec<u64> = (0..=5).map(|i| certified.after(i, address).nonce).collect();
    assert_eq!(nonces, vec![0, 1, 1, 2, 2, 2]);
    let code_indices: Vec<u32> = account_of(&certified.bal, address)
        .code_changes
        .iter()
        .map(|c| c.block_access_index)
        .collect();
    assert_eq!(code_indices, vec![1, 3]);

    // The delegated code writes the authority's own storage, and stops once cleared.
    let storage = &certified.after(5, address).storage;
    assert_eq!(storage[&U256::from(1)], 0x11.into());
    assert_eq!(storage[&U256::from(2)], 0x22.into());
    assert_eq!(
        storage.get(&U256::from(3)).copied().unwrap_or_default(),
        U256::zero()
    );
    assert_eq!(
        certified.after(4, address).balance,
        U256::from(ETHER + 5 + 7)
    );
}

/// Withdrawals land at position `n + 1`: the list cut at `n` must not hold them, and
/// the list cut at `n + 1` must.
#[tokio::test]
async fn withdrawals_rebuild_only_after_the_transactions() {
    let sender = Key::new(0x61);
    let fresh = H160([0xd1; 20]);
    let zero_amount = H160([0xd2; 20]);
    let genesis = genesis_with(&[(sender.address, funded(U256::from(100) * ETHER))]);
    let chain_id = chain_id_of(&genesis);
    let transactions = vec![
        sender.transfer(chain_id, 0, GWEI, RECIPIENT_1, ETHER).await,
        sender.transfer(chain_id, 1, GWEI, RECIPIENT_2, 2).await,
    ];
    let withdrawal = |index: u64, address, amount| Withdrawal {
        index,
        validator_index: index,
        address,
        amount,
    };
    let withdrawals = vec![
        withdrawal(0, fresh, 5),
        withdrawal(1, RECIPIENT_1, 3),
        withdrawal(2, zero_amount, 0),
    ];
    let certified = certify_block("withdrawals", &genesis, transactions, withdrawals).await;
    let last = certified.last_position();
    assert_eq!(last, 3);
    let bal = &certified.bal;

    let up_to_n = bal.up_to(last - 1);
    let up_to_last = bal.up_to(last);
    assert_eq!(up_to_n.balance_after(fresh, U256::zero()), U256::zero());
    assert_eq!(
        up_to_last.balance_after(fresh, U256::zero()),
        U256::from(5 * GWEI)
    );
    assert_eq!(
        up_to_n.balance_after(RECIPIENT_1, U256::zero()),
        ETHER.into()
    );
    assert_eq!(
        up_to_last.balance_after(RECIPIENT_1, U256::zero()),
        U256::from(ETHER + 3 * GWEI)
    );
    assert_eq!(balance_indices(bal, fresh), vec![last]);
    assert_eq!(balance_indices(bal, RECIPIENT_1), vec![1, last]);
    // A zero withdrawal touches its recipient and changes nothing.
    assert!(account_of(bal, zero_amount).is_empty());
    assert_eq!(certified.after(2, fresh).balance, U256::zero());
    assert_eq!(certified.after(3, fresh).balance, U256::from(5 * GWEI));
}

// ==================== Negative controls ====================

/// The positions from `first` up to, but not including, `next`: the positions where a
/// change at `first` that the list gets wrong shows. With no later change, it shows up
/// to the end of the block.
fn window(certified: &Certified, first: u32, next: Option<u32>) -> Vec<Position> {
    let mut positions: Vec<Position> = (first..next.unwrap_or(certified.last_position() + 1))
        .map(Position::After)
        .collect();
    if next.is_none() {
        positions.push(Position::Block);
    }
    positions
}

fn at(positions: Vec<Position>, address: Address, field: Field) -> Vec<(Position, Address, Field)> {
    positions.into_iter().map(|p| (p, address, field)).collect()
}

/// Edits the entry of `address` in a copy of `bal`.
fn edited(
    bal: &BlockAccessList,
    address: Address,
    edit: impl FnOnce(&mut AccountChanges),
) -> BlockAccessList {
    let mut accounts = bal.accounts().to_vec();
    let account = accounts
        .iter_mut()
        .find(|account| account.address == address)
        .expect("address is in the list");
    edit(account);
    let list = BlockAccessList::from_accounts(accounts);
    list.validate_ordering()
        .expect("the edited list stays canonical, so only its content lies");
    list
}

/// A lying list fails twice: against the honest header, on its hash, and against a
/// header that commits to it, exactly at the expected fields.
fn assert_caught(
    certified: &Certified,
    lying: &BlockAccessList,
    expected: Vec<(Position, Address, Field)>,
) {
    let against_header = certified
        .certify_list(lying)
        .expect_err("the header commits to another list");
    assert!(against_header.hash.is_some(), "the hash check must fail");

    let committed = certified
        .certify_committed(lying)
        .expect_err("the state must expose the lying list");
    assert_eq!(committed.hash, None);
    assert_eq!(committed.located(), expected);
}

#[tokio::test]
async fn certificate_catches_wrong_balance_and_nonce_values() {
    let (certified, alice, _) = transfers_block().await;

    // RECIPIENT_1 changes at 1 and 4: a wrong value at 1 shows at 1, 2 and 3.
    let lying = edited(&certified.bal, RECIPIENT_1, |account| {
        account.balance_changes[0].post_balance += U256::one();
    });
    assert_caught(
        &certified,
        &lying,
        at(window(&certified, 1, Some(4)), RECIPIENT_1, Field::Balance),
    );

    // Alice's nonce changes at 1, 2, 3 and 4: a wrong value at 2 shows at 2 only.
    let lying = edited(&certified.bal, alice.address, |account| {
        account.nonce_changes[1].post_nonce += 1;
    });
    assert_caught(
        &certified,
        &lying,
        at(window(&certified, 2, Some(3)), alice.address, Field::Nonce),
    );
}

#[tokio::test]
async fn certificate_catches_shifted_indices_and_late_entries() {
    let (certified, _, _) = transfers_block().await;
    let last = certified.last_position();

    // RECIPIENT_3's only change, at 3, moved one position early, to 2.
    let lying = edited(&certified.bal, RECIPIENT_3, |account| {
        account.balance_changes[0].block_access_index = 2;
    });
    assert_caught(
        &certified,
        &lying,
        at(vec![Position::After(2)], RECIPIENT_3, Field::Balance),
    );

    // The same change moved one position late, to 4.
    let lying = edited(&certified.bal, RECIPIENT_3, |account| {
        account.balance_changes[0].block_access_index = 4;
    });
    assert_caught(
        &certified,
        &lying,
        at(vec![Position::After(3)], RECIPIENT_3, Field::Balance),
    );

    // A change past the last position escapes every cut, but not the whole list.
    let lying = edited(&certified.bal, COINBASE, |account| {
        account
            .balance_changes
            .push(BalanceChange::new(last + 1, U256::from(1)));
    });
    assert_caught(
        &certified,
        &lying,
        at(vec![Position::Block], COINBASE, Field::Balance),
    );
}

#[tokio::test]
async fn certificate_catches_an_omitted_account() {
    let (certified, _, _) = transfers_block().await;
    // RECIPIENT_2 receives at 2 and 5; a list without it rebuilds its balance from 2 on.
    let accounts = certified
        .bal
        .accounts()
        .iter()
        .filter(|account| account.address != RECIPIENT_2)
        .cloned()
        .collect();
    let lying = BlockAccessList::from_accounts(accounts);
    assert_caught(
        &certified,
        &lying,
        at(window(&certified, 2, None), RECIPIENT_2, Field::Balance),
    );
}

/// A write that the list makes up, to a slot or an account that the execution never
/// touched, fails like any other wrong change: the checked universe takes in every
/// account and slot that the certified list names.
#[tokio::test]
async fn certificate_catches_fabricated_writes_to_untouched_slots_and_accounts() {
    let (certified, _, _) = transfers_block().await;

    // RECIPIENT_1 has no storage. A write of 1 to one of its slots at 1 shows from 1 on.
    let slot = U256::from(0x5107);
    let lying = edited(&certified.bal, RECIPIENT_1, |account| {
        account.storage_changes.push(SlotChange::with_changes(
            slot,
            vec![StorageChange::new(1, U256::one())],
        ));
    });
    assert_caught(
        &certified,
        &lying,
        at(
            window(&certified, 1, None),
            RECIPIENT_1,
            Field::Storage(slot),
        ),
    );

    // An account that no execution loads, credited at 1.
    let untouched = H160([0xee; 20]);
    let mut accounts = certified.bal.accounts().to_vec();
    accounts.push(
        AccountChanges::new(untouched)
            .with_balance_changes(vec![BalanceChange::new(1, U256::one())]),
    );
    accounts.sort_by_key(|account| account.address);
    let lying = BlockAccessList::from_accounts(accounts);
    lying
        .validate_ordering()
        .expect("the extended list stays canonical");
    assert_caught(
        &certified,
        &lying,
        at(window(&certified, 1, None), untouched, Field::Balance),
    );
}

/// The universe takes the caches of every snapshot, so it keeps a slot that only an
/// earlier snapshot holds: here the slots that the system calls write at position 0,
/// dropped from the caches of every later snapshot.
#[tokio::test]
async fn universe_keeps_slots_that_only_an_earlier_snapshot_holds() {
    let (mut certified, _, _) = transfers_block().await;
    let written_at_zero: Vec<(Address, U256)> = certified
        .bal
        .accounts()
        .iter()
        .flat_map(|account| {
            account
                .storage_changes
                .iter()
                .filter(|slot| slot.slot_changes.iter().any(|c| c.block_access_index == 0))
                .map(move |slot| (account.address, slot.slot))
        })
        .collect();
    assert!(!written_at_zero.is_empty());
    let snapshots = &mut certified.snapshots;
    for db in snapshots
        .after
        .iter_mut()
        .skip(1)
        .chain([&mut snapshots.post])
    {
        for (address, _) in &written_at_zero {
            db.current_accounts_state.remove(address);
            db.initial_accounts_state.remove(address);
        }
    }
    let universe = universe_of(&genesis_with(&[]), &certified.snapshots);
    for (address, slot) in written_at_zero {
        assert!(
            universe
                .get(&address)
                .is_some_and(|slots| slots.contains(&slot)),
            "{address:#x} slot {slot} must stay in the universe"
        );
    }
}

#[tokio::test]
async fn certificate_catches_wrong_storage_and_shifted_storage() {
    let sender = Key::new(0x71);
    let genesis = genesis_with(&[
        (sender.address, funded(U256::from(100) * ETHER)),
        (STORE, contract(&STORE_CODE, U256::zero(), &[])),
    ]);
    let chain_id = chain_id_of(&genesis);
    let mut transactions = Vec::new();
    for (nonce, value) in [1, 2, 0].into_iter().enumerate() {
        transactions.push(
            sender
                .call(
                    chain_id,
                    nonce as u64,
                    GWEI,
                    TxKind::Call(STORE),
                    U256::zero(),
                    store_call(0, value),
                )
                .await,
        );
    }
    let certified = certify_block("storage-controls", &genesis, transactions, Vec::new()).await;
    let slot = Field::Storage(U256::zero());

    // Slot 0 changes at 1, 2 and 3: a wrong value at 2 shows at 2 only.
    let lying = edited(&certified.bal, STORE, |account| {
        account.storage_changes[0].slot_changes[1].post_value = 3.into();
    });
    assert_caught(
        &certified,
        &lying,
        at(vec![Position::After(2)], STORE, slot),
    );

    // The reset to zero, at 3, moved one position late, to 4.
    let lying = edited(&certified.bal, STORE, |account| {
        account.storage_changes[0].slot_changes[2].block_access_index = 4;
    });
    assert_caught(
        &certified,
        &lying,
        at(vec![Position::After(3)], STORE, slot),
    );
}

#[tokio::test]
async fn certificate_catches_a_wrong_code_change() {
    let (certified, authority) = delegation_block().await;
    // The delegation set at 1 and cleared at 3, pointing elsewhere.
    let lying = edited(&certified.bal, authority.address, |account| {
        account.code_changes[0] = CodeChange::new(1, delegation_to(FACTORY));
    });
    assert_caught(
        &certified,
        &lying,
        at(
            window(&certified, 1, Some(3)),
            authority.address,
            Field::CodeHash,
        ),
    );
}
