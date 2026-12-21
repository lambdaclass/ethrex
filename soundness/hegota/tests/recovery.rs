//! EIP-8151 `ecrecover` pricing and its code check (invariants `REC-*`), and the
//! EIP-8565 `VOUCH` instruction, the default code's vouch operation and vouch
//! storage (invariants `VCH-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{ATOMIC_BATCH_FLAG, Fork, FrameMode, TxKind, key_storage_words},
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    db::gen_db::GeneralizedDatabase,
    opcodes::is_instruction,
    tracing::LevmCallTracer,
    vm::{VM, VMType, VmScratch},
};
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);
const PROBE: Address = Address::repeat_byte(0xEC);

/// The 128-byte `ecrecover` input of a signature by `secret` of `digest`, with
/// the legacy `v` of 27 or 28, and the signer's address.
fn signed(secret: &secp256k1::SecretKey, signer: Address, digest: [u8; 32]) -> (Vec<u8>, Address) {
    let (recovery_id, compact) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&secp256k1::Message::from_digest(digest), secret)
        .serialize_compact();
    let v = 27 + u64::try_from(i32::from(recovery_id)).expect("0 or 1");
    let mut input = digest.to_vec();
    input.extend_from_slice(H256::from_low_u64_be(v).as_bytes());
    input.extend_from_slice(&compact);
    (input, signer)
}

/// `PROBE`'s code: optionally `BALANCE(warm)` to warm an address, then
/// `STATICCALL(gas, ecrecover, input)`, storing the success flag in slot 0 and
/// the output word in slot 1.
fn probe(input: &[u8], gas: u64, warm: Option<Address>) -> Bytes {
    let mut code = Vec::new();
    if let Some(address) = warm {
        code.push(0x73);
        code.extend_from_slice(address.as_bytes());
        code.extend_from_slice(&[0x31, 0x50]);
    }
    code.extend_from_slice(&mstore_bytes(input));
    code.extend_from_slice(&[0x60, 0x20, 0x61, 0x01, 0x00, 0x60, 0x80, 0x5F, 0x60, 0x01]);
    code.push(0x62);
    code.extend_from_slice(&gas.to_be_bytes()[5..]);
    code.extend_from_slice(&[
        0xFA, 0x5F, 0x55, // STATICCALL; SSTORE(0, success)
        0x61, 0x01, 0x00, 0x51, 0x60, 0x01, 0x55, // SSTORE(1, MLOAD(256))
        0x00,
    ]);
    Bytes::from(code)
}

/// Runs `PROBE` and returns its two slots and whether `signer` is in the block
/// access list.
fn run_probe(code: Bytes, signer: Address) -> (U256, U256, bool) {
    let tx = frame_tx(
        SENDER,
        vec![verify(None, 3), default_frame(Some(PROBE), Bytes::new())],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (PROBE, Seed::with_code(code)),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(receipt(&report, 1).0, 1, "the probe frame succeeds");
    let listed = bal_lists(&bal(&mut db), signer);
    (
        slot(&db, PROBE, H256::zero()),
        slot(&db, PROBE, H256::from_low_u64_be(1)),
        listed,
    )
}

fn word(address: Address) -> U256 {
    U256::from_big_endian(H256::from(address).as_bytes())
}

#[test]
fn recovery_failure_warm_cold_and_auth_costs() {
    let (secret, signer) = secp_key(0x81);
    let (input, signer) = signed(&secret, signer, [0x11; 32]);
    // A failed recovery (v = 29) costs the 2,800 base and nothing more.
    let mut bad = input.clone();
    bad[63] = 29;
    let (ok, _, _) = run_probe(probe(&bad, 2_800, None), signer);
    assert_eq!(
        ok,
        U256::one(),
        "REC-001 a failed recovery cost more than 2,800"
    );
    let (ok, _, _) = run_probe(probe(&bad, 2_799, None), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-001 a failed recovery cost less than 2,800"
    );
    // A successful recovery of a cold signer: 2,800 + 3,000 + 100.
    let (ok, output, _) = run_probe(probe(&input, 5_900, None), signer);
    assert_eq!(
        (ok, output),
        (U256::one(), word(signer)),
        "REC-001 cold recovery"
    );
    let (ok, _, _) = run_probe(probe(&input, 5_899, None), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-001 cold recovery cost less than 5,900"
    );
    // Warm: 2,800 + 100 + 100, the 3,000 the precompile always charged.
    let (ok, output, _) = run_probe(probe(&input, 3_000, Some(signer)), signer);
    assert_eq!(
        (ok, output),
        (U256::one(), word(signer)),
        "REC-001 warm recovery"
    );
    let (ok, _, _) = run_probe(probe(&input, 2_999, Some(signer)), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-001 warm recovery cost less than 3,000"
    );
    // EIP-7702's authority recovery keeps its 3,000-gas component.
    assert_eq!(
        ethrex_levm::gas_cost::PER_AUTH_BASE_COST_AMSTERDAM,
        7_816,
        "REC-001 the authority recovery cost moved"
    );
}

#[test]
fn unpaid_recovery_check_leaves_no_bal_read() {
    let (secret, signer) = secp_key(0x82);
    let (input, signer) = signed(&secret, signer, [0x22; 32]);
    // One gas short of the cold code check: an out-of-gas call that never
    // touched the signer.
    let (ok, _, listed) = run_probe(probe(&input, 5_899, None), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-002 an underfunded recovery succeeded"
    );
    assert!(!listed, "REC-002 an unpaid code check recorded the signer");
    // Paid: the signer is read and recorded.
    let (ok, _, listed) = run_probe(probe(&input, 5_900, None), signer);
    assert_eq!(ok, U256::one(), "REC-002 a funded recovery failed");
    assert!(
        listed,
        "REC-002 a paid code check did not record the signer"
    );
}

// ==================== EIP-8565 ====================

const VOUCH: u8 = 0xA5;
const TSTORE: u8 = 0x5D;
const TLOAD: u8 = 0x5C;
const CALL: u8 = 0xF1;
const CALLCODE: u8 = 0xF2;
const DELEGATECALL: u8 = 0xF4;
const STATICCALL: u8 = 0xFA;
/// How [`store_code`] ends after its store.
const STOP: u8 = 0;
const REVERT: u8 = 1;
const HALT: u8 = 2;
/// What a probe leaves in a recovery's output slot when `ecrecover` returns nothing.
const SENTINEL: u64 = 0xFF;
/// The first of the slots a probe stores its calls' success flags in.
const CALLS: u64 = 0x80;
/// A warm signer's checked recovery: 2,800 + 100 + 100.
const WARM_RECOVERY: u32 = 3_000;
/// Enough for a cold signer's checked recovery, 5,900.
const ANY_RECOVERY: u32 = 6_000;
const ORIGIN: Address = Address::repeat_byte(0x0B);
/// Holds `store_code(VOUCH)`, for code that runs it as another account.
const VOUCHER: Address = Address::repeat_byte(0xB0);
const WRAPPER: Address = Address::repeat_byte(0xB1);
const CONTRACT_VERIFIER: Address = Address::repeat_byte(0xB2);
const SECP256K1_ORDER: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];
/// `keccak256(b"EIP-8151 vouch")`: the domain separator of the transient storage
/// vouch EIP-8151 specified before EIP-8565 replaced it.
const OLD_VOUCH_PREFIX: [u8; 32] = [
    0x0a, 0x49, 0xdf, 0x07, 0x1b, 0x52, 0xad, 0x38, 0x5c, 0xf3, 0xb8, 0x68, 0xcf, 0xb9, 0xa2, 0x2d,
    0xcb, 0x15, 0xcf, 0x05, 0x31, 0x6e, 0xb1, 0x81, 0xa1, 0xc9, 0x4a, 0x3b, 0x7e, 0xf6, 0x8e, 0x19,
];

