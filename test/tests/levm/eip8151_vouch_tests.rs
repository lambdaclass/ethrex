//! EIP-8151 vouching: an account whose code `ecrecover` rejects can vouch for one
//! signature in its own transient storage.
//!
//! While the signer's transient storage holds a non-zero value under
//! `keccak256(keccak256("EIP-8151 vouch") || input)`, where `input` is the four
//! words recovery read, `ecrecover` returns the signer. The lookup costs no gas and
//! adds nothing to the block access list.
//!
//! The signer here runs `vouch_code`, which takes the 128-byte input, the value to
//! store and a revert flag, and writes the vouch. A probe contract calls it and then
//! calls `ecrecover`, storing for recovery `i` the success flag at slot `3i`, the
//! output word (left at `SENTINEL` when nothing is returned) at `3i + 1` and
//! `RETURNDATASIZE` at `3i + 2`.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        Account, Code, EIP1559Transaction, FRAME_RECEIPT_STATUS_SUCCESS, Fork, Frame, FrameMode,
        FrameTransaction, Transaction, TxKind,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    db::gen_db::GeneralizedDatabase,
    environment::{EVMConfig, Environment},
    errors::ExecutionReport,
    tracing::LevmCallTracer,
    vm::{ECRECOVER_VOUCH_PREFIX, VM, VMType},
};
use rustc_hash::FxHashMap;
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
use std::sync::Arc;

use crate::levm::test_db::TestDatabase;

const SENDER: Address = Address::repeat_byte(0x10);
const PROBE: Address = Address::repeat_byte(0x20);
const OTHER_PROBE: Address = Address::repeat_byte(0x21);
/// Holds `vouch_code`, for a signer that delegates to it.
const VOUCHER: Address = Address::repeat_byte(0x30);
const FRAME_SENDER: Address = Address::repeat_byte(0x40);
const GAS_LIMIT: u64 = 1_000_000;
const SENTINEL: u8 = 0xff;
const COLD_CHECKED_RECOVERY: u32 = 6100;
const WARM_CHECKED_RECOVERY: u32 = 3200;
const SECP256K1_ORDER: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

// ==================== Signatures ====================

const KEY: [u8; 32] = [0x42; 32];

fn signer() -> Address {
    let secret = SecretKey::from_slice(&KEY).unwrap();
    let public = PublicKey::from_secret_key(SECP256K1, &secret).serialize_uncompressed();
    Address::from_slice(&keccak(&public[1..]).as_bytes()[12..])
}

/// The 128-byte `ecrecover` input `hash || v || r || s` of the signature of `digest`.
fn signed_input(digest: H256) -> [u8; 128] {
    let secret = SecretKey::from_slice(&KEY).unwrap();
    let (recovery_id, signature) = SECP256K1
        .sign_ecdsa_recoverable(&Message::from_digest(digest.0), &secret)
        .serialize_compact();
    let mut input = [0u8; 128];
    input[..32].copy_from_slice(digest.as_bytes());
    input[63] = 27 + u8::try_from(i32::from(recovery_id)).unwrap();
    input[64..].copy_from_slice(&signature);
    input
}

fn input_for(label: &[u8]) -> [u8; 128] {
    signed_input(keccak(label))
}

/// The same signature with `s` replaced by `n - s` and `v` flipped: it recovers the
/// same address, but as different input.
fn malleated(input: &[u8; 128]) -> [u8; 128] {
    let order = U256::from_big_endian(&SECP256K1_ORDER);
    let s = U256::from_big_endian(&input[96..]);
    let mut other = *input;
    other[63] = if input[63] == 27 { 28 } else { 27 };
    other[96..].copy_from_slice(&(order - s).to_big_endian());
    other
}

// ==================== Bytecode ====================

