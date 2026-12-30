//! Where SSTORE, the CALL family and SELFDESTRUCT read state relative to their checks, on a
//! pre-state that records every read that reaches it: under BPO2
//! (`bpo2/vm/instructions/storage.py`, `system.py`) they read before their gas and static checks,
//! under Amsterdam the static check and the state-independent `check_gas` come first. The witness
//! holds exactly the reads the spec makes, so a guest that read elsewhere would accept a witness
//! the spec rejects, or reject one it accepts. Each test names the check its frame fails and the
//! reads that must reach the pre-state before it.

use std::cell::RefCell;
use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::code::Code;
use evm::execution::{BlockEnv, TxEnv, TxHost};
use evm::fork::{Amsterdam, Bpo2, Fork};
use evm::gas::GasMeter;
use evm::interpreter::{Exception, Frame, Halt, Message, Pool};
use evm::logs::Logs;
use evm::state::{Account, State, StateError, StateSource};
use evm::transaction::CheckedList;
use primitives::{Address, B256, U256};

/// A read that reached the pre-state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    Account(Address),
    Storage(Address, B256),
    Code(B256),
}

#[derive(Default)]
struct World {
    accounts: BTreeMap<Address, Account>,
    codes: BTreeMap<B256, Vec<u8>>,
}

impl World {
    fn with(mut self, address: Address, balance: u64, code: &[u8]) -> Self {
        let code_hash = HostCrypto.keccak256(code);
        self.codes.insert(code_hash, code.to_vec());
        self.accounts.insert(
            address,
            Account {
                nonce: U256::ONE,
                balance: U256::from_u64(balance),
                code_hash,
            },
        );
        self
    }
}

/// The world as a pre-state that logs each read reaching it.
struct Recording<'w> {
    world: &'w World,
    reads: RefCell<Vec<Read>>,
}

impl<'w> StateSource<'w> for Recording<'w> {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        self.reads.borrow_mut().push(Read::Account(*address));
        Ok(self.world.accounts.get(address).copied())
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        _: &C,
    ) -> Result<U256, StateError> {
        self.reads.borrow_mut().push(Read::Storage(*address, *key));
        Ok(U256::ONE)
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'w [u8], StateError> {
        self.reads.borrow_mut().push(Read::Code(*code_hash));
        self.world
            .codes
            .get(code_hash)
            .map(Vec::as_slice)
            .ok_or(StateError::MissingCode)
    }
}

const CONTRACT: Address = Address([0xc0; 20]);
const TARGET: Address = Address([0x7a; 20]);
const DELEGATED: Address = Address([0xd1; 20]);
const DELEGATE: Address = Address([0xde; 20]);
const BENEFICIARY: Address = Address([0xbe; 20]);

const STATIC: Halt = Halt::Exception(Exception::WriteInStaticContext);
const OUT_OF_GAS: Halt = Halt::Exception(Exception::OutOfGas);

fn world() -> World {
    let mut indicator = vec![0xef, 0x01, 0x00];
    indicator.extend_from_slice(&DELEGATE.0);
    World::default()
        .with(CONTRACT, 1_000, &[])
        .with(TARGET, 0, &[0x00])
        .with(DELEGATED, 0, &indicator)
        .with(DELEGATE, 0, &[0x5b, 0x00])
}

fn code_hash(world: &World, address: &Address) -> B256 {
    world.accounts[address].code_hash
}

/// `code` run at `CONTRACT` under `F` with `gas`, in a static frame or not, after the frame's
/// own account was read (a running frame's always was): how it halted and the reads that
/// reached the pre-state while it ran.
fn run<F: Fork>(world: &World, code: &[u8], gas: u64, is_static: bool) -> (Halt, Vec<Read>) {
    let source = Recording {
        world,
        reads: RefCell::new(Vec::new()),
    };
    let mut state = State::new(source, 16, 16);
    state.begin_transaction();
    state.account(&CONTRACT, &HostCrypto).unwrap();
    state.source().reads.borrow_mut().clear();
    let block = BlockEnv {
        chain_id: U256::ONE,
        coinbase: Address::ZERO,
        number: 1,
        timestamp: 1,
        prev_randao: B256::ZERO,
        gas_limit: 30_000_000,
        base_fee_per_gas: U256::ONE,
        excess_blob_gas: 0,
        blob_base_fee: Some(U256::ONE),
        slot_number: 0,
        block_hashes: &[],
    };
    let tx = TxEnv {
        origin: Address::ZERO,
        gas_price: U256::ONE,
        blob_hashes: CheckedList::EMPTY,
        precompiles_warm: true,
    };
    let code = Code::new(code);
    let mut pool = Pool::default();
    let message = Message {
        caller: Address::ZERO,
        target: CONTRACT,
        value: U256::ZERO,
        data: &[],
        is_static,
    };
    let mut frame = Frame::for_message(&code, GasMeter::new(gas, 0), message, pool.take());
    let mut logs = Logs::new();
    let halt = frame.run_with::<F, _>(&mut TxHost {
        state: &mut state,
        crypto: &HostCrypto,
        block: &block,
        tx: &tx,
        logs: &mut logs,
        precompile_output: None,
    });
    let reads = state.source().reads.borrow().clone();
    (halt, reads)
}