/// The four words `secret`'s signature of `digest` gives `ecrecover`.
fn input(secret: &secp256k1::SecretKey, digest: [u8; 32]) -> [u8; 128] {
    signed(secret, Address::zero(), digest)
        .0
        .try_into()
        .expect("128 bytes")
}

/// The same signature with `s` replaced by `n - s` and `v` flipped: it recovers
/// the same address from other words.
fn malleated(input: &[u8; 128]) -> [u8; 128] {
    let order = U256::from_big_endian(&SECP256K1_ORDER);
    let s = U256::from_big_endian(input.get(96..).expect("128 bytes"));
    let mut other = *input;
    other[63] = if input[63] == 27 { 28 } else { 27 };
    other
        .get_mut(96..)
        .expect("128 bytes")
        .copy_from_slice(&(order - s).to_big_endian());
    other
}

/// Writes the word after the first 128 bytes of call data under `keccak256` of
/// those 128 bytes with `store` (`VOUCH`, or `TSTORE` to show that transient
/// storage is no vouch), then stops, reverts or halts as the word after that is
/// `STOP`, `REVERT` or `HALT`.
fn store_code(store: u8) -> Bytes {
    let mut code = vec![
        0x60, 0x80, 0x5F, 0x5F, 0x37, // CALLDATACOPY(0, 0, 128)
        0x60, 0x80, 0x35, // value = CALLDATALOAD(128)
        0x60, 0x80, 0x5F, 0x20,  // key = KECCAK256(0, 128)
        store, // store(key, value)
        0x60, 0xA0, 0x35, // mode = CALLDATALOAD(160)
        0x80, 0x60, REVERT, 0x14, 0x60, 0x00, 0x57, // JUMPI(revert, mode == REVERT)
        0x60, HALT, 0x14, 0x60, 0x00, 0x57, // JUMPI(halt, mode == HALT)
        0x00,
    ];
    let revert = u8::try_from(code.len()).expect("short code");
    code.extend_from_slice(&[0x5B, 0x5F, 0x5F, 0xFD]); // REVERT(0, 0)
    let halt = u8::try_from(code.len()).expect("short code");
    code.extend_from_slice(&[0x5B, 0xFE]); // INVALID
    code[21] = revert;
    code[27] = halt;
    Bytes::from(code)
}

/// `TSTORE`s the value under the key EIP-8151 used to read,
/// `keccak256(OLD_VOUCH_PREFIX || input)`.
fn old_vouch_code() -> Bytes {
    let mut code = vec![0x7F];
    code.extend_from_slice(&OLD_VOUCH_PREFIX);
    code.extend_from_slice(&[
        0x5F, 0x52, // MSTORE(0, prefix)
        0x60, 0x80, 0x5F, 0x60, 0x20, 0x37, // CALLDATACOPY(32, 0, 128)
        0x60, 0x80, 0x35, // value = CALLDATALOAD(128)
        0x60, 0xA0, 0x5F, 0x20, // key = KECCAK256(0, 160)
        TSTORE, 0x00,
    ]);
    Bytes::from(code)
}

/// Runs `library`'s code as the executing account through `opcode`
/// (`DELEGATECALL` or `CALLCODE`), forwarding the call data.
fn forwarding_code(opcode: u8, library: Address) -> Bytes {
    // CALLDATACOPY(0, 0, CALLDATASIZE); retSize, retOffset, argsSize, argsOffset
    let mut code = vec![0x36, 0x5F, 0x5F, 0x37, 0x5F, 0x5F, 0x36, 0x5F];
    if opcode == CALLCODE {
        code.push(0x5F);
    }
    code.push(0x73);
    code.extend_from_slice(library.as_bytes());
    code.extend_from_slice(&[0x5A, opcode, 0x50, 0x00]);
    Bytes::from(code)
}

