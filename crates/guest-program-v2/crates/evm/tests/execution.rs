//! The transaction layer and the storage opcodes (`fork.py:process_transaction`,
//! `vm/instructions/storage.py`).
//!
//! `data/executed.json` holds state tests of `tests@v21.0.0` in the evm-test layout, selected by
//! the filter the file records: SSTORE refunds and state gas, the reservoir and its spill, EIP-7702
//! authorizations and their rollback, EIP-7708 transfer logs, the refund cap, the blob fee,
//! transient storage, a warm coinbase and a delegation to a precompile. Each runs to the fixture's
//! output in full: post-state root, logs hash and rejected flag.
//!
//! The unit cases check what no fixture output shows: SLOAD and SSTORE read state only after
//! the checks the spec makes first, which the block access list records.

use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::code::Code;
use evm::execution::{BlockEnv, TxEnv, TxHost};
use evm::fork::Amsterdam;
use evm::gas::GasMeter;
use evm::interpreter::{Exception, Frame, Halt, Message, Pool};
use evm::logs::Logs;
use evm::state::{Account, SlotKey, State, StateError, StateSource};
use evm::test_vector::{Outcome, Vector, parse, run};
use evm::transaction::CheckedList;
use primitives::{Address, B256, U256, hex};

struct Fixture {
    name: String,
    input: Vec<u8>,
    expected: Vec<u8>,
}

fn fixtures(text: &str) -> Vec<Fixture> {
    let count: usize = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"count\": "))
        .and_then(|count| count.trim_end_matches(',').parse().ok())
        .expect("a count line");
    let fixtures: Vec<Fixture> = text
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
        .map(|line| {
            let fields: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            assert_eq!(fields.len(), 4, "{line}");
            Fixture {
                name: fields[0].to_string(),
                input: hex::decode(fields[2]).expect("hex input"),
                expected: hex::decode(fields[3]).expect("hex output"),
            }
        })
        .collect();
    assert_eq!(fixtures.len(), count);
    fixtures
}

/// keccak256(rlp([])), the logs hash of an entry that logs nothing.
const NO_LOGS: &str = "1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347";

#[test]
fn executed_state_tests_match_the_fixture_outputs() {
    let mut types = [false; 5];
    let (mut logged, mut executed) = (0, 0);
    for fixture in fixtures(include_str!("data/executed.json")) {
        let outcome = run(&fixture.input, &HostCrypto);
        assert_eq!(
            hex::encode(&outcome.encode()),
            hex::encode(&fixture.expected),
            "{}",
            fixture.name
        );
        let Outcome::State(output) = outcome else {
            panic!("{} did not execute", fixture.name);
        };
        executed += usize::from(!output.rejected);
        logged += usize::from(hex::encode(&output.logs_hash.0) != NO_LOGS);
        let Ok(Vector::StateTest(test)) = parse(&fixture.input) else {
            panic!("{} is not a state test", fixture.name);
        };
        let tx_type = match test.transaction.first() {
            Some(&byte @ 1..=4) => usize::from(byte),
            _ => 0,
        };
        types[tx_type] = true;
    }
    assert_eq!(types, [true; 5], "every transaction type runs");
    assert!(executed >= 30, "{executed} executed");
    assert!(logged >= 5, "{logged} with a transfer log");
}

#[test]
fn no_flip_of_a_transaction_byte_panics() {
    for fixture in fixtures(include_str!("data/executed.json")).iter().take(8) {
        let Ok(Vector::StateTest(test)) = parse(&fixture.input) else {
            panic!("{} is not a state test", fixture.name);
        };
        let start = fixture.input.len() - test.transaction.len().next_multiple_of(8);
        for position in start..start + test.transaction.len() {
            for flip in [0x01u8, 0x80] {
                let mut mutated = fixture.input.clone();
                mutated[position] ^= flip;
                // The layout is unchanged, so the input runs: rejected, executed or blocked.
                let outcome = run(&mutated, &HostCrypto);
                assert!(
                    !matches!(outcome, Outcome::Malformed(_) | Outcome::Frame(_)),
                    "{} byte {position}: {outcome:?}",
                    fixture.name
                );
            }
        }
    }
}

