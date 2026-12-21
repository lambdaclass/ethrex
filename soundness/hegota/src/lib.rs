//! Harness for the Hegotá execution-layer invariants of `soundness/invariants.toml`.
//!
//! Each invariant is one `#[test]` in `tests/`, run on the production LEVM with the
//! dispatcher the build selects: the tail-call dispatcher by default, the portable
//! one with `--no-default-features`. The harness builds frame transactions, signs
//! their proof frames with real secp256k1 and leanSPHINCS keys, runs them on an
//! in-memory state at Hegota, and reads back the state, the receipts and the block
//! access list. It holds no protocol logic of its own: what a test expects is
//! written out in the test, from the EIPs.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        Account, AccountState, ChainConfig, Code, CodeMetadata, Fork, Frame, FrameMode,
        FrameTransaction, Transaction, block_access_list::BlockAccessList,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    EVMConfig, Environment,
    db::{Database, gen_db::GeneralizedDatabase},
    errors::{DatabaseError, ExecutionReport, VMError},
    opcode_tracer::{LevmOpcodeTracer, OpcodeTracerConfig},
    tracing::LevmCallTracer,
    vm::{VM, VMType, VmScratch},
};
use rustc_hash::FxHashMap;
use std::sync::Arc;

pub use ethrex_common::types::{
    DEFAULT_ACCOUNT, FRAME_TX_LEANSPHINCS_VERIFIER, FRAME_TX_SECP256K1_VERIFIER, KEY_SLOT,
    SET_DELEGATE_SELECTOR, SET_KEY_SELECTOR, VOUCH_SELECTOR,
};

/// Chain id of every harness transaction.
pub const CHAIN_ID: u64 = 1;
/// Base fee of every harness block.
pub const BASE_FEE: u64 = 1;
/// A balance no harness transaction can exhaust.
pub const RICH: u64 = 1_000_000_000_000_000_000;
/// EIP-8037 cost per state byte at Hegota.
pub const CPSB: u64 = 1_530;
/// The warm and cold account access costs at Hegota (EIP-8038).
pub const WARM: u64 = 100;
pub const COLD_ACCOUNT: u64 = 3_000;
/// The cold storage access cost at Hegota (EIP-8038).
pub const COLD_SLOT: u64 = 2_100;
/// The execution cost an `SSTORE` adds to its access on the first change of a slot
/// in a transaction (EIP-8038).
pub const STORAGE_WRITE: u64 = 10_000;
/// The state gas of a slot set from zero to non-zero (EIP-8037: 64 bytes).
pub const SLOT_STATE_GAS: u64 = 64 * CPSB;
/// The state gas of the 23 bytes of a delegation indicator (EIP-8037).
pub const INDICATOR_STATE_GAS: u64 = 23 * CPSB;
/// `SETSELFDELEGATE_WRITE_GAS` (EIP-7851).
pub const SETSELFDELEGATE_WRITE_GAS: u64 = 9_000;

/// Which dispatcher this build runs LEVM with.
pub fn dispatcher() -> &'static str {
    if cfg!(feature = "tco") {
        "tail-call"
    } else {
        "portable"
    }
}

/// A backing store with nothing in it: every account a test touches is seeded.
/// Reading an account of `missing` fails, as reading an account fails when a
/// block's execution witness omits it.
struct EmptyStore {
    missing: Vec<Address>,
}

impl EmptyStore {
    fn read(&self, address: Address) -> Result<(), DatabaseError> {
        if self.missing.contains(&address) {
            return Err(DatabaseError::Custom(format!(
                "{address:#x} is not in the state"
            )));
        }
        Ok(())
    }
}

impl Database for EmptyStore {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.read(address)?;
        Ok(AccountState::default())
    }
    fn get_storage_value(&self, address: Address, _: H256) -> Result<U256, DatabaseError> {
        self.read(address)?;
        Ok(U256::zero())
    }
    fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig::default())
    }
    fn get_account_code(&self, _: H256) -> Result<Code, DatabaseError> {
        Ok(Code::default())
    }
    fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
        Ok(CodeMetadata { length: 0 })
    }
}