/// Calls `target` with its own call data, then reverts.
fn reverting_wrapper(target: Address) -> Bytes {
    let mut code = vec![0x36, 0x5F, 0x5F, 0x37, 0x5F, 0x5F, 0x36, 0x5F, 0x5F, 0x73];
    code.extend_from_slice(target.as_bytes());
    code.extend_from_slice(&[0x5A, CALL, 0x50, 0x5F, 0x5F, 0xFD]);
    Bytes::from(code)
}

/// Code that calls accounts and `ecrecover` and stores what they did: the `n`-th
/// call's success flag at `CALLS + n`, and for recovery `i` its success flag at
/// `3i`, its output word (`SENTINEL` when nothing is returned) at `3i + 1` and
/// `RETURNDATASIZE` at `3i + 2`.
#[derive(Default)]
struct Probe {
    code: Vec<u8>,
    recoveries: u64,
    calls: u64,
}

impl Probe {
    /// Calls `account` with `opcode`, `gas` and, for `CALL` and `CALLCODE`,
    /// `call_value`, passing `input || value || mode`.
    #[allow(clippy::too_many_arguments)]
    fn call(
        mut self,
        opcode: u8,
        gas: u32,
        call_value: u8,
        account: Address,
        input: &[u8; 128],
        value: u64,
        mode: u8,
    ) -> Self {
        let mut data = input.to_vec();
        data.extend_from_slice(H256::from_low_u64_be(value).as_bytes());
        data.extend_from_slice(H256::from_low_u64_be(mode.into()).as_bytes());
        self.code.extend_from_slice(&mstore_bytes(&data));
        self.code.extend_from_slice(&[0x5F, 0x5F, 0x60, 0xC0, 0x5F]);
        if opcode == CALL || opcode == CALLCODE {
            self.code.extend_from_slice(&[0x60, call_value]);
        }
        self.code.push(0x73);
        self.code.extend_from_slice(account.as_bytes());
        self.code.push(0x63);
        self.code.extend_from_slice(&gas.to_be_bytes());
        self.code.push(opcode);
        let slot = u8::try_from(CALLS + self.calls).expect("a small slot");
        self.code.extend_from_slice(&[0x60, slot, 0x55]);
        self.calls += 1;
        self
    }

    /// Asks `account` to set its vouch for `input` to `value`.
    fn vouch(self, account: Address, input: &[u8; 128], value: u64) -> Self {
        self.call(CALL, 200_000, 0, account, input, value, STOP)
    }

    /// Calls `ecrecover` with `data` and `gas`.
    fn recover(mut self, data: &[u8], gas: u32) -> Self {
        self.code.extend_from_slice(&mstore_bytes(data));
        let slot = u8::try_from(3 * self.recoveries).expect("a small slot");
        self.recoveries += 1;
        let length = u8::try_from(data.len()).expect("short call data");
        // MSTORE(0x200, SENTINEL); STATICCALL(gas, 0x01, 0, length, 0x200, 32)
        self.code.extend_from_slice(&[
            0x60, 0xFF, 0x61, 0x02, 0x00, 0x52, 0x60, 0x20, 0x61, 0x02, 0x00, 0x60, length, 0x5F,
            0x60, 0x01, 0x63,
        ]);
        self.code.extend_from_slice(&gas.to_be_bytes());
        self.code.extend_from_slice(&[
            0xFA,
            0x60,
            slot,
            0x55, // SSTORE(3i, success)
            0x61,
            0x02,
            0x00,
            0x51,
            0x60,
            slot + 1,
            0x55, // SSTORE(3i + 1, MLOAD(0x200))
            0x3D,
            0x60,
            slot + 2,
            0x55, // SSTORE(3i + 2, RETURNDATASIZE)
        ]);
        self
    }

    /// The code, ending with `end`.
    fn end(mut self, end: &[u8]) -> Bytes {
        self.code.extend_from_slice(end);
        Bytes::from(self.code)
    }

    fn code(self) -> Bytes {
        self.end(&[0x00])
    }
}

fn recovery(db: &GeneralizedDatabase, probe: Address, index: u64) -> (U256, U256, U256) {
    let at = |slot_index: u64| slot(db, probe, H256::from_low_u64_be(slot_index));
    (at(3 * index), at(3 * index + 1), at(3 * index + 2))
}

fn call_result(db: &GeneralizedDatabase, probe: Address, index: u64) -> U256 {
    slot(db, probe, H256::from_low_u64_be(CALLS + index))
}

fn returned(signer: Address) -> (U256, U256, U256) {
    (U256::one(), word(signer), U256::from(32))
}

fn withheld() -> (U256, U256, U256) {
    (U256::one(), U256::from(SENTINEL), U256::zero())
}

fn out_of_gas() -> (U256, U256, U256) {
    (U256::zero(), U256::from(SENTINEL), U256::zero())
}

/// Runs a plain transaction from `ORIGIN` to `PROBE` holding `probe`, alongside
/// `accounts`, through `execute_fresh`, and returns the state it leaves.
fn run_plain_probe(probe: Bytes, accounts: &[(Address, Seed)]) -> GeneralizedDatabase {
    let mut seeds = vec![(ORIGIN, Seed::funded()), (PROBE, Seed::with_code(probe))];
    seeds.extend_from_slice(accounts);
    let mut db = state(&seeds);
    let report = run_plain(&mut db, ORIGIN, TxKind::Call(PROBE), Bytes::new(), true)
        .expect("a valid transaction");
    assert!(report.is_success(), "the probe succeeds: {report:?}");
    db
}