/// Stores, in the executing account's transient storage, the word after the first
/// 128 bytes of call data under the vouch key of those 128 bytes, then reverts if
/// the word after that is non-zero.
fn vouch_code() -> Bytes {
    let mut code = vec![0x7f];
    code.extend_from_slice(&ECRECOVER_VOUCH_PREFIX);
    code.extend_from_slice(&[
        0x60, 0x00, 0x52, // MSTORE(0, prefix)
        0x60, 0x80, 0x60, 0x00, 0x60, 0x20, 0x37, // CALLDATACOPY(32, 0, 128)
        0x60, 0xa0, 0x60, 0x00, 0x20, // KECCAK256(0, 160)
        0x60, 0x80, 0x35, 0x90, 0x5d, // TSTORE(key, CALLDATALOAD(128))
        0x60, 0xa0, 0x35, // CALLDATALOAD(160)
    ]);
    let revert = u8::try_from(code.len() + 4).unwrap();
    code.extend_from_slice(&[0x60, revert, 0x57, 0x00]); // JUMPI(revert); STOP
    code.extend_from_slice(&[0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd]); // REVERT(0, 0)
    assert_eq!(code[usize::from(revert)], 0x5b);
    code.into()
}

struct Probe {
    code: Vec<u8>,
    recoveries: u8,
}

impl Probe {
    fn new() -> Self {
        Probe {
            code: Vec::new(),
            recoveries: 0,
        }
    }

    /// Writes `data` to memory from offset 0, zero-padded to whole words.
    fn write(&mut self, data: &[u8]) {
        for (index, chunk) in data.chunks(32).enumerate() {
            let mut word = [0u8; 32];
            word[..chunk.len()].copy_from_slice(chunk);
            self.code.push(0x7f);
            self.code.extend_from_slice(&word);
            self.code
                .extend_from_slice(&[0x61, 0x00, u8::try_from(32 * index).unwrap(), 0x52]);
        }
    }

    /// Calls `account` to store `value` as its vouch for `input`, reverting the call
    /// when `revert` is set.
    fn vouch(mut self, account: Address, input: &[u8; 128], value: u8, revert: bool) -> Self {
        let mut data = input.to_vec();
        data.extend_from_slice(H256::from_low_u64_be(value.into()).as_bytes());
        data.extend_from_slice(H256::from_low_u64_be(revert.into()).as_bytes());
        self.write(&data);
        // CALL(100000, account, 0, 0, 192, 0, 0); POP
        self.code
            .extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x60, 0xc0, 0x60, 0x00, 0x60, 0x00]);
        self.code.push(0x73);
        self.code.extend_from_slice(account.as_bytes());
        self.code
            .extend_from_slice(&[0x62, 0x01, 0x86, 0xa0, 0xf1, 0x50]);
        self
    }

    /// Calls `ecrecover` with `data` and `gas`, and stores the outcome.
    fn recover(mut self, data: &[u8], gas: u32) -> Self {
        self.write(data);
        let slot = 3 * self.recoveries;
        self.recoveries += 1;
        self.code
            .extend_from_slice(&[0x60, SENTINEL, 0x61, 0x02, 0x00, 0x52]); // MSTORE(0x200, SENTINEL)
        // STATICCALL(gas, 0x01, 0, len, 0x200, 32)
        self.code.extend_from_slice(&[
            0x60,
            0x20,
            0x61,
            0x02,
            0x00,
            0x60,
            u8::try_from(data.len()).unwrap(),
            0x60,
            0x00,
            0x60,
            0x01,
            0x63,
        ]);
        self.code.extend_from_slice(&gas.to_be_bytes());
        self.code.push(0xfa);
        self.code.extend_from_slice(&[0x60, slot, 0x55]); // SSTORE(slot, success)
        self.code
            .extend_from_slice(&[0x61, 0x02, 0x00, 0x51, 0x60, slot + 1, 0x55]); // output word
        self.code.extend_from_slice(&[0x3d, 0x60, slot + 2, 0x55]); // RETURNDATASIZE
        self
    }

    fn code(mut self) -> Bytes {
        self.code.push(0x00);
        self.code.into()
    }
}

// ==================== Harness ====================

fn account(code: Bytes, nonce: u64) -> Account {
    Account::new(
        U256::from(10u64).pow(18.into()),
        Code::from_bytecode(code, &NativeCrypto),
        nonce,
        FxHashMap::default(),
    )
}

fn env(origin: Address, gas_limit: u64) -> Environment {
    Environment {
        origin,
        gas_limit,
        config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
        chain_id: U256::from(1),
        tx_max_fee_per_gas: Some(U256::zero()),
        block_gas_limit: GAS_LIMIT * 2,
        disable_balance_check: true,
        ..Default::default()
    }
}

struct Run {
    db: GeneralizedDatabase,
    report: ExecutionReport,
}