fn push20(code: &mut Vec<u8>, address: &Address) {
    code.push(0x73);
    code.extend_from_slice(&address.0);
}

/// `PUSH1 2 PUSH1 0 SSTORE`: 6 gas before the SSTORE, which moves slot 0 (1 in the pre-state)
/// away from its original value.
const SSTORE: [u8; 5] = [0x60, 0x02, 0x60, 0x00, 0x55];

/// A call of opcode `op` to `to`, forwarding all gas, with `value` for CALL and CALLCODE and
/// an output range of `out_size` bytes: 7 pushes (21 gas) before the call, 6 for DELEGATECALL
/// and STATICCALL.
fn call(op: u8, to: &Address, value: u8, out_size: u32) -> Vec<u8> {
    let mut code = vec![0x63];
    code.extend_from_slice(&out_size.to_be_bytes());
    code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x60, 0x00]);
    if matches!(op, 0xf1 | 0xf2) {
        code.extend_from_slice(&[0x60, value]);
    }
    push20(&mut code, to);
    code.extend_from_slice(&[0x61, 0xff, 0xff, op]);
    code
}

/// The gas the pushes of [`call`] take.
fn pushes(op: u8) -> u64 {
    if matches!(op, 0xf1 | 0xf2) { 21 } else { 18 }
}

/// `PUSH20 beneficiary SELFDESTRUCT`: 3 gas before the SELFDESTRUCT.
fn selfdestruct(beneficiary: &Address) -> Vec<u8> {
    let mut code = Vec::new();
    push20(&mut code, beneficiary);
    code.push(0xff);
    code
}

fn slot_zero() -> Read {
    Read::Storage(CONTRACT, B256::ZERO)
}

#[test]
fn read_order_bpo2_sstore_in_a_static_frame_reads_the_slot_before_failing() {
    // Static check last: the original and current values are read first (one read of the
    // slot), then the charge, then the static check fails.
    let world = world();
    let (halt, reads) = run::<Bpo2>(&world, &SSTORE, 100_000, true);
    assert_eq!((halt, reads), (STATIC, vec![slot_zero()]));
}

#[test]
fn read_order_bpo2_sstore_above_the_stipend_that_cannot_pay_reads_the_slot() {
    // 2,400 gas passes the sentry (more than 2,300) but not a cold write's 2,100 + 2,900.
    let world = world();
    let (halt, reads) = run::<Bpo2>(&world, &SSTORE, 6 + 2_400, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![slot_zero()]));
}

#[test]
fn read_order_bpo2_sstore_within_the_stipend_reads_nothing() {
    let world = world();
    let (halt, reads) = run::<Bpo2>(&world, &SSTORE, 6 + 2_300, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]));
}

#[test]
fn read_order_amsterdam_sstore_within_the_stipend_reads_nothing() {
    let world = world();
    let (halt, reads) = run::<Amsterdam>(&world, &SSTORE, 6 + 2_300, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]));
}

#[test]
fn read_order_amsterdam_sstore_in_a_static_frame_reads_nothing() {
    let world = world();
    let (halt, reads) = run::<Amsterdam>(&world, &SSTORE, 100_000, true);
    assert_eq!((halt, reads), (STATIC, vec![]));
}

#[test]
fn read_order_bpo2_call_with_value_in_a_static_frame_reads_the_target_first() {
    // The target's account and code are read (`access_delegation`), the charge passes, and
    // only then does the static check fail.
    let world = world();
    let code = call(0xf1, &TARGET, 1, 0);
    let (halt, reads) = run::<Bpo2>(&world, &code, 100_000, true);
    let expected = vec![
        Read::Account(TARGET),
        Read::Code(code_hash(&world, &TARGET)),
    ];
    assert_eq!((halt, reads), (STATIC, expected));
}

#[test]
fn read_order_amsterdam_call_with_value_in_a_static_frame_reads_nothing() {
    let world = world();
    let code = call(0xf1, &TARGET, 1, 0);
    let (halt, reads) = run::<Amsterdam>(&world, &code, 100_000, true);
    assert_eq!((halt, reads), (STATIC, vec![]));
}