/// The vouch storage at `reads` once a plain transaction from `ORIGIN` to `to`
/// with `data` has run over `accounts`, read from the VM's substate.
fn vouches_after(
    accounts: &[(Address, Seed)],
    to: TxKind,
    data: Bytes,
    reads: &[(Address, U256)],
) -> Vec<U256> {
    let mut seeds = vec![(ORIGIN, Seed::funded())];
    seeds.extend_from_slice(accounts);
    let mut db = state(&seeds);
    let (transaction, environment) = plain_transaction(&db, Fork::Hegota, ORIGIN, to, data);
    let mut vm = VM::new(
        environment,
        &mut db,
        &transaction,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("a VM");
    let report = vm.execute().expect("a valid transaction");
    assert!(report.is_success(), "{report:?}");
    reads
        .iter()
        .map(|(address, key)| vm.substate.get_vouch(address, key))
        .collect()
}

#[test]
fn ecrecover_reads_only_the_vouch_storage() {
    let (secret, signer) = secp_key(0x84);
    let vouched = input(&secret, [0x44; 32]);

    // Transient storage is no vouch, under EIP-8151's prefixed key or under the key
    // `VOUCH` takes.
    for (code, key) in [
        (old_vouch_code(), "EIP-8151's prefixed key"),
        (store_code(TSTORE), "the unprefixed key"),
    ] {
        let probe = Probe::default()
            .vouch(signer, &vouched, 1)
            .recover(&vouched, WARM_RECOVERY)
            .code();
        let db = run_plain_probe(probe, &[(signer, Seed::with_code(code))]);
        assert_eq!(
            recovery(&db, PROBE, 0),
            withheld(),
            "REC-003 a transient storage vouch under {key} authorized ecrecover"
        );
    }

    // The vouch storage is: under keccak256 of the four words recovery used, so
    // call data that lacks trailing zero bytes or carries more after them finds it,
    // for that signature alone, and at no gas.
    let short = (0u64..)
        .map(|n| input(&secret, ethrex_crypto::keccak::keccak_hash(n.to_be_bytes())))
        .find(|words| words[127] == 0)
        .expect("a signature ending in a zero byte");
    let mut long = vouched.to_vec();
    long.extend_from_slice(&[0xAB; 32]);
    let probe = Probe::default()
        .vouch(signer, &vouched, 1)
        .vouch(signer, &short, 1)
        .recover(&vouched, WARM_RECOVERY - 1)
        .recover(&vouched, WARM_RECOVERY)
        .recover(&long, WARM_RECOVERY)
        .recover(short.get(..127).expect("128 bytes"), WARM_RECOVERY)
        .recover(&malleated(&vouched), WARM_RECOVERY)
        .recover(&input(&secret, [0x45; 32]), WARM_RECOVERY)
        .code();
    let mut db = run_plain_probe(probe, &[(signer, Seed::with_code(store_code(VOUCH)))]);
    assert_eq!(
        recovery(&db, PROBE, 0),
        out_of_gas(),
        "REC-003 the vouch lookup lowered the cost of a warm recovery"
    );
    assert_eq!(
        recovery(&db, PROBE, 1),
        returned(signer),
        "REC-003 a vouch did not authorize ecrecover for 3,000 gas"
    );
    assert_eq!(
        (recovery(&db, PROBE, 2), recovery(&db, PROBE, 3)),
        (returned(signer), returned(signer)),
        "REC-003 the key is not the hash of the four words recovery used"
    );
    assert_eq!(
        (recovery(&db, PROBE, 4), recovery(&db, PROBE, 5)),
        (withheld(), withheld()),
        "REC-003 a vouch covered another signature"
    );
    let bal = bal(&mut db);
    let entry = bal
        .accounts()
        .iter()
        .find(|account| account.address == signer)
        .expect("the code check records the signer");
    assert!(
        entry.storage_reads.is_empty() && entry.storage_changes.is_empty(),
        "REC-003 the vouch was recorded as a storage access: {entry:?}"
    );
}

#[test]
fn vouch_writes_the_executing_account_for_its_gas() {
    // 0xa5 is VOUCH from Hegota on and an undefined instruction before.
    assert!(
        !is_instruction(Fork::Amsterdam, VOUCH) && is_instruction(Fork::Hegota, VOUCH),
        "VCH-001 0xa5 is not VOUCH from Hegota on only"
    );
    const RUNNER: Address = Address::repeat_byte(0xC1);
    // VOUCH(1, 2); SSTORE(0, 1)
    let runner = [0x60, 0x02, 0x60, 0x01, VOUCH, 0x60, 0x01, 0x5F, 0x55, 0x00];
    for (fork, runs) in [(Fork::Amsterdam, false), (Fork::Hegota, true)] {
        let mut db = state(&[
            (ORIGIN, Seed::funded()),
            (RUNNER, Seed::with_code(runner.to_vec())),
        ]);
        run_plain_at(
            &mut db,
            fork,
            ORIGIN,
            TxKind::Call(RUNNER),
            Bytes::new(),
            true,
        )
        .expect("a valid transaction");
        assert_eq!(
            slot(&db, RUNNER, H256::zero()) == U256::one(),
            runs,
            "VCH-001 VOUCH at {fork:?}"
        );
    }

    // VOUCH costs 100, the same every time, and halts on fewer than two stack items
    // and in a static call. It does not touch transient storage: TLOAD reads zero.
    const ONE: Address = Address::repeat_byte(0xC2);
    const TWO: Address = Address::repeat_byte(0xC3);
    const UNDER: Address = Address::repeat_byte(0xC4);
    const READER: Address = Address::repeat_byte(0xC5);
    let none = [0u8; 128];
    let probe = Probe::default()
        .call(CALL, 6 + 100, 0, ONE, &none, 0, STOP)
        .call(CALL, 6 + 99, 0, ONE, &none, 0, STOP)
        .call(CALL, 12 + 200, 0, TWO, &none, 0, STOP)
        .call(CALL, 12 + 199, 0, TWO, &none, 0, STOP)
        .call(CALL, 100_000, 0, UNDER, &none, 0, STOP)
        .call(STATICCALL, 100_000, 0, ONE, &none, 0, STOP)
        .call(CALL, 400_000, 0, READER, &none, 0, STOP)
        .code();
    let vouch_once = [0x60, 0x02, 0x60, 0x01, VOUCH, 0x00];
    let vouch_twice = [
        0x60, 0x02, 0x60, 0x01, VOUCH, 0x60, 0x02, 0x60, 0x01, VOUCH, 0x00,
    ];
    // VOUCH(1, 7); SSTORE(0, TLOAD(1) + 1)
    let reader = [
        0x60, 0x07, 0x60, 0x01, VOUCH, 0x60, 0x01, TLOAD, 0x60, 0x01, 0x01, 0x5F, 0x55, 0x00,
    ];
    let db = run_plain_probe(
        probe,
        &[
            (ONE, Seed::with_code(vouch_once.to_vec())),
            (TWO, Seed::with_code(vouch_twice.to_vec())),
            (UNDER, Seed::with_code(vec![0x60, 0x01, VOUCH, 0x00])),
            (READER, Seed::with_code(reader.to_vec())),
        ],
    );
    let calls: Vec<U256> = (0..7).map(|n| call_result(&db, PROBE, n)).collect();
    assert_eq!(
        calls[..4],
        [U256::one(), U256::zero(), U256::one(), U256::zero()],
        "VCH-001 VOUCH does not cost 100 gas each time"
    );
    assert_eq!(
        calls[4..6],
        [U256::zero(), U256::zero()],
        "VCH-001 VOUCH ran on one stack item or in a static call"
    );
    assert_eq!(
        (calls[6], slot(&db, READER, H256::zero())),
        (U256::one(), U256::one()),
        "VCH-001 TLOAD read the vouch storage"
    );

    // The executing account is the one SSTORE and TSTORE write: the vouch is the
    // signer's when it runs the vouching code itself, through DELEGATECALL or
    // CALLCODE, or through an ECDSA-disabled EIP-7702 delegation.
    let (secret, signer) = secp_key(0x85);
    let vouched = input(&secret, [0x55; 32]);
    for (code, how) in [
        (store_code(VOUCH), "its own code"),
        (forwarding_code(DELEGATECALL, VOUCHER), "DELEGATECALL"),
        (forwarding_code(CALLCODE, VOUCHER), "CALLCODE"),
        (
            ecdsa_disabled_indicator(VOUCHER),
            "an ECDSA-disabled delegation",
        ),
    ] {
        let probe = Probe::default()
            .vouch(signer, &vouched, 1)
            .recover(&vouched, WARM_RECOVERY)
            .code();
        let mut db = run_plain_probe(
            probe,
            &[
                (signer, Seed::with_code(code)),
                (VOUCHER, Seed::with_code(store_code(VOUCH))),
            ],
        );
        assert_eq!(
            recovery(&db, PROBE, 0),
            returned(signer),
            "VCH-001 a vouch made through {how} is not the signer's"
        );
        let bal = bal(&mut db);
        for address in [signer, VOUCHER] {
            if let Some(entry) = bal.accounts().iter().find(|a| a.address == address) {
                assert!(
                    entry.storage_reads.is_empty() && entry.storage_changes.is_empty(),
                    "VCH-001 VOUCH was recorded as a storage access: {entry:?}"
                );
            }
        }
    }

    // A transfer forwarding only the 2,300-gas stipend can vouch; a zero value clears
    // the vouch; a static call cannot vouch.
    let probe = Probe::default()
        .call(CALL, 0, 1, signer, &vouched, 1, STOP)
        .recover(&vouched, WARM_RECOVERY)
        .vouch(signer, &vouched, 0)
        .recover(&vouched, WARM_RECOVERY)
        .call(STATICCALL, 200_000, 0, signer, &vouched, 1, STOP)
        .recover(&vouched, WARM_RECOVERY)
        .code();
    let db = run_plain_probe(probe, &[(signer, Seed::with_code(store_code(VOUCH)))]);
    assert_eq!(
        (call_result(&db, PROBE, 0), recovery(&db, PROBE, 0)),
        (U256::one(), returned(signer)),
        "VCH-001 VOUCH did not fit the call stipend"
    );
    assert_eq!(
        recovery(&db, PROBE, 1),
        withheld(),
        "VCH-001 a zero value did not clear the vouch"
    );
    assert_eq!(
        (call_result(&db, PROBE, 2), recovery(&db, PROBE, 2)),
        (U256::zero(), withheld()),
        "VCH-001 VOUCH wrote in a static call"
    );

    // Read back from the substate: init code vouches for the account it creates, and
    // a library run through DELEGATECALL for its caller, never for itself.
    let key = U256::from(0x4B);
    let created = create_address(ORIGIN, 0);
    let initcode = Bytes::from_static(&[0x60, 0x07, 0x60, 0x4B, VOUCH, 0x00]);
    assert_eq!(
        vouches_after(
            &[],
            TxKind::Create,
            initcode,
            &[(created, key), (ORIGIN, key)]
        ),
        [U256::from(7), U256::zero()],
        "VCH-001 init code did not vouch for the account it creates"
    );
    const CALLER: Address = Address::repeat_byte(0xC6);
    const LIBRARY: Address = Address::repeat_byte(0xC7);
    assert_eq!(
        vouches_after(
            &[
                (
                    CALLER,
                    Seed::with_code(forwarding_code(DELEGATECALL, LIBRARY))
                ),
                (
                    LIBRARY,
                    Seed::with_code(vec![0x60, 0x09, 0x60, 0x4B, VOUCH, 0x00])
                ),
            ],
            TxKind::Call(CALLER),
            Bytes::new(),
            &[(CALLER, key), (LIBRARY, key)],
        ),
        [U256::from(9), U256::zero()],
        "VCH-001 a library run through DELEGATECALL vouched for itself"
    );

    // A VERIFY frame is static and a proof frame's verifier runs in the pure
    // context: VOUCH halts in both, and the transaction is invalid.
    let vouching_approval = [&[0x60, 0x01, 0x60, 0x01, VOUCH][..], &approve_code(3)].concat();
    let tx = frame_tx(SENDER, vec![verify(None, 3)]);
    for (code, valid) in [(approve_code(3).to_vec(), true), (vouching_approval, false)] {
        let mut db = state(&[(SENDER, Seed::with_code(code))]);
        assert_eq!(
            run(&mut db, &tx).is_ok(),
            valid,
            "VCH-001 VOUCH in a VERIFY frame"
        );
    }
    let proving = claim(H256::from(SENDER).as_bytes(), &[0u8; 32]);
    let tx = frame_tx(
        SENDER,
        vec![
            proof_frame(CONTRACT_VERIFIER, &proving, &[], 50_000),
            verify(None, 3),
        ],
    );
    for (verifier, valid) in [
        (vec![0x00], true),
        (vec![0x60, 0x01, 0x60, 0x01, VOUCH, 0x00], false),
    ] {
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (CONTRACT_VERIFIER, Seed::with_code(verifier)),
        ]);
        assert_eq!(
            run(&mut db, &tx).is_ok(),
            valid,
            "VCH-001 VOUCH in a proof frame's verifier"
        );
    }
}