/// An account to seed: balance, nonce, code and storage.
#[derive(Debug, Clone, Default)]
pub struct Seed {
    pub balance: U256,
    pub nonce: u64,
    pub code: Bytes,
    pub storage: Vec<(H256, U256)>,
}

impl Seed {
    /// A funded account with `code`.
    pub fn with_code(code: impl Into<Bytes>) -> Self {
        Seed {
            balance: U256::from(RICH),
            code: code.into(),
            ..Seed::default()
        }
    }

    /// A funded account without code.
    pub fn funded() -> Self {
        Seed::with_code(Bytes::new())
    }

    pub fn nonce(mut self, nonce: u64) -> Self {
        self.nonce = nonce;
        self
    }

    pub fn balance(mut self, balance: U256) -> Self {
        self.balance = balance;
        self
    }

    pub fn slot(mut self, key: H256, value: U256) -> Self {
        self.storage.push((key, value));
        self
    }
}

/// A state holding `accounts`, with block access list recording on.
pub fn state(accounts: &[(Address, Seed)]) -> GeneralizedDatabase {
    state_missing(accounts, &[])
}

/// A state holding `accounts` in which reading any account of `missing` fails,
/// with block access list recording on.
pub fn state_missing(accounts: &[(Address, Seed)], missing: &[Address]) -> GeneralizedDatabase {
    let mut cache: FxHashMap<Address, Account> = FxHashMap::default();
    for (address, seed) in accounts {
        cache.insert(
            *address,
            Account::new(
                seed.balance,
                Code::from_bytecode(seed.code.clone(), &NativeCrypto),
                seed.nonce,
                seed.storage.iter().copied().collect(),
            ),
        );
    }
    let store = EmptyStore {
        missing: missing.to_vec(),
    };
    let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(store), cache);
    db.enable_bal_recording();
    db
}

/// The Hegota environment a frame transaction runs in.
pub fn environment(tx: &FrameTransaction) -> Environment {
    Environment {
        origin: tx.sender,
        gas_limit: tx.max_gas(),
        block_gas_limit: 60_000_000,
        config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
        chain_id: U256::from(CHAIN_ID),
        base_fee_per_gas: U256::from(BASE_FEE),
        gas_price: tx
            .fee_budget(U256::from(BASE_FEE), U256::zero())
            .map_or(U256::from(BASE_FEE), |budget| budget.gas_price),
        tx_nonce: tx.nonce,
        ..Default::default()
    }
}

/// How a transaction is dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// The dispatcher the node runs: tail-call or portable, as built.
    Runtime,
    /// The canonical table-driven loop, which an active opcode tracer forces.
    Traced,
}

/// Run `tx` on `db` at Hegota.
pub fn run(
    db: &mut GeneralizedDatabase,
    tx: &FrameTransaction,
) -> Result<ExecutionReport, VMError> {
    run_with(db, tx, Dispatch::Runtime)
}

/// Run `tx` on `db` at Hegota with the given dispatch.
pub fn run_with(
    db: &mut GeneralizedDatabase,
    tx: &FrameTransaction,
    dispatch: Dispatch,
) -> Result<ExecutionReport, VMError> {
    let transaction = Transaction::FrameTransaction(tx.clone());
    let mut vm = VM::new(
        environment(tx),
        db,
        &transaction,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )?;
    if dispatch == Dispatch::Traced {
        vm.opcode_tracer = LevmOpcodeTracer::new(OpcodeTracerConfig {
            disable_stack: true,
            enable_memory: false,
            disable_storage: true,
            enable_return_data: false,
            limit: 1,
        });
    }
    vm.execute()
}

/// The frame transaction of `sender` with `frames`, nonce 0 and a fee budget far
/// above what the harness base fee requires.
pub fn frame_tx(sender: Address, frames: Vec<Frame>) -> FrameTransaction {
    FrameTransaction {
        chain_id: CHAIN_ID,
        nonce_keys: vec![],
        nonce: 0,
        sender,
        frames,
        max_fee: U256::from(RICH),
        max_priority_fee_per_gas: U256::one(),
        blob_versioned_hashes: Vec::new(),
        inner_hash: Default::default(),
        cached_canonical: Default::default(),
    }
}