impl Run {
    fn execute(accounts: Vec<(Address, Account)>, env: Environment, tx: &Transaction) -> Self {
        let accounts: FxHashMap<Address, Account> = accounts.into_iter().collect();
        let mut store = TestDatabase::new();
        store.accounts = accounts.clone();
        let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(store), accounts);
        db.enable_bal_recording();
        db.set_bal_index(1);
        let report = VM::new(
            env,
            &mut db,
            tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .expect("VM::new")
        .execute()
        .expect("execute");
        Run { db, report }
    }

    /// Calls `PROBE`, running `probe`, with `signer_code` at the signer.
    fn probe(probe: Probe, signer_code: Bytes) -> Self {
        let accounts = vec![
            (SENDER, account(Bytes::new(), 0)),
            (PROBE, account(probe.code(), 1)),
            (signer(), account(signer_code, 1)),
            (VOUCHER, account(vouch_code(), 1)),
        ];
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            to: TxKind::Call(PROBE),
            gas_limit: GAS_LIMIT,
            ..Default::default()
        });
        let run = Self::execute(accounts, env(SENDER, GAS_LIMIT), &tx);
        assert!(run.report.is_success(), "{:?}", run.report);
        run
    }

    fn slot(&self, address: Address, slot: u8) -> U256 {
        self.db
            .current_accounts_state
            .get(&address)
            .and_then(|account| account.storage.get(&H256::from_low_u64_be(slot.into())))
            .copied()
            .unwrap_or_default()
    }

    /// `(success, output word, returndatasize)` of recovery `index` by `probe`.
    fn recovery(&self, probe: Address, index: u8) -> (U256, U256, U256) {
        (
            self.slot(probe, 3 * index),
            self.slot(probe, 3 * index + 1),
            self.slot(probe, 3 * index + 2),
        )
    }
}

fn returned() -> (U256, U256, U256) {
    (
        U256::one(),
        U256::from_big_endian(H256::from(signer()).as_bytes()),
        U256::from(32),
    )
}

fn withheld() -> (U256, U256, U256) {
    (U256::one(), U256::from(SENTINEL), U256::zero())
}

fn out_of_gas() -> (U256, U256, U256) {
    (U256::zero(), U256::from(SENTINEL), U256::zero())
}

fn ecdsa_disabled_delegation() -> Bytes {
    [&[0xef, 0x01, 0x01][..], VOUCHER.as_bytes()]
        .concat()
        .into()
}

// ==================== Tests ====================

#[test]
fn a_vouch_returns_a_contract_or_ecdsa_disabled_signer_for_the_same_gas() {
    let input = input_for(b"vouched");
    for signer_code in [vouch_code(), ecdsa_disabled_delegation()] {
        // The first recovery finds the signer cold; the vouching call leaves it warm.
        let probe = Probe::new()
            .recover(&input, COLD_CHECKED_RECOVERY)
            .vouch(signer(), &input, 1, false)
            .recover(&input, WARM_CHECKED_RECOVERY - 1)
            .recover(&input, WARM_CHECKED_RECOVERY);
        let mut run = Run::probe(probe, signer_code);

        assert_eq!(run.recovery(PROBE, 0), withheld(), "not vouched yet");
        assert_eq!(
            run.recovery(PROBE, 1),
            out_of_gas(),
            "the vouch costs no gas"
        );
        assert_eq!(run.recovery(PROBE, 2), returned());

        let bal = run.db.take_bal().expect("BAL recording was enabled");
        let entry = bal
            .accounts()
            .iter()
            .find(|account| account.address == signer())
            .expect("the signer is recorded");
        assert!(
            entry.storage_reads.is_empty() && entry.storage_changes.is_empty(),
            "the vouch is no storage access: {entry:?}"
        );
    }
}

#[test]
fn a_vouch_covers_the_input_as_recovery_reads_it() {
    // A signature whose last byte is zero, so that 127 bytes of call data read as
    // the same four words.
    let input = (0u64..)
        .map(|nonce| signed_input(keccak(nonce.to_be_bytes())))
        .find(|input| input[127] == 0)
        .unwrap();
    let mut long = input.to_vec();
    long.extend_from_slice(&[0xab; 32]);
    let probe = Probe::new()
        .vouch(signer(), &input, 1, false)
        .recover(&input[..127], WARM_CHECKED_RECOVERY)
        .recover(&long, WARM_CHECKED_RECOVERY);
    let run = Run::probe(probe, vouch_code());

    assert_eq!(run.recovery(PROBE, 0), returned(), "short call data");
    assert_eq!(run.recovery(PROBE, 1), returned(), "long call data");
}