/// A source over maps that counts the storage reads reaching it.
#[derive(Default)]
struct Source {
    accounts: BTreeMap<Address, Account>,
    storage: BTreeMap<SlotKey, U256>,
    storage_reads: usize,
}

impl StateSource<'static> for Source {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.accounts.get(address).copied())
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        _: &C,
    ) -> Result<U256, StateError> {
        self.storage_reads += 1;
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        Ok(self.storage.get(&key).copied().unwrap_or(U256::ZERO))
    }

    fn code(&mut self, _: &B256) -> Result<&'static [u8], StateError> {
        Err(StateError::MissingCode)
    }
}

const CONTRACT: Address = Address([0xc0; 20]);

fn fresh_state() -> State<'static, Source> {
    let mut source = Source::default();
    source.accounts.insert(
        CONTRACT,
        Account {
            nonce: U256::ONE,
            balance: U256::ZERO,
            code_hash: KECCAK_EMPTY,
        },
    );
    source.storage.insert(
        SlotKey {
            address: CONTRACT,
            key: B256::ZERO,
        },
        U256::from_u64(5),
    );
    let mut state = State::new(source, 4, 4);
    state.begin_transaction();
    state
}

/// `code` at `CONTRACT` with `gas` and no reservoir: the halt and the gas used.
fn run_frame(
    state: &mut State<'static, Source>,
    code: &[u8],
    gas: u64,
    is_static: bool,
) -> (Halt, u64) {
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
    let block = BlockEnv {
        chain_id: U256::ONE,
        coinbase: Address::ZERO,
        number: 1,
        timestamp: 0,
        prev_randao: B256::ZERO,
        gas_limit: 30_000_000,
        base_fee_per_gas: U256::ZERO,
        excess_blob_gas: 0,
        blob_base_fee: Some(U256::ONE),
        slot_number: 0,
        block_hashes: &[],
    };
    let tx = TxEnv {
        origin: Address::ZERO,
        gas_price: U256::ZERO,
        blob_hashes: CheckedList::EMPTY,
        precompiles_warm: true,
    };
    let halt = frame.run_with::<Amsterdam, _>(&mut TxHost {
        state,
        crypto: &HostCrypto,
        block: &block,
        tx: &tx,
        logs: &mut Logs::new(),
        precompile_output: None,
    });
    (halt, gas - frame.gas_left())
}

const OUT_OF_GAS: Halt = Halt::Exception(Exception::OutOfGas);

#[test]
fn sload_charges_cold_then_warm_and_reads_after_the_charge() {
    // PUSH1 0, SLOAD, PUSH1 0, SLOAD: 3 + 2,100 + 3 + 100.
    let code = [0x60, 0x00, 0x54, 0x60, 0x00, 0x54];
    let mut state = fresh_state();
    assert_eq!(
        run_frame(&mut state, &code, 10_000, false),
        (Halt::Stop, 2_206)
    );
    assert_eq!(state.source().storage_reads, 1);
    // One gas short of the cold access: the slot is never read.
    let mut state = fresh_state();
    let (halt, _) = run_frame(&mut state, &code[..3], 3 + 2_099, false);
    assert_eq!(halt, OUT_OF_GAS);
    assert_eq!(state.source().storage_reads, 0);
}

#[test]
fn sstore_checks_the_stipend_sentry_before_reading_the_slot() {
    // PUSH1 1, PUSH1 0, SSTORE: a changed non-zero slot, cold: 2,100 + 10,000.
    let code = [0x60, 0x01, 0x60, 0x00, 0x55];
    let mut state = fresh_state();
    assert_eq!(
        run_frame(&mut state, &code, 20_000, false),
        (Halt::Stop, 6 + 12_100)
    );
    assert_eq!(
        state.storage(&CONTRACT, &B256::ZERO, &HostCrypto),
        Ok(U256::ONE)
    );
    // 2,300 gas left at the SSTORE: halted by the sentry, before the read and the warm mark.
    let mut state = fresh_state();
    let (halt, _) = run_frame(&mut state, &code, 6 + 2_300, false);
    assert_eq!(halt, OUT_OF_GAS);
    assert_eq!(state.source().storage_reads, 0);
    assert!(!state.is_slot_warm(&CONTRACT, &B256::ZERO));
}