/// A frame of `mode` at `target` (the sender when `None`) with the given flags,
/// data, execution and state budgets.
pub fn frame(
    mode: FrameMode,
    flags: u8,
    target: Option<Address>,
    data: impl Into<Bytes>,
    gas: u64,
    state_gas: u64,
) -> Frame {
    Frame {
        mode: u8::from(mode),
        flags,
        target,
        gas_limit: gas,
        state_gas_limit: state_gas,
        value: U256::zero(),
        data: data.into(),
    }
}

/// A `VERIFY` frame at `target` allowing `scope`, with no data.
pub fn verify(target: Option<Address>, scope: u8) -> Frame {
    frame(
        FrameMode::Verify,
        scope,
        target,
        Bytes::new(),
        200_000,
        1_000_000,
    )
}

/// A `SENDER` frame at `target` with `data`.
pub fn sender_frame(target: Option<Address>, data: impl Into<Bytes>) -> Frame {
    frame(FrameMode::Sender, 0, target, data, 500_000, 2_000_000)
}

/// A `DEFAULT` frame at `target` with `data`.
pub fn default_frame(target: Option<Address>, data: impl Into<Bytes>) -> Frame {
    frame(FrameMode::Default, 0, target, data, 500_000, 2_000_000)
}

/// An encoded claim, `len(key) || len(msg) || key || msg`.
pub fn claim(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut claim = Vec::with_capacity(2 + key.len() + msg.len());
    claim.push(u8::try_from(key.len()).expect("a key of at most 255 bytes"));
    claim.push(u8::try_from(msg.len()).expect("a message of at most 255 bytes"));
    claim.extend_from_slice(key);
    claim.extend_from_slice(msg);
    claim
}

/// A proof frame at `verifier` with `claim` and `proof` and the given budget.
pub fn proof_frame(verifier: Address, claim: &[u8], proof: &[u8], gas: u64) -> Frame {
    let mut data = claim.to_vec();
    data.extend_from_slice(proof);
    frame(FrameMode::Proof, 0, Some(verifier), data, gas, 0)
}

/// A secp256k1 key and the address it controls.
pub fn secp_key(seed: u8) -> (secp256k1::SecretKey, Address) {
    let secret = secp256k1::SecretKey::from_slice(&[seed; 32]).expect("a valid secret key");
    let public = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret)
        .serialize_uncompressed();
    let hash = ethrex_crypto::keccak::keccak_hash(public.get(1..).expect("65 bytes"));
    (
        secret,
        Address::from_slice(hash.get(12..).expect("32 bytes")),
    )
}

/// A `SECP256K1_VERIFIER` proof frame claiming `signer`'s signature over the
/// 32-byte signature hash, with a placeholder proof for [`sign`] to fill in.
pub fn secp_proof(signer: Address) -> Frame {
    proof_frame(
        FRAME_TX_SECP256K1_VERIFIER,
        &claim(H256::from(signer).as_bytes(), &[0u8; 32]),
        &[0u8; 65],
        3_100,
    )
}

/// A leanSPHINCS key: its secret seed and its 40-byte public key.
pub fn lean_key(seed: u8) -> ([u8; 32], [u8; 40]) {
    let secret = [seed; 32];
    (secret, lean_sphincs::key_gen(&secret).to_bytes())
}

/// A `LEANSPHINCS_VERIFIER` proof frame claiming `pk`'s signature over the
/// 40-byte signature hash, with a placeholder proof for [`sign`] to fill in.
pub fn lean_proof(pk: &[u8; 40]) -> Frame {
    proof_frame(
        FRAME_TX_LEANSPHINCS_VERIFIER,
        &claim(pk, &[0u8; 40]),
        &[0u8; 6772],
        23_600,
    )
}