#[test]
fn a_cleared_or_reverted_vouch_does_not_count() {
    let input = input_for(b"withdrawn");
    let probe = Probe::new()
        .vouch(signer(), &input, 1, false)
        .vouch(signer(), &input, 0, false)
        .recover(&input, WARM_CHECKED_RECOVERY);
    assert_eq!(
        Run::probe(probe, vouch_code()).recovery(PROBE, 0),
        withheld(),
        "cleared"
    );

    let probe = Probe::new()
        .vouch(signer(), &input, 1, true)
        .recover(&input, WARM_CHECKED_RECOVERY);
    assert_eq!(
        Run::probe(probe, vouch_code()).recovery(PROBE, 0),
        withheld(),
        "reverted"
    );
}

#[test]
fn a_vouch_covers_only_its_signature() {
    let input = input_for(b"one signature");
    let other_digest = input_for(b"another signature");
    let probe = Probe::new()
        .vouch(signer(), &input, 1, false)
        .recover(&malleated(&input), WARM_CHECKED_RECOVERY)
        .recover(&other_digest, WARM_CHECKED_RECOVERY)
        .recover(&input, WARM_CHECKED_RECOVERY);
    let run = Run::probe(probe, vouch_code());

    assert_eq!(
        run.recovery(PROBE, 0),
        withheld(),
        "the malleated signature"
    );
    assert_eq!(run.recovery(PROBE, 1), withheld(), "another digest");
    assert_eq!(run.recovery(PROBE, 2), returned(), "the vouched signature");
}

#[test]
fn a_vouch_does_not_outlive_its_frame() {
    let input = input_for(b"one frame");
    let accounts = vec![
        // APPROVE(0, 0, 3)
        (
            FRAME_SENDER,
            account(
                Bytes::from_static(&[0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xaa]),
                1,
            ),
        ),
        (
            PROBE,
            account(
                Probe::new()
                    .vouch(signer(), &input, 1, false)
                    .recover(&input, WARM_CHECKED_RECOVERY)
                    .code(),
                1,
            ),
        ),
        (
            OTHER_PROBE,
            account(
                Probe::new()
                    .recover(&input, 2 * WARM_CHECKED_RECOVERY)
                    .code(),
                1,
            ),
        ),
        (signer(), account(vouch_code(), 1)),
    ];
    let frame = |mode: FrameMode, flags: u8, target: Address| Frame {
        mode: u8::from(mode),
        flags,
        target: Some(target),
        gas_limit: 300_000,
        state_gas_limit: 1_000_000,
        value: U256::zero(),
        data: Bytes::new(),
    };
    let tx = FrameTransaction {
        chain_id: 1,
        nonce_keys: vec![],
        nonce: 1,
        sender: FRAME_SENDER,
        frames: vec![
            frame(FrameMode::Verify, 0x03, FRAME_SENDER),
            frame(FrameMode::Sender, 0, PROBE),
            frame(FrameMode::Sender, 0, OTHER_PROBE),
        ],
        max_fee: U256::from(10u64).pow(18.into()),
        max_priority_fee_per_gas: U256::zero(),
        blob_versioned_hashes: Vec::new(),
        inner_hash: Default::default(),
        cached_canonical: Default::default(),
    };
    let mut environment = env(FRAME_SENDER, tx.max_gas());
    environment.tx_nonce = tx.nonce;
    let tx = Transaction::FrameTransaction(tx);
    let run = Run::execute(accounts, environment, &tx);

    let statuses: Vec<u8> = run
        .report
        .frame_results
        .as_ref()
        .expect("a frame transaction")
        .iter()
        .map(|result| result.0)
        .collect();
    assert_eq!(statuses, vec![FRAME_RECEIPT_STATUS_SUCCESS; 3]);
    assert_eq!(run.recovery(PROBE, 0), returned(), "within the frame");
    assert_eq!(
        run.recovery(OTHER_PROBE, 0),
        withheld(),
        "in the next frame"
    );
}