/// An access whose frame cannot pay a cold one leaves the block as if it never ran, even here,
/// where no revert drops the frame's warm marks: an SSTORE stopped by its stipend sentry, a
/// SLOAD 1 gas short of a cold slot's cost, and a BALANCE, EXTCODESIZE, EXTCODECOPY or
/// EXTCODEHASH 1 gas short of a cold account's, each followed by the commit, give the block
/// access list of a block without them and write nothing; and in the same transaction the slot
/// or address is still cold for the next access, which pays what a first one pays.
#[test]
fn an_access_whose_charge_fails_leaves_the_block_unchanged() {
    fn access_list(state: &mut State<'static, Source>) -> Vec<u8> {
        state.commit_transaction(&HostCrypto).unwrap();
        let mut out = Vec::new();
        state.block_access_list(&mut out).unwrap();
        out
    }
    fn fresh(before: &[u8], op: u8) -> Vec<u8> {
        let mut code = before.to_vec();
        code.push(0x73);
        code.extend_from_slice(&[0xf5; 20]);
        code.push(op);
        code
    }
    let expected = access_list(&mut fresh_state());
    let sload = vec![0x60, 0x77, 0x54];
    // The code, the gas it runs on, and the access run after it.
    let cases = [
        (vec![0x60, 0x01, 0x60, 0x77, 0x55], 6 + 2_300, sload.clone()),
        (sload.clone(), 3 + 2_099, sload),
        (fresh(&[], 0x31), 3 + 2_999, fresh(&[], 0x31)),
        (fresh(&[], 0x3b), 3 + 2_999, fresh(&[], 0x3b)),
        (
            fresh(&[0x5f, 0x5f, 0x5f], 0x3c),
            9 + 2_999,
            fresh(&[0x5f, 0x5f, 0x5f], 0x3c),
        ),
        (fresh(&[], 0x3f), 3 + 2_999, fresh(&[], 0x3f)),
    ];
    for (code, gas, again) in cases {
        let cold = run_frame(&mut fresh_state(), &again, 100_000, false).1;
        let mut state = fresh_state();
        assert_eq!(run_frame(&mut state, &code, gas, false).0, OUT_OF_GAS);
        assert!(state.storage_writes().next().is_none());
        assert_eq!(access_list(&mut state), expected, "{code:02x?}");
        let mut state = fresh_state();
        assert_eq!(run_frame(&mut state, &code, gas, false).0, OUT_OF_GAS);
        assert_eq!(
            run_frame(&mut state, &again, 100_000, false),
            (Halt::Stop, cold),
            "{code:02x?}"
        );
    }
}

#[test]
fn writes_in_a_static_frame_halt_before_popping() {
    let mut state = fresh_state();
    for op in [0x55, 0x5d] {
        // An empty stack: the static check comes first, so it is no underflow.
        assert_eq!(
            run_frame(&mut state, &[op], 1_000, true).0,
            Halt::Exception(Exception::WriteInStaticContext)
        );
    }
    // SLOAD and TLOAD only read.
    assert_eq!(
        run_frame(&mut state, &[0x5f, 0x54, 0x5f, 0x5c], 10_000, true).0,
        Halt::Stop
    );
}

#[test]
fn transient_storage_lasts_one_transaction() {
    // PUSH1 7, PUSH1 1, TSTORE, PUSH1 1, TLOAD, PUSH1 0, SSTORE: 3 + 3 + 100 + 3 + 100 + 3.
    let code = [
        0x60, 0x07, 0x60, 0x01, 0x5d, 0x60, 0x01, 0x5c, 0x60, 0x00, 0x55,
    ];
    let mut state = fresh_state();
    let (halt, gas_used) = run_frame(&mut state, &code, 30_000, false);
    assert_eq!(halt, Halt::Stop);
    assert_eq!(gas_used, 212 + 12_100);
    assert_eq!(
        state.storage(&CONTRACT, &B256::ZERO, &HostCrypto),
        Ok(U256::from_u64(7))
    );
    let mut key = [0u8; 32];
    key[31] = 1;
    assert_eq!(state.transient(&CONTRACT, &B256(key)), U256::from_u64(7));
    state.commit_transaction(&HostCrypto).unwrap();
    state.begin_transaction();
    assert_eq!(state.transient(&CONTRACT, &B256(key)), U256::ZERO);
}