/// The keys that sign a transaction's proof frames.
#[derive(Default)]
pub struct Signers {
    pub secp: Vec<secp256k1::SecretKey>,
    pub lean: Vec<[u8; 32]>,
}

/// Fill in the proof of every protocol-verifier proof frame of `tx` whose claim
/// names one of `signers`' keys, signing the message the claim resolves to.
pub fn sign(tx: &mut FrameTransaction, signers: &Signers) {
    let sig_hash = tx.compute_sig_hash_40().expect("well-formed claims");
    for frame in tx.frames.iter_mut().filter(|frame| frame.is_proof()) {
        let parts = frame.proof_parts().expect("a well-formed claim");
        let resolved = parts.resolve(&sig_hash);
        let msg = resolved
            .get(2 + parts.key.len()..)
            .expect("the claim's message")
            .to_vec();
        let claim = parts.claim.to_vec();
        let key = parts.key.to_vec();
        let proof = if frame.target == Some(FRAME_TX_SECP256K1_VERIFIER) {
            let Some(secret) = signers.secp.iter().find(|secret| {
                let public = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, secret)
                    .serialize_uncompressed();
                let hash = ethrex_crypto::keccak::keccak_hash(public.get(1..).expect("65"));
                key.get(12..) == hash.get(12..)
            }) else {
                continue;
            };
            let digest: [u8; 32] = msg.as_slice().try_into().expect("a 32-byte message");
            let (recovery_id, compact) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&secp256k1::Message::from_digest(digest), secret)
                .serialize_compact();
            let mut proof = vec![u8::try_from(i32::from(recovery_id)).expect("0 or 1")];
            proof.extend_from_slice(&compact);
            proof
        } else if frame.target == Some(FRAME_TX_LEANSPHINCS_VERIFIER) {
            let Some(secret) = signers
                .lean
                .iter()
                .find(|secret| lean_sphincs::key_gen(secret).to_bytes().as_slice() == key)
            else {
                continue;
            };
            let message: [u8; 40] = msg.as_slice().try_into().expect("a 40-byte message");
            lean_sphincs::sign(secret, &message).to_bytes().to_vec()
        } else {
            continue;
        };
        let mut data = claim;
        data.extend_from_slice(&proof);
        frame.data = Bytes::from(data);
    }
    tx.inner_hash = Default::default();
    tx.cached_canonical = Default::default();
}

/// Code writing `bytes` to memory from offset 0, one 32-byte word at a time.
pub fn mstore_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut code = Vec::new();
    for (index, chunk) in bytes.chunks(32).enumerate() {
        let mut word = [0u8; 32];
        word.get_mut(..chunk.len())
            .expect("a chunk of at most 32 bytes")
            .copy_from_slice(chunk);
        code.push(0x7F);
        code.extend_from_slice(&word);
        code.push(0x61);
        code.extend_from_slice(
            &u16::try_from(index * 32)
                .expect("a small offset")
                .to_be_bytes(),
        );
        code.push(0x52);
    }
    code
}

/// `PUSH32 word`.
pub fn push32(word: U256) -> Vec<u8> {
    let mut code = vec![0x7F];
    code.extend_from_slice(&word.to_big_endian());
    code
}

/// Code that stores the result of `HASCLAIM(verifier, offset, length)` in slot 0
/// and the gas left right after it in slot 1, then stops. `prelude` runs first.
pub fn hasclaim_probe(prelude: &[u8], verifier: U256, offset: U256, length: U256) -> Bytes {
    let mut code = prelude.to_vec();
    code.extend_from_slice(&push32(length));
    code.extend_from_slice(&push32(offset));
    code.extend_from_slice(&push32(verifier));
    code.extend_from_slice(&[
        0xB4, // HASCLAIM
        0x5A, // GAS
        0x60, 0x01, 0x55, // SSTORE(1, gas)
        0x60, 0x00, 0x55, // SSTORE(0, result)
        0x00, // STOP
    ]);
    Bytes::from(code)
}