#[test]
fn vouch_storage_lasts_the_transaction_and_rolls_back() {
    let (secret, signer) = secp_key(0x86);
    let [a, b, c, d] = [0x61u8, 0x62, 0x63, 0x64].map(|n| input(&secret, [n; 32]));
    let signer_seed = || (signer, Seed::with_code(store_code(VOUCH)));

    // A call that reverts or halts drops the vouches it made and restores those it
    // cleared, and so does a caller that reverts after its callee returned.
    let probe = Probe::default()
        .call(CALL, 200_000, 0, signer, &a, 1, REVERT)
        .call(CALL, 200_000, 0, signer, &b, 1, HALT)
        .vouch(signer, &c, 1)
        .call(CALL, 200_000, 0, signer, &c, 0, REVERT)
        .call(CALL, 400_000, 0, WRAPPER, &d, 1, STOP)
        .recover(&a, WARM_RECOVERY)
        .recover(&b, WARM_RECOVERY)
        .recover(&c, WARM_RECOVERY)
        .recover(&d, WARM_RECOVERY)
        .code();
    let db = run_plain_probe(
        probe,
        &[
            signer_seed(),
            (WRAPPER, Seed::with_code(reverting_wrapper(signer))),
        ],
    );
    assert_eq!(
        recovery(&db, PROBE, 0),
        withheld(),
        "VCH-002 a reverted call kept its vouch"
    );
    assert_eq!(
        recovery(&db, PROBE, 1),
        withheld(),
        "VCH-002 a halted call kept its vouch"
    );
    assert_eq!(
        recovery(&db, PROBE, 2),
        returned(signer),
        "VCH-002 a reverted call's clear removed an earlier vouch"
    );
    assert_eq!(
        recovery(&db, PROBE, 3),
        withheld(),
        "VCH-002 a vouch outlived the revert of its caller"
    );

    // Across the frames of a frame transaction the vouch storage lasts, while frames
    // that revert or halt and an unrolled atomic batch restore it: the vouch of the
    // first frame, which each of them clears, is back after them, and the vouches
    // they made are gone.
    const SETTER: Address = Address::repeat_byte(0xD1);
    const REVERTER: Address = Address::repeat_byte(0xD2);
    const HALTER: Address = Address::repeat_byte(0xD3);
    const BATCHED: Address = Address::repeat_byte(0xD4);
    const FAILER: Address = Address::repeat_byte(0xD5);
    const CHECKER: Address = Address::repeat_byte(0xD6);
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 3),
            default_frame(Some(SETTER), Bytes::new()),
            default_frame(Some(REVERTER), Bytes::new()),
            default_frame(Some(HALTER), Bytes::new()),
            frame(
                FrameMode::Default,
                ATOMIC_BATCH_FLAG,
                Some(BATCHED),
                Bytes::new(),
                500_000,
                2_000_000,
            ),
            default_frame(Some(FAILER), Bytes::new()),
            default_frame(Some(CHECKER), Bytes::new()),
        ],
    );
    let clear_and_vouch = |other: &[u8; 128]| {
        Probe::default()
            .vouch(signer, &a, 0)
            .vouch(signer, other, 1)
    };
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        signer_seed(),
        (
            SETTER,
            Seed::with_code(Probe::default().vouch(signer, &a, 1).code()),
        ),
        (
            REVERTER,
            Seed::with_code(clear_and_vouch(&b).end(&[0x5F, 0x5F, 0xFD])),
        ),
        (HALTER, Seed::with_code(clear_and_vouch(&c).end(&[0xFE]))),
        (BATCHED, Seed::with_code(clear_and_vouch(&d).code())),
        (FAILER, Seed::with_code(vec![0x5F, 0x5F, 0xFD])),
        (
            CHECKER,
            Seed::with_code(
                Probe::default()
                    .recover(&a, ANY_RECOVERY)
                    .recover(&b, ANY_RECOVERY)
                    .recover(&c, ANY_RECOVERY)
                    .recover(&d, ANY_RECOVERY)
                    .code(),
            ),
        ),
    ]);
    let report = run(&mut db, &tx).expect("a valid transaction");
    let statuses: Vec<u8> = (1..=6).map(|index| receipt(&report, index).0).collect();
    assert_eq!(statuses, [1, 0, 0, 1, 0, 1], "the frames ran as planned");
    assert_eq!(
        recovery(&db, CHECKER, 0),
        returned(signer),
        "VCH-002 a vouch did not last into a later frame, or a failed frame or an unrolled batch did not restore it"
    );
    assert_eq!(
        (recovery(&db, CHECKER, 1), recovery(&db, CHECKER, 2)),
        (withheld(), withheld()),
        "VCH-002 a frame that reverted or halted kept its vouch"
    );
    assert_eq!(
        recovery(&db, CHECKER, 3),
        withheld(),
        "VCH-002 an unrolled batch kept its vouch"
    );

    // Nothing outlives its transaction, even through the pool block execution
    // draws every transaction's substate from: a vouch made by a transaction run
    // with execute_fresh or execute, or by a frame transaction, is gone in the next.
    const LEFT: Address = Address::repeat_byte(0xE1);
    let checkers = [0xE2u8, 0xE3, 0xE4].map(Address::repeat_byte);
    let mut seeds = vec![
        (ORIGIN, Seed::funded()),
        (SENDER, Seed::with_code(approve_code(3))),
        signer_seed(),
        (
            LEFT,
            Seed::with_code(
                Probe::default()
                    .vouch(signer, &a, 1)
                    .recover(&a, ANY_RECOVERY)
                    .code(),
            ),
        ),
    ];
    for checker in checkers {
        seeds.push((
            checker,
            Seed::with_code(Probe::default().recover(&a, ANY_RECOVERY).code()),
        ));
    }
    let mut db = state(&seeds);
    let mut scratch = VmScratch::new();
    for (index, how) in ["execute_fresh", "execute", "a frame transaction"]
        .into_iter()
        .enumerate()
    {
        let report = match index {
            0 | 1 => run_plain_pooled(
                &mut db,
                &mut scratch,
                ORIGIN,
                TxKind::Call(LEFT),
                Bytes::new(),
                index == 0,
            ),
            _ => run_pooled(
                &mut db,
                &mut scratch,
                &frame_tx(
                    SENDER,
                    vec![verify(None, 3), default_frame(Some(LEFT), Bytes::new())],
                ),
            ),
        }
        .expect("a valid transaction");
        assert!(report.is_success(), "{report:?}");
        assert_eq!(
            recovery(&db, LEFT, 0),
            returned(signer),
            "the vouch was made in its own transaction"
        );
        run_plain_pooled(
            &mut db,
            &mut scratch,
            ORIGIN,
            TxKind::Call(checkers[index]),
            Bytes::new(),
            true,
        )
        .expect("a valid transaction");
        assert_eq!(
            recovery(&db, checkers[index], 0),
            withheld(),
            "VCH-002 a vouch made by {how} leaked into the next transaction"
        );
    }
}