#[test]
fn read_order_bpo2_selfdestruct_in_a_static_frame_reads_the_beneficiary_first() {
    // An absent beneficiary: it is read, and the originator's balance, already loaded, is
    // checked before the charge; the static check comes after.
    let world = world();
    let (halt, reads) = run::<Bpo2>(&world, &selfdestruct(&BENEFICIARY), 100_000, true);
    assert_eq!((halt, reads), (STATIC, vec![Read::Account(BENEFICIARY)]));
}

#[test]
fn read_order_amsterdam_selfdestruct_in_a_static_frame_reads_nothing() {
    let world = world();
    let (halt, reads) = run::<Amsterdam>(&world, &selfdestruct(&BENEFICIARY), 100_000, true);
    assert_eq!((halt, reads), (STATIC, vec![]));
}

#[test]
fn read_order_bpo2_selfdestruct_that_cannot_pay_reads_the_beneficiary() {
    // 4,000 gas is short of SELFDESTRUCT's 5,000.
    let world = world();
    let (halt, reads) = run::<Bpo2>(&world, &selfdestruct(&BENEFICIARY), 3 + 4_000, false);
    assert_eq!(
        (halt, reads),
        (OUT_OF_GAS, vec![Read::Account(BENEFICIARY)])
    );
}

#[test]
fn read_order_bpo2_a_frame_in_debt_reads_nothing_at_sstore_a_call_or_selfdestruct() {
    // One gas short of the pushes before the opcode: the spec halts at the last push, so the
    // opcode, which under BPO2 reads before it checks its gas, never runs.
    let world = world();
    let (halt, reads) = run::<Bpo2>(&world, &SSTORE, 6 - 1, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]));
    for op in [0xf1, 0xf2, 0xf4, 0xfa] {
        let code = call(op, &TARGET, 0, 0);
        let (halt, reads) = run::<Bpo2>(&world, &code, pushes(op) - 1, false);
        assert_eq!((halt, reads), (OUT_OF_GAS, vec![]), "{op:#04x}");
    }
    let (halt, reads) = run::<Bpo2>(&world, &selfdestruct(&BENEFICIARY), 3 - 1, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]));
}

#[test]
fn read_order_amsterdam_selfdestruct_failing_check_gas_reads_nothing() {
    let world = world();
    let (halt, reads) = run::<Amsterdam>(&world, &selfdestruct(&BENEFICIARY), 3 + 4_000, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]));
}

/// Under BPO2, each call opcode that cannot pay its access reads its target first.
fn bpo2_call_short_of_its_access_reads_the_target(op: u8) {
    let world = world();
    let code = call(op, &TARGET, 0, 0);
    let (halt, reads) = run::<Bpo2>(&world, &code, pushes(op) + 2_000, false);
    let expected = vec![
        Read::Account(TARGET),
        Read::Code(code_hash(&world, &TARGET)),
    ];
    assert_eq!((halt, reads), (OUT_OF_GAS, expected), "{op:#04x}");
}

/// Under Amsterdam, each call opcode's state-independent `check_gas` fails with no read.
fn amsterdam_call_short_of_its_access_reads_nothing(op: u8) {
    let world = world();
    let code = call(op, &TARGET, 0, 0);
    let (halt, reads) = run::<Amsterdam>(&world, &code, pushes(op) + 2_000, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]), "{op:#04x}");
}

#[test]
fn read_order_bpo2_call_short_of_its_access_reads_the_target() {
    bpo2_call_short_of_its_access_reads_the_target(0xf1);
}

#[test]
fn read_order_bpo2_callcode_short_of_its_access_reads_the_target() {
    bpo2_call_short_of_its_access_reads_the_target(0xf2);
}

#[test]
fn read_order_bpo2_delegatecall_short_of_its_access_reads_the_target() {
    bpo2_call_short_of_its_access_reads_the_target(0xf4);
}

#[test]
fn read_order_bpo2_staticcall_short_of_its_access_reads_the_target() {
    bpo2_call_short_of_its_access_reads_the_target(0xfa);
}

#[test]
fn read_order_amsterdam_call_family_failing_check_gas_reads_nothing() {
    for op in [0xf1, 0xf2, 0xf4, 0xfa] {
        amsterdam_call_short_of_its_access_reads_nothing(op);
    }
}

#[test]
fn read_order_bpo2_call_short_of_its_memory_reads_the_target() {
    // An output range of 4 GiB: its expansion is past any gas, which fails at the charge,
    // after the reads.
    let world = world();
    let code = call(0xf1, &TARGET, 0, u32::MAX);
    let (halt, reads) = run::<Bpo2>(&world, &code, 100_000, false);
    let expected = vec![
        Read::Account(TARGET),
        Read::Code(code_hash(&world, &TARGET)),
    ];
    assert_eq!((halt, reads), (OUT_OF_GAS, expected));
}