/// An account of `db` after execution.
pub fn account(
    db: &GeneralizedDatabase,
    address: Address,
) -> Option<&ethrex_levm::account::LevmAccount> {
    db.current_accounts_state.get(&address)
}

/// The nonce of `address`, zero for an account that does not exist.
pub fn nonce(db: &GeneralizedDatabase, address: Address) -> u64 {
    account(db, address).map_or(0, |account| account.info.nonce)
}

/// The balance of `address`.
pub fn balance(db: &GeneralizedDatabase, address: Address) -> U256 {
    account(db, address).map_or(U256::zero(), |account| account.info.balance)
}

/// The code of `address`, empty for an account without code.
pub fn code(db: &GeneralizedDatabase, address: Address) -> Bytes {
    let Some(account) = account(db, address) else {
        return Bytes::new();
    };
    db.codes
        .get(&account.info.code_hash)
        .map_or_else(Bytes::new, |code| Bytes::copy_from_slice(code.code()))
}

/// Slot `key` of `address`.
pub fn slot(db: &GeneralizedDatabase, address: Address, key: H256) -> U256 {
    account(db, address)
        .and_then(|account| account.storage.get(&key).copied())
        .unwrap_or_default()
}

/// The block access list recorded so far.
pub fn bal(db: &mut GeneralizedDatabase) -> BlockAccessList {
    db.take_bal().expect("block access list recording is on")
}

/// Whether the block access list lists `address`.
pub fn bal_lists(bal: &BlockAccessList, address: Address) -> bool {
    bal.accounts()
        .iter()
        .any(|changes| changes.address == address)
}

/// `0xef0100 || delegate`: an EIP-7702 delegation indicator.
pub fn eip7702_indicator(delegate: Address) -> Bytes {
    Bytes::from([&[0xef, 0x01, 0x00][..], delegate.as_bytes()].concat())
}

/// `0xef0101 || delegate`: an EIP-7851 ECDSA-disabled delegation indicator.
pub fn ecdsa_disabled_indicator(delegate: Address) -> Bytes {
    Bytes::from([&[0xef, 0x01, 0x01][..], delegate.as_bytes()].concat())
}

/// The storage slot `KEY_SLOT + index`.
pub fn key_slot(index: u64) -> H256 {
    ethrex_common::types::key_slot(index)
}

/// Code approving `scope` unconditionally: `APPROVE(0, 0, scope)`.
pub fn approve_code(scope: u8) -> Bytes {
    Bytes::from(vec![0x60, scope, 0x60, 0x00, 0x60, 0x00, 0xAA])
}

/// Whether `result` is the transaction being invalid, of any kind.
pub fn is_invalid(result: &Result<ExecutionReport, VMError>) -> bool {
    matches!(result, Err(VMError::TxValidation(_)))
}

/// Frame `index`'s receipt: `(status, gas_used.execution, gas_used.state)`.
pub fn receipt(report: &ExecutionReport, index: usize) -> (u8, u64, u64) {
    let results = report
        .frame_results
        .as_ref()
        .expect("a frame transaction reports its frames");
    let result = results.get(index).expect("a receipt per frame");
    (result.0, result.1, result.2)
}

/// Run the plain EIP-1559 transaction `to`/`data` from `origin` at Hegota, through
/// `VM::execute`, or through `VM::execute_fresh` when `fresh` is set: the path
/// block execution takes for an ordinary transaction.
pub fn run_plain(
    db: &mut GeneralizedDatabase,
    origin: Address,
    to: ethrex_common::types::TxKind,
    data: impl Into<Bytes>,
    fresh: bool,
) -> Result<ExecutionReport, VMError> {
    run_plain_at(db, Fork::Hegota, origin, to, data, fresh)
}

/// [`run_plain`] at `fork`.
pub fn run_plain_at(
    db: &mut GeneralizedDatabase,
    fork: Fork,
    origin: Address,
    to: ethrex_common::types::TxKind,
    data: impl Into<Bytes>,
    fresh: bool,
) -> Result<ExecutionReport, VMError> {
    let (transaction, environment) = plain_transaction(db, fork, origin, to, data);
    let mut vm = VM::new(
        environment,
        db,
        &transaction,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )?;
    if fresh {
        vm.execute_fresh()
    } else {
        vm.execute()
    }
}