/// EIP-8565 `VOUCH_GAS`, which the vouch operation charges.
const VOUCH_GAS: u64 = 100;

/// The storage words of a keyed account holding the secp256k1 key of `account`.
fn own_secp_key_words(account: Address) -> Vec<(H256, U256)> {
    key_storage_words(FRAME_TX_SECP256K1_VERIFIER, H256::from(account).as_bytes())
        .expect("a 32-byte key")
        .into_iter()
        .enumerate()
        .map(|(index, word)| {
            (
                key_slot(index as u64),
                U256::from_big_endian(word.as_bytes()),
            )
        })
        .collect()
}

/// The data of a vouch operation setting the vouch for `input` to `value`:
/// `VOUCH_SELECTOR || keccak256(input) || value`.
fn vouch_data(input: &[u8; 128], value: u64) -> Bytes {
    Bytes::from(
        [
            &[VOUCH_SELECTOR][..],
            keccak(input).as_bytes(),
            H256::from_low_u64_be(value).as_bytes(),
        ]
        .concat(),
    )
}

#[test]
fn the_vouch_operation_writes_the_senders_vouch_storage() {
    // A keyed account whose key is its own secp256k1 key: its ECDSA key is off, so
    // `ecrecover` withholds its signatures unless it vouches for them.
    let (secret, sender) = secp_key(0x88);
    let [a, b, c] = [0x71u8, 0x72, 0x73].map(|n| input(&secret, [n; 32]));
    const FAILER: Address = Address::repeat_byte(0xD5);
    const CHECKER: Address = Address::repeat_byte(0xD6);
    // The sender is warm and the VERIFY frame warmed its two key words.
    let operation = WARM + 2 * WARM + VOUCH_GAS;
    let mut tx = frame_tx(
        sender,
        vec![
            secp_proof(sender),
            verify(None, 3),
            // 2: vouch for `a`.
            sender_frame(None, vouch_data(&a, 1)),
            // 3, 4: vouch for `b` in a batch whose next frame fails.
            frame(
                FrameMode::Sender,
                ATOMIC_BATCH_FLAG,
                None,
                vouch_data(&b, 1),
                500_000,
                0,
            ),
            default_frame(Some(FAILER), Bytes::new()),
            // 5, 6: vouch for `c`, then clear it.
            sender_frame(None, vouch_data(&c, 1)),
            sender_frame(None, vouch_data(&c, 0)),
            // 7: one byte short.
            sender_frame(None, vouch_data(&b, 1).slice(..64)),
            // 8: one gas short of VOUCH_GAS.
            frame(
                FrameMode::Sender,
                0,
                None,
                vouch_data(&b, 1),
                operation - 1,
                0,
            ),
            default_frame(Some(CHECKER), Bytes::new()),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut keyed = Seed::with_code(ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
    for (slot, value) in own_secp_key_words(sender) {
        keyed = keyed.slot(slot, value);
    }
    let mut db = state(&[
        (sender, keyed),
        (FAILER, Seed::with_code(vec![0x5F, 0x5F, 0xFD])),
        (
            CHECKER,
            Seed::with_code(
                Probe::default()
                    .recover(&a, ANY_RECOVERY)
                    .recover(&b, ANY_RECOVERY)
                    .recover(&c, ANY_RECOVERY)
                    .code(),
            ),
        ),
    ]);
    let report = run(&mut db, &tx).expect("a valid transaction");
    assert_eq!(
        receipt(&report, 2),
        (1, operation, 0),
        "VCH-003 the vouch operation is the sender's access, its key reads and VOUCH_GAS, and no state gas"
    );
    assert_eq!(
        receipt(&report, 3),
        (1, operation, 0),
        "the batched vouch ran"
    );
    assert_eq!(receipt(&report, 4).0, 0, "the batch failed");
    assert_eq!(
        receipt(&report, 6),
        (1, operation, 0),
        "VCH-003 clearing a vouch is charged as setting one, with no refund"
    );
    assert_eq!(
        receipt(&report, 7),
        (0, WARM, 0),
        "VCH-003 data of another length did not revert before the key reads"
    );
    assert_eq!(
        receipt(&report, 8),
        (0, operation - 1, 0),
        "VCH-003 the operation did not halt one gas short of VOUCH_GAS"
    );
    assert_eq!(
        recovery(&db, CHECKER, 0),
        returned(sender),
        "VCH-003 the vouch did not last into a later frame"
    );
    assert_eq!(
        recovery(&db, CHECKER, 1),
        withheld(),
        "VCH-003 an unrolled batch or a halted operation kept its vouch"
    );
    assert_eq!(
        recovery(&db, CHECKER, 2),
        withheld(),
        "VCH-003 a zero value did not clear the vouch"
    );
    // The operation reads only the sender's key words and records nothing else of
    // the sender's storage in the block access list.
    let bal = bal(&mut db);
    let changes = bal
        .accounts()
        .iter()
        .find(|changes| changes.address == sender)
        .expect("the sender is in the block access list");
    let mut slots = changes.storage_reads.clone();
    slots.extend(changes.storage_changes.iter().map(|change| change.slot));
    slots.sort();
    assert_eq!(
        slots,
        [
            U256::from_big_endian(key_slot(0).as_bytes()),
            U256::from_big_endian(key_slot(1).as_bytes())
        ],
        "VCH-003 the operation touched storage beyond the sender's key"
    );

    // An account without code runs the default code too, without key reads.
    let (other_secret, other) = secp_key(0x89);
    let mut tx = frame_tx(
        other,
        vec![
            secp_proof(other),
            verify(None, 3),
            sender_frame(None, vouch_data(&a, 1)),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![other_secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(other, Seed::funded())]);
    let report = run(&mut db, &tx).expect("a valid transaction");
    assert_eq!(receipt(&report, 2), (1, WARM + VOUCH_GAS, 0));
}

#[test]
fn the_vouch_operation_requires_a_proof_of_the_senders_key() {
    // The sender approves through its wallet, which then stores the secp256k1 key
    // of `victim` as the sender's key and moves the sender to the default code.
    // The vouch operation that follows must prove that key.
    let (victim_secret, victim) = secp_key(0x8A);
    let signed_input = input(&victim_secret, [0x74; 32]);
    const WALLET: Address = Address::repeat_byte(0x3A);
    let words = own_secp_key_words(victim);
    // Empty data: APPROVE(0, 0, 3). Otherwise: store the victim's key words, then
    // SETSELFDELEGATE(DEFAULT_ACCOUNT).
    let mut wallet = vec![0x36, 0x15, 0x60, 0x00, 0x57];
    for (slot, value) in &words {
        wallet.extend_from_slice(&push32(*value));
        wallet.extend_from_slice(&push32(U256::from_big_endian(slot.as_bytes())));
        wallet.push(0x55);
    }
    wallet.extend_from_slice(&setselfdelegate_code(DEFAULT_ACCOUNT));
    let approve_at = u8::try_from(wallet.len()).expect("short code");
    wallet.extend_from_slice(&[0x5B, 0x60, 0x03, 0x5F, 0x5F, 0xAA]);
    wallet[3] = approve_at;

    let run_vouch = |with_victim_proof: bool| {
        let mut frames = Vec::new();
        if with_victim_proof {
            frames.push(secp_proof(victim));
        }
        frames.extend([
            verify(None, 3),
            sender_frame(None, Bytes::from_static(&[0xFF])),
            sender_frame(None, vouch_data(&signed_input, 1)),
        ]);
        let mut tx = frame_tx(SENDER, frames);
        sign(
            &mut tx,
            &Signers {
                secp: vec![victim_secret],
                lean: vec![],
            },
        );
        let mut db = state(&[
            (SENDER, Seed::with_code(ecdsa_disabled_indicator(WALLET))),
            (WALLET, Seed::with_code(wallet.clone())),
        ]);
        let report = run(&mut db, &tx).expect("a valid transaction");
        let last = tx.frames.len() - 1;
        assert_eq!(receipt(&report, last - 1).0, 1, "the wallet switched");
        assert_eq!(code(&db, SENDER), ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
        receipt(&report, last)
    };
    // The wallet wrote both key words, so the operation reads them warm.
    assert_eq!(
        run_vouch(false),
        (0, WARM + 2 * WARM, 0),
        "VCH-004 a vouch was written without a proof of the sender's key"
    );
    assert_eq!(run_vouch(true), (1, WARM + 2 * WARM + VOUCH_GAS, 0));
}