#[test]
fn read_order_amsterdam_call_short_of_its_memory_reads_nothing() {
    let world = world();
    let code = call(0xf1, &TARGET, 0, u32::MAX);
    let (halt, reads) = run::<Amsterdam>(&world, &code, 100_000, false);
    assert_eq!((halt, reads), (OUT_OF_GAS, vec![]));
}

/// Under BPO2, a call opcode to a delegated account that cannot pay reads the target and then
/// the delegate (`access_delegation`), both before the charge.
fn bpo2_call_to_a_delegated_account_reads_target_and_delegate(op: u8) {
    let world = world();
    let code = call(op, &DELEGATED, 0, 0);
    let (halt, reads) = run::<Bpo2>(&world, &code, pushes(op) + 4_000, false);
    let expected = vec![
        Read::Account(DELEGATED),
        Read::Code(code_hash(&world, &DELEGATED)),
        Read::Account(DELEGATE),
        Read::Code(code_hash(&world, &DELEGATE)),
    ];
    assert_eq!((halt, reads), (OUT_OF_GAS, expected), "{op:#04x}");
}

#[test]
fn read_order_bpo2_call_to_a_delegated_account_reads_target_and_delegate() {
    bpo2_call_to_a_delegated_account_reads_target_and_delegate(0xf1);
}

#[test]
fn read_order_bpo2_delegatecall_to_a_delegated_account_reads_target_and_delegate() {
    bpo2_call_to_a_delegated_account_reads_target_and_delegate(0xf4);
}

/// Under BPO2, a call opcode to a cold delegated account short of the target's cold access
/// reads the target and then the delegate before failing (`cold_call_short_of_gas`).
fn bpo2_call_to_a_delegated_account_short_of_its_access_reads_target_and_delegate(op: u8) {
    let world = world();
    let code = call(op, &DELEGATED, 0, 0);
    let (halt, reads) = run::<Bpo2>(&world, &code, pushes(op) + 2_000, false);
    let expected = vec![
        Read::Account(DELEGATED),
        Read::Code(code_hash(&world, &DELEGATED)),
        Read::Account(DELEGATE),
        Read::Code(code_hash(&world, &DELEGATE)),
    ];
    assert_eq!((halt, reads), (OUT_OF_GAS, expected), "{op:#04x}");
}

#[test]
fn read_order_bpo2_call_family_to_a_delegated_account_short_of_its_access_reads_both() {
    for op in [0xf1, 0xf2, 0xf4, 0xfa] {
        bpo2_call_to_a_delegated_account_short_of_its_access_reads_target_and_delegate(op);
    }
}

#[test]
fn read_order_bpo2_value_call_short_of_its_access_reads_the_target_again_for_liveness() {
    // A CALL that moves value reads its target once more for `is_account_alive`; short of the
    // cold access, both reads leave the overlay without a trace, so both reach the pre-state.
    let world = world();
    let code = call(0xf1, &TARGET, 1, 0);
    let (halt, reads) = run::<Bpo2>(&world, &code, pushes(0xf1) + 2_000, false);
    let expected = vec![
        Read::Account(TARGET),
        Read::Code(code_hash(&world, &TARGET)),
        Read::Account(TARGET),
    ];
    assert_eq!((halt, reads), (OUT_OF_GAS, expected));
}

#[test]
fn read_order_amsterdam_call_failing_the_delegation_check_reads_the_target_only() {
    // 4,000 gas pays the target's cold access (3,000) but not the delegate's on top: the
    // target's code is read to find the delegation, the delegate is not.
    let world = world();
    let code = call(0xf1, &DELEGATED, 0, 0);
    let (halt, reads) = run::<Amsterdam>(&world, &code, pushes(0xf1) + 4_000, false);
    let expected = vec![
        Read::Account(DELEGATED),
        Read::Code(code_hash(&world, &DELEGATED)),
    ];
    assert_eq!((halt, reads), (OUT_OF_GAS, expected));
}

#[test]
fn read_order_the_recording_pre_state_sees_a_successful_call_read_everything() {
    // A control: with gas to spare, Amsterdam's CALL reads its target and its delegate too.
    let world = world();
    let code = call(0xf1, &DELEGATED, 0, 0);
    let (halt, reads) = run::<Amsterdam>(&world, &code, 100_000, false);
    assert_eq!(halt, Halt::Child);
    assert!(reads.contains(&Read::Account(DELEGATE)), "{reads:?}");
    assert_ne!(code_hash(&world, &DELEGATE), KECCAK_EMPTY);
}