/// [`run_plain`] through `scratch`, the per-block pool block execution draws each
/// transaction's VM buffers, its substate included, from and returns them to when
/// the transaction ends.
pub fn run_plain_pooled(
    db: &mut GeneralizedDatabase,
    scratch: &mut VmScratch,
    origin: Address,
    to: ethrex_common::types::TxKind,
    data: impl Into<Bytes>,
    fresh: bool,
) -> Result<ExecutionReport, VMError> {
    let (transaction, environment) = plain_transaction(db, Fork::Hegota, origin, to, data);
    let mut vm = VM::new_with_scratch(
        environment,
        db,
        &transaction,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
        scratch,
    )?;
    let result = if fresh {
        vm.execute_fresh()
    } else {
        vm.execute()
    };
    vm.reclaim_into_scratch(scratch);
    result
}

/// [`run`] through `scratch`, as [`run_plain_pooled`] runs a plain transaction.
pub fn run_pooled(
    db: &mut GeneralizedDatabase,
    scratch: &mut VmScratch,
    tx: &FrameTransaction,
) -> Result<ExecutionReport, VMError> {
    let transaction = Transaction::FrameTransaction(tx.clone());
    let mut vm = VM::new_with_scratch(
        environment(tx),
        db,
        &transaction,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
        scratch,
    )?;
    let result = vm.execute();
    vm.reclaim_into_scratch(scratch);
    result
}

/// The plain EIP-1559 transaction `to`/`data` from `origin`, at its current nonce,
/// and the `fork` environment it runs in.
pub fn plain_transaction(
    db: &GeneralizedDatabase,
    fork: Fork,
    origin: Address,
    to: ethrex_common::types::TxKind,
    data: impl Into<Bytes>,
) -> (Transaction, Environment) {
    let nonce = nonce(db, origin);
    let transaction = Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
        chain_id: CHAIN_ID,
        nonce,
        max_priority_fee_per_gas: 1,
        max_fee_per_gas: 10,
        gas_limit: 10_000_000,
        to,
        data: data.into(),
        ..Default::default()
    });
    let environment = Environment {
        origin,
        gas_limit: 10_000_000,
        block_gas_limit: 60_000_000,
        config: EVMConfig::new(fork, EVMConfig::canonical_values(fork)),
        chain_id: U256::from(CHAIN_ID),
        base_fee_per_gas: U256::from(BASE_FEE),
        gas_price: U256::from(2),
        tx_nonce: nonce,
        tx_max_fee_per_gas: Some(U256::from(10)),
        tx_max_priority_fee_per_gas: Some(U256::one()),
        ..Default::default()
    };
    (transaction, environment)
}

/// The address `CREATE2` gives `initcode` deployed by `deployer` with `salt`.
pub fn create2_address(deployer: Address, salt: U256, initcode: &[u8]) -> Address {
    ethrex_levm::utils::calculate_create2_address(deployer, initcode, salt).expect("a 32-byte hash")
}

/// The address `CREATE` gives the `nonce`-th creation of `deployer`.
pub fn create_address(deployer: Address, nonce: u64) -> Address {
    ethrex_common::evm::calculate_create_address(deployer, nonce)
}

/// Initcode returning `runtime` as the created account's code.
pub fn initcode_returning(runtime: &[u8]) -> Vec<u8> {
    let length = u8::try_from(runtime.len()).expect("a short runtime");
    // PUSH1 len; DUP1; PUSH1 11; PUSH0; CODECOPY; PUSH0; RETURN; runtime
    let mut code = vec![0x60, length, 0x80, 0x60, 11, 0x5F, 0x39, 0x5F, 0xF3];
    code.extend_from_slice(&[0x00, 0x00]);
    code.extend_from_slice(runtime);
    code
}

/// A factory: `CREATE2(0, calldata, salt 0)` of the initcode it receives as
/// calldata, then `STOP`.
pub fn create2_factory_code() -> Bytes {
    Bytes::from(vec![
        0x36, 0x5F, 0x5F, 0x37, // CALLDATACOPY(0, 0, CALLDATASIZE)
        0x5F, 0x36, 0x5F, 0x5F, 0xF5, // CREATE2(0, 0, CALLDATASIZE, 0)
        0x00,
    ])
}

/// Code executing `SETSELFDELEGATE(delegate)`.
pub fn setselfdelegate_code(delegate: Address) -> Vec<u8> {
    let mut code = vec![0x73];
    code.extend_from_slice(delegate.as_bytes());
    code.push(0xA7);
    code
}

/// Code calling `target` with no data through `opcode` (`CALL`, `CALLCODE`,
/// `DELEGATECALL` or `STATICCALL`), forwarding all gas, popping the result.
pub fn call_code(opcode: u8, target: Address) -> Vec<u8> {
    let mut code = vec![0x5F, 0x5F, 0x5F, 0x5F];
    if matches!(opcode, 0xF1 | 0xF2) {
        code.push(0x5F); // value
    }
    code.push(0x73);
    code.extend_from_slice(target.as_bytes());
    code.extend_from_slice(&[0x5A, opcode, 0x50]);
    code
}

/// What the public mempool's simulation of a validation prefix observed.
pub struct PrefixSimulation {
    pub result: Result<ethrex_levm::vm::PrefixSimResult, VMError>,
    /// The first trace violation, if any.
    pub violation: Option<ethrex_levm::validation_observer::FrameSimViolation>,
    /// The key slots of keyed accounts other than the sender the default code read.
    pub key_slots: Vec<(Address, H256)>,
    /// The addresses `ecrecover` recovered, other than the sender.
    pub recovered: Vec<Address>,
}

/// Simulate the validation prefix of `tx` as the public mempool does, under an
/// active validation observer.
pub fn simulate_prefix(db: &mut GeneralizedDatabase, tx: &FrameTransaction) -> PrefixSimulation {
    let prefix = tx
        .validation_prefix()
        .expect("a recognized validation prefix");
    let transaction = Transaction::FrameTransaction(tx.clone());
    let mut vm = VM::new(
        environment(tx),
        db,
        &transaction,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("a frame transaction VM");
    let result = vm.run_frame_validation_prefix(&prefix.frame_indices, prefix.deploy_index, None);
    PrefixSimulation {
        result,
        violation: vm.validation_observer.violation.clone(),
        key_slots: vm.validation_observer.key_slots.clone(),
        recovered: vm
            .validation_observer
            .recovered_signers
            .iter()
            .map(|signer| signer.address)
            .collect(),
    }
}

/// The public mempool: its limit on pending frame transactions per recovered
/// address (EIP-8151), and its two hashes of a frame transaction (EIP-8141
/// §Networking): the pool and the duplicate check of acceptance use the
/// transaction hash, and peers the payload hash.
#[cfg(feature = "mempool")]
pub mod mempool {
    use super::{
        Address, Bytes, CHAIN_ID, H256, NativeCrypto, RICH, Transaction, U256, frame_tx, verify,
    };
    use ethrex_blockchain::mempool::{FramePaymasterReservation, PayerKind};
    pub use ethrex_blockchain::{
        Blockchain,
        error::MempoolError,
        mempool::{Mempool, SignerDependency, StorageDependency},
    };
    use ethrex_common::types::{ChainConfig, Genesis, GenesisAccount, MempoolTransaction};
    use ethrex_storage::{EngineType, Store};
    use std::collections::BTreeMap;

    /// Runs `future` to completion on a runtime of its own, as a node runs
    /// admission.
    pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(future)
    }

    /// A blockchain on an in-memory store whose genesis activates Hegota at
    /// time 0 and holds `accounts` with their code, each with a balance no
    /// harness transaction can exhaust, for admission through the public
    /// mempool.
    pub async fn hegota_blockchain(accounts: &[(Address, Bytes)]) -> Blockchain {
        blockchain_with_hegota_at(accounts, 0).await
    }

    /// [`hegota_blockchain`] with Hegota scheduled after genesis, so its head is
    /// before the fork.
    pub async fn pre_hegota_blockchain(accounts: &[(Address, Bytes)]) -> Blockchain {
        blockchain_with_hegota_at(accounts, u64::MAX).await
    }

    async fn blockchain_with_hegota_at(
        accounts: &[(Address, Bytes)],
        hegota_time: u64,
    ) -> Blockchain {
        let genesis = Genesis {
            config: ChainConfig {
                chain_id: CHAIN_ID,
                shanghai_time: Some(0),
                hegota_time: Some(hegota_time),
                ..Default::default()
            },
            gas_limit: 100_000_000,
            alloc: accounts
                .iter()
                .map(|(address, code)| {
                    let account = GenesisAccount {
                        code: code.clone(),
                        storage: BTreeMap::new(),
                        balance: U256::from(RICH) * U256::from(1_000u64),
                        nonce: 0,
                    };
                    (*address, account)
                })
                .collect(),
            ..Default::default()
        };
        let mut store =
            Store::new("soundness-hegota", EngineType::InMemory).expect("an in-memory store");
        store
            .add_initial_state(genesis)
            .await
            .expect("the genesis state");
        Blockchain::default_with_store(store)
    }

    /// Pools `tx`, sent by `sender`, under its transaction hash without
    /// validating it, as admission does once it has.
    pub fn pool(mempool: &Mempool, tx: &Transaction) -> Result<(), MempoolError> {
        let sender = tx.sender(&NativeCrypto).expect("an explicit sender");
        mempool.add_transaction(
            tx.hash(&NativeCrypto),
            sender,
            MempoolTransaction::new(tx.clone(), sender),
            None,
            None,
        )
    }

    /// Pools `tx` like [`pool`], with the reservation admission records for a frame
    /// transaction whose validation prefix recovers `signers` and is paid by the
    /// canonical `paymaster`.
    pub fn pool_reserved(
        mempool: &Mempool,
        tx: &Transaction,
        paymaster: Address,
        signers: &[Address],
    ) -> Result<(), MempoolError> {
        let sender = tx.sender(&NativeCrypto).expect("an explicit sender");
        let reservation = FramePaymasterReservation {
            paymaster,
            reserved_cost: U256::one(),
            payer_kind: PayerKind::CanonicalPaymaster,
            paymaster_balance: U256::MAX,
            signer_dependencies: signers
                .iter()
                .map(|&signer| SignerDependency { signer })
                .collect(),
            storage_dependencies: Vec::new(),
        };
        mempool.add_transaction(
            tx.hash(&NativeCrypto),
            sender,
            MempoolTransaction::new(tx.clone(), sender),
            Some(reservation),
            None,
        )
    }

    /// Pools a frame transaction of a fresh sender, numbered `seed`, whose
    /// validation prefix recovers `signer` and whose paymaster is the canonical
    /// `paymaster`, and returns its hash or the pool's rejection.
    pub fn add_recovering(
        mempool: &Mempool,
        seed: u64,
        signer: Address,
        paymaster: Address,
    ) -> Result<H256, MempoolError> {
        let sender = Address::from_low_u64_be(0x1_0000 + seed);
        let tx = Transaction::FrameTransaction(frame_tx(sender, vec![verify(None, 3)]));
        let hash = tx.hash(&NativeCrypto);
        // A canonical paymaster has no one-pending-transaction limit, so only
        // the recovered address limits these transactions.
        let reservation = FramePaymasterReservation {
            paymaster,
            reserved_cost: U256::one(),
            payer_kind: PayerKind::CanonicalPaymaster,
            paymaster_balance: U256::MAX,
            signer_dependencies: vec![SignerDependency { signer }],
            storage_dependencies: Vec::new(),
        };
        mempool
            .add_transaction(
                hash,
                sender,
                MempoolTransaction::new(tx, sender),
                Some(reservation),
                None,
            )
            .map(|()| hash)
    }
}
