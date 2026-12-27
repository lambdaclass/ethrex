//! The environment, block, KECCAK256 and LOG opcodes (`vm/instructions/environment.py`,
//! `block.py`, `keccak.py`, `log.py`) on a frame with state: the values each pushes and the gas
//! each charges, as the spec functions named at each test compute them, and the reads the
//! account opcodes make only after their charge, where the block access list records them.

use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::code::Code;
use evm::execution::{BlockEnv, TxEnv, TxHost};
use evm::fork::{Amsterdam, Bpo2, Fork};
use evm::gas::{self, GasMeter};
use evm::interpreter::{Exception, Frame, Halt, Message, Pool, STACK_LIMIT, Word};
use evm::logs::Logs;
use evm::state::{Account, Fatal, State, StateError, StateSource};
use evm::transaction::decode_transaction;
use primitives::{Address, B256, U256, rlp};

/// A source over maps.
#[derive(Default)]
struct Source {
    accounts: BTreeMap<Address, Account>,
    codes: BTreeMap<B256, Vec<u8>>,
}

impl Source {
    fn with(&mut self, address: Address, balance: u64, code: &[u8]) {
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
    }
}

impl<'s> StateSource<'s> for &'s Source {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.accounts.get(address).copied())
    }

    fn storage<C: Crypto>(&mut self, _: &Address, _: &B256, _: &C) -> Result<U256, StateError> {
        Ok(U256::ZERO)
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'s [u8], StateError> {
        let source = *self;
        source
            .codes
            .get(code_hash)
            .map(Vec::as_slice)
            .ok_or(StateError::MissingCode)
    }
}

const CONTRACT: Address = Address([0xc0; 20]);
const CALLER: Address = Address([0xca; 20]);
const ORIGIN: Address = Address([0x0f; 20]);
const COINBASE: Address = Address([0xcb; 20]);
const OTHER: Address = Address([0x07; 20]);
const DELEGATED: Address = Address([0xde; 20]);
const ABSENT: Address = Address([0xab; 20]);

fn block(hashes: &[B256]) -> BlockEnv<'_> {
    BlockEnv {
        chain_id: U256::from_u64(7),
        coinbase: COINBASE,
        number: 300,
        timestamp: 1_000,
        prev_randao: B256([0x5a; 32]),
        gas_limit: 30_000_000,
        base_fee_per_gas: U256::from_u64(9),
        excess_blob_gas: 100_000_000,
        blob_base_fee: gas::blob_base_fee::<Amsterdam>(100_000_000),
        slot_number: 42,
        block_hashes: hashes,
    }
}

/// A blob transaction (`transactions.py:BlobTransaction`) with the versioned hashes
/// `0x01 ‖ 0x11…` and `0x01 ‖ 0x22…`; only its hashes are read here.
fn blob_transaction() -> Vec<u8> {
    let mut first = [0x11u8; 32];
    first[0] = 0x01;
    let mut second = [0x22u8; 32];
    second[0] = 0x01;
    let mut fields = Vec::new();
    for value in [1, 0, 1, 2, 100_000] {
        rlp::write_u64(&mut fields, value);
    }
    rlp::write_bytes(&mut fields, &CONTRACT.0);
    rlp::write_u64(&mut fields, 0);
    rlp::write_bytes(&mut fields, &[]);
    rlp::write_list_header(&mut fields, 0);
    rlp::write_u64(&mut fields, 1);
    rlp::write_list_header(&mut fields, 66);
    rlp::write_bytes(&mut fields, &first);
    rlp::write_bytes(&mut fields, &second);
    for value in [0, 1, 1] {
        rlp::write_u64(&mut fields, value);
    }
    let mut raw = vec![0x03];
    rlp::write_list_header(&mut raw, fields.len());
    raw.extend(fields);
    raw
}

struct Run {
    halt: Halt,
    gas_used: u64,
    stack: Vec<Word>,
    memory: Vec<u8>,
    logs: Vec<(Address, Vec<B256>, Vec<u8>)>,
}

/// A distinct nonzero hash for every index in `0..256`, so the oldest valid ancestor (index 0,
/// age 256) cannot be confused with an out-of-window zero result.
fn ancestor_hash(index: usize) -> B256 {
    let mut bytes = [index as u8; 32];
    bytes[0] = 0x80;
    B256(bytes)
}

/// `code` at `CONTRACT`, called by `CALLER` with `value` and `calldata`, on `state` with
/// `gas`; `is_static` for a static frame.
fn run_on<'s>(
    state: &mut State<'s, &'s Source>,
    code: &[u8],
    calldata: &[u8],
    gas: u64,
    is_static: bool,
) -> Run {
    let raw = blob_transaction();
    let tx = decode_transaction(&raw).unwrap();
    let hashes: Vec<B256> = (0..256).map(ancestor_hash).collect();
    let block = block(&hashes[..]);
    let tx_env = TxEnv {
        origin: ORIGIN,
        gas_price: U256::from_u64(11),
        blob_hashes: tx.blob_versioned_hashes,
        precompiles_warm: true,
    };
    let code = Code::new(code);
    let mut pool = Pool::default();
    let message = Message {
        caller: CALLER,
        target: CONTRACT,
        value: U256::from_u64(0x77),
        data: calldata,
        is_static,
    };
    let mut frame = Frame::for_message(&code, GasMeter::new(gas, 0), message, pool.take());
    let mut logs = Logs::new();
    let halt = frame.run_with::<Amsterdam, _>(&mut TxHost {
        state,
        crypto: &HostCrypto,
        block: &block,
        tx: &tx_env,
        logs: &mut logs,
        precompile_output: None,
    });
    Run {
        halt,
        gas_used: gas - frame.gas_left(),
        stack: frame.stack().to_vec(),
        memory: frame.memory().to_vec(),
        logs: logs
            .iter()
            .map(|log| (log.address, log.topics.to_vec(), log.data.to_vec()))
            .collect(),
    }
}

fn source() -> Source {
    let mut source = Source::default();
    source.with(CONTRACT, 0x1234, &[0x00]);
    source.with(OTHER, 5, &[0x60, 0x01, 0x60, 0x02, 0x01]);
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend([0x07; 20]);
    source.with(DELEGATED, 0, &designator);
    source
}

fn run(code: &[u8], gas: u64) -> Run {
    let source = source();
    let mut state = State::new(&source, 8, 8);
    state.begin_transaction();
    run_on(&mut state, code, &[0xaa, 0xbb, 0xcc], gas, false)
}

fn word(value: u64) -> Word {
    [value, 0, 0, 0]
}

fn address_word(address: &Address) -> Word {
    let mut bytes = [0u8; 32];
    bytes[12..].copy_from_slice(&address.0);
    U256::from_be_bytes(&bytes).0
}

fn push20(address: &Address) -> Vec<u8> {
    let mut code = vec![0x73];
    code.extend(address.0);
    code
}

const OUT_OF_GAS: Halt = Halt::Exception(Exception::OutOfGas);

/// ADDRESS, ORIGIN, CALLER, COINBASE, PREVRANDAO and SELFBALANCE twice each: the second push of
/// each, from the word the frame kept at the first, is the first's.
#[test]
fn the_environment_words_a_frame_keeps_push_the_same_twice() {
    let ops = [0x30, 0x32, 0x33, 0x41, 0x44, 0x47];
    let code: Vec<u8> = ops.iter().flat_map(|&op| [op, op]).collect();
    let run = run(&code, 1_000);
    assert_eq!(run.halt, Halt::Stop);
    let words = [
        address_word(&CONTRACT),
        address_word(&ORIGIN),
        address_word(&CALLER),
        address_word(&COINBASE),
        U256::from_be_bytes(&[0x5a; 32]).0,
        word(0x1234),
    ];
    let expected: Vec<Word> = words.iter().flat_map(|&word| [word, word]).collect();
    assert_eq!(run.stack, expected);
}

#[test]
fn the_pushes_of_the_environment_cost_two_and_push_what_it_holds() {
    let expected: [(u8, Word); 15] = [
        (0x30, address_word(&CONTRACT)),
        (0x32, address_word(&ORIGIN)),
        (0x33, address_word(&CALLER)),
        (0x34, word(0x77)),
        (0x36, word(3)),
        (0x38, word(1)),
        (0x3a, word(11)),
        (0x41, address_word(&COINBASE)),
        (0x42, word(1_000)),
        (0x43, word(300)),
        (0x44, U256::from_be_bytes(&[0x5a; 32]).0),
        (0x45, word(30_000_000)),
        (0x46, word(7)),
        (0x48, word(9)),
        (0x4b, word(42)),
    ];
    for (op, value) in expected {
        let run = run(&[op], 100);
        assert_eq!(run.halt, Halt::Stop, "{op:#04x}");
        assert_eq!(run.gas_used, 2, "{op:#04x}");
        assert_eq!(run.stack, [value], "{op:#04x}");
        // One gas short: the charge comes before the push.
        assert_eq!(run_short(op), OUT_OF_GAS, "{op:#04x}");
    }
    // BLOBBASEFEE: `fake_exponential(1, 100_000_000, 11_684_671)` = 0x1459 (as gas.rs checks).
    let run = run(&[0x4a], 100);
    assert_eq!((run.gas_used, run.stack.clone()), (2, vec![word(0x1459)]));
    // SELFBALANCE: 5 gas, the frame's own balance.
    let run = self::run(&[0x47], 100);
    assert_eq!((run.gas_used, run.stack.clone()), (5, vec![word(0x1234)]));
}

fn run_short(op: u8) -> Halt {
    run(&[op], 1).halt
}

/// `block.py:block_hash`: zero outside the 256 blocks before this one, the ancestor's hash
/// inside, counted back from the parent at the end of `block_hashes`.
#[test]
fn blockhash_reads_the_window_of_256_ancestors() {
    // Block 300 with distinct nonzero hashes standing for blocks 44..299.
    assert_ne!(ancestor_hash(0), B256::ZERO);
    let cases: [(u64, Word); 7] = [
        (299, U256::from_be_bytes(&ancestor_hash(255).0).0),
        (44, U256::from_be_bytes(&ancestor_hash(0).0).0),
        (100, U256::from_be_bytes(&ancestor_hash(56).0).0),
        (43, word(0)),
        (300, word(0)),
        (301, word(0)),
        (0, word(0)),
    ];
    for (number, expected) in cases {
        let mut code = vec![0x61];
        code.extend((number as u16).to_be_bytes());
        code.push(0x40);
        let run = run(&code, 100);
        assert_eq!(run.halt, Halt::Stop, "{number}");
        assert_eq!((run.gas_used, run.stack), (23, vec![expected]), "{number}");
    }
    // An ancestor in the window the block does not have makes the block invalid: test both a
    // 1-header witness and the exact 255-header boundary (block 45 present, block 44 missing,
    // block 43 out-of-window zero).
    let run_blockhash = |hashes: &[B256], number: u16| -> (Halt, Vec<Word>) {
        let source = source();
        let mut state = State::new(&source, 8, 8);
        state.begin_transaction();
        let block = block(hashes);
        let tx = TxEnv {
            origin: ORIGIN,
            gas_price: U256::ONE,
            blob_hashes: evm::transaction::CheckedList::EMPTY,
            precompiles_warm: true,
        };
        let mut bytecode = vec![0x61];
        bytecode.extend(number.to_be_bytes());
        bytecode.push(0x40);
        let code = Code::new(&bytecode);
        let mut pool = Pool::default();
        let message = Message {
            caller: CALLER,
            target: CONTRACT,
            value: U256::ZERO,
            data: &[],
            is_static: false,
        };
        let mut frame = Frame::for_message(&code, GasMeter::new(100, 0), message, pool.take());
        let halt = frame.run_with::<Amsterdam, _>(&mut TxHost {
            state: &mut state,
            crypto: &HostCrypto,
            block: &block,
            tx: &tx,
            logs: &mut Logs::new(),
            precompile_output: None,
        });
        (halt, frame.stack().to_vec())
    };
    assert_eq!(
        run_blockhash(&[B256([1; 32])], 298).0,
        Halt::Abort(Fatal::UnknownAncestor)
    );
    let short_hashes: Vec<B256> = (1..256).map(ancestor_hash).collect();
    assert_eq!(
        run_blockhash(&short_hashes, 45),
        (Halt::Stop, vec![U256::from_be_bytes(&ancestor_hash(1).0).0])
    );
    assert_eq!(
        run_blockhash(&short_hashes, 44).0,
        Halt::Abort(Fatal::UnknownAncestor)
    );
    assert_eq!(
        run_blockhash(&short_hashes, 43),
        (Halt::Stop, vec![word(0)])
    );
}

#[test]
fn blobhash_reads_the_transaction_hashes_and_zero_past_them() {
    let mut first = [0x11u8; 32];
    first[0] = 0x01;
    let mut second = [0x22u8; 32];
    second[0] = 0x01;
    for (index, expected) in [
        (0u8, U256::from_be_bytes(&first).0),
        (1, U256::from_be_bytes(&second).0),
        (2, word(0)),
        (0xff, word(0)),
    ] {
        let run = run(&[0x60, index, 0x49], 100);
        assert_eq!((run.gas_used, run.stack), (6, vec![expected]), "{index}");
    }
}

#[test]
fn calldata_and_code_reads_pad_with_zeros() {
    // CALLDATALOAD 1: the last two bytes of `aabbcc`, then zeros.
    let run = run(&[0x60, 0x01, 0x35], 100);
    let mut expected = [0u8; 32];
    expected[..2].copy_from_slice(&[0xbb, 0xcc]);
    assert_eq!(
        (run.gas_used, run.stack),
        (6, vec![U256::from_be_bytes(&expected).0])
    );
    // CALLDATALOAD at an offset past 64 bits reads zeros.
    let mut code = vec![0x7f];
    code.extend([0xff; 32]);
    code.push(0x35);
    assert_eq!(self::run(&code, 100).stack, [word(0)]);
    // CALLDATACOPY 4 bytes from 1 to 0: 3 + 3 * 1 word + 3 for the word of memory.
    let run = self::run(&[0x60, 0x04, 0x60, 0x01, 0x5f, 0x37], 100);
    assert_eq!(run.gas_used, 3 + 3 + 2 + 9);
    assert_eq!(&run.memory[..5], &[0xbb, 0xcc, 0, 0, 0]);
    // CODECOPY of the whole code and past its end.
    let code = [0x60, 0x08, 0x5f, 0x5f, 0x39, 0x00];
    let run = self::run(&code, 100);
    assert_eq!(run.gas_used, 3 + 2 + 2 + 9);
    assert_eq!(
        &run.memory[..8],
        &[0x60, 0x08, 0x5f, 0x5f, 0x39, 0x00, 0, 0]
    );
    // A zero size costs the base alone, whatever the offset.
    let mut code = vec![0x5f, 0x7f];
    code.extend([0xff; 32]);
    code.extend([0x7f]);
    code.extend([0xff; 32]);
    code.push(0x37);
    let run = self::run(&code, 100);
    assert_eq!((run.halt, run.gas_used), (Halt::Stop, 2 + 3 + 3 + 3));
    assert!(run.memory.is_empty());
}

/// `balance`, `extcodesize`, `extcodehash`: 3,000 cold and 100 warm (EIP-8038), the code read
/// adds 100 for EXTCODESIZE; the precompiles are warm.
#[test]
fn account_reads_charge_cold_then_warm() {
    let mut code = push20(&OTHER);
    code.push(0x31);
    code.extend(push20(&OTHER));
    code.push(0x31);
    let run = run(&code, 10_000);
    assert_eq!(run.gas_used, 3 + 3_000 + 3 + 100);
    assert_eq!(run.stack, [word(5), word(5)]);

    let mut code = push20(&OTHER);
    code.push(0x3b);
    code.extend(push20(&OTHER));
    code.push(0x3b);
    let run = self::run(&code, 10_000);
    assert_eq!(run.gas_used, 3 + 3_100 + 3 + 200);
    assert_eq!(run.stack, [word(5), word(5)]);

    // A precompile is warm, and absent: balance 0, code size 0, code hash 0.
    let mut ecrecover = [0u8; 20];
    ecrecover[19] = 1;
    for (op, cost) in [(0x31, 100), (0x3b, 200), (0x3f, 100)] {
        let mut code = push20(&Address(ecrecover));
        code.push(op);
        let run = self::run(&code, 10_000);
        assert_eq!(
            (run.gas_used, run.stack),
            (3 + cost, vec![word(0)]),
            "{op:#04x}"
        );
    }
}

#[test]
fn extcode_sees_the_delegation_indicator_and_hashes_only_live_accounts() {
    // EXTCODESIZE of a delegated account is its 23-byte indicator, not followed.
    let mut code = push20(&DELEGATED);
    code.push(0x3b);
    assert_eq!(run(&code, 10_000).stack, [word(23)]);
    // EXTCODEHASH: the code hash, zero for an absent account.
    let mut code = push20(&OTHER);
    code.push(0x3f);
    code.extend(push20(&ABSENT));
    code.push(0x3f);
    let expected = HostCrypto.keccak256(&[0x60, 0x01, 0x60, 0x02, 0x01]);
    assert_eq!(
        run(&code, 10_000).stack,
        [U256::from_be_bytes(&expected.0).0, word(0)]
    );
    // EXTCODECOPY 7 bytes from 1 of OTHER's code to memory 2: one charge of 3,000 + 100 +
    // 3 * 1 word + 3 for the word of memory.
    let mut code = vec![0x60, 0x07, 0x60, 0x01, 0x60, 0x02];
    code.extend(push20(&OTHER));
    code.push(0x3c);
    let run = run(&code, 10_000);
    assert_eq!(run.gas_used, 9 + 3 + 3_100 + 3 + 3);
    assert_eq!(
        &run.memory[..10],
        &[0, 0, 0x01, 0x60, 0x02, 0x01, 0, 0, 0, 0]
    );
}

/// BALANCE, EXTCODESIZE, EXTCODECOPY and EXTCODEHASH read the account after the charge; one gas
/// short, the account is never read and stays out of the block access list.
#[test]
fn account_reads_come_after_the_charge() {
    let one_address = |op: u8| {
        let mut code = push20(&OTHER);
        code.push(op);
        code
    };
    // EXTCODECOPY of 7 bytes from 1 to memory 2.
    let mut extcodecopy = vec![0x60, 0x07, 0x60, 0x01, 0x60, 0x02];
    extcodecopy.extend(push20(&OTHER));
    extcodecopy.push(0x3c);
    // The pushes, then the opcode's one charge: the cold access, EIP-8038's code read for the
    // EXT* opcodes, and for EXTCODECOPY one word copied and one word of memory.
    let cases = [
        (0x31u8, one_address(0x31), 3 + 3_000u64),
        (0x3b, one_address(0x3b), 3 + 3_100),
        (0x3f, one_address(0x3f), 3 + 3_000),
        (0x3c, extcodecopy, 9 + 3 + 3_100 + 3 + 3),
    ];
    for (op, code, gas) in cases {
        let source = source();
        let mut state = State::new(&source, 8, 8);
        state.begin_transaction();
        let run = run_on(&mut state, &code, &[], gas - 1, false);
        assert_eq!(run.halt, OUT_OF_GAS, "{op:#04x}");
        let mut list = Vec::new();
        state.block_access_list(&mut list).unwrap();
        assert_eq!(list, [0xc0], "{op:#04x}: nothing read");

        let source = self::source();
        let mut state = State::new(&source, 8, 8);
        state.begin_transaction();
        let run = run_on(&mut state, &code, &[], gas, false);
        assert_eq!(run.halt, Halt::Stop, "{op:#04x}");
        state.block_access_list(&mut list).unwrap();
        // [[OTHER, [], [], [], [], []]]
        let mut expected = vec![0xdb, 0xda, 0x94];
        expected.extend(OTHER.0);
        expected.extend([0xc0; 5]);
        assert_eq!(list, expected, "{op:#04x}: OTHER read");
    }
}

/// `self_balance` charges 5, reads the frame's own account, then pushes: one gas short
/// it reads nothing, and onto a full stack it reads the account before the push overflows.
#[test]
fn selfbalance_reads_after_its_charge_and_before_it_overflows() {
    // [[CONTRACT, [], [], [], [], []]]
    let mut read = vec![0xdb, 0xda, 0x94];
    read.extend(CONTRACT.0);
    read.extend([0xc0; 5]);
    let full_then_selfbalance = [&[0x5f; STACK_LIMIT][..], &[0x47]].concat();
    let fill = 2 * STACK_LIMIT as u64;
    let cases = [
        (vec![0x47], 4, OUT_OF_GAS, vec![0xc0]),
        (vec![0x47], 5, Halt::Stop, read.clone()),
        (
            full_then_selfbalance.clone(),
            fill + 4,
            OUT_OF_GAS,
            vec![0xc0],
        ),
        (
            full_then_selfbalance,
            fill + 5,
            Halt::Exception(Exception::StackOverflow),
            read,
        ),
    ];
    for (code, gas, halt, expected) in cases {
        let source = source();
        let mut state = State::new(&source, 8, 8);
        state.begin_transaction();
        let run = run_on(&mut state, &code, &[], gas, false);
        assert_eq!(run.halt, halt, "{} bytes, {gas} gas", code.len());
        let mut list = Vec::new();
        state.block_access_list(&mut list).unwrap();
        assert_eq!(list, expected, "{} bytes, {gas} gas", code.len());
    }
}

/// A frame that went into debt before SELFBALANCE halted there in the spec, so SELFBALANCE
/// reads nothing: the block access list stays empty.
#[test]
fn selfbalance_after_a_debt_reads_nothing() {
    let mut read = vec![0xdb, 0xda, 0x94];
    read.extend(CONTRACT.0);
    read.extend([0xc0; 5]);
    // PUSH1 1 (3), SELFBALANCE (5).
    let code = [0x60, 0x01, 0x47];
    for (gas, halt, expected) in [(2, OUT_OF_GAS, vec![0xc0]), (8, Halt::Stop, read)] {
        let source = source();
        let mut state = State::new(&source, 8, 8);
        state.begin_transaction();
        let run = run_on(&mut state, &code, &[], gas, false);
        assert_eq!(run.halt, halt, "{gas} gas");
        let mut list = Vec::new();
        state.block_access_list(&mut list).unwrap();
        assert_eq!(list, expected, "{gas} gas");
    }
}

/// SELFBALANCE between BALANCEs of other accounts, sixteen of them absent, on an overlay whose
/// table starts at eight slots and grows three times on the way: each pushes the frame's own
/// balance, and each BALANCE the other account's.
#[test]
fn selfbalance_reads_its_own_account_between_others_and_across_table_growth() {
    let mut code = vec![0x47];
    code.extend(push20(&OTHER));
    code.extend([0x31, 0x47]);
    let mut expected = vec![word(0x1234), word(5), word(0x1234)];
    for byte in 0x40..0x50u8 {
        code.extend(push20(&Address([byte; 20])));
        code.extend([0x31, 0x47]);
        expected.extend([word(0), word(0x1234)]);
    }
    let source = source();
    let mut state = State::new(&source, 1, 1);
    state.begin_transaction();
    let run = run_on(&mut state, &code, &[], 1_000_000, false);
    assert_eq!(run.halt, Halt::Stop);
    assert_eq!(run.stack, expected);
}

/// `keccak.py:keccak`: 30 + 6 per word + the expansion; an empty range hashes nothing.
#[test]
fn keccak256_hashes_memory_after_its_charge() {
    // MSTORE8 0xab at 0, KECCAK256 of 1 byte from 0.
    let run = run(&[0x60, 0xab, 0x5f, 0x53, 0x60, 0x01, 0x5f, 0x20], 1_000);
    let expected = HostCrypto.keccak256(&[0xab]);
    assert_eq!(run.stack, [U256::from_be_bytes(&expected.0).0]);
    assert_eq!(run.gas_used, 3 + 2 + 3 + 3 + 3 + 2 + 30 + 6);
    // 33 bytes: two words hashed and two of memory.
    let run = self::run(&[0x60, 0x21, 0x5f, 0x20], 1_000);
    let expected = HostCrypto.keccak256(&[0; 33]);
    assert_eq!(run.stack, [U256::from_be_bytes(&expected.0).0]);
    assert_eq!(run.gas_used, 3 + 2 + 30 + 12 + 6);
    // Empty: the empty string's hash, no memory.
    let run = self::run(&[0x5f, 0x5f, 0x20], 1_000);
    assert_eq!(run.stack, [U256::from_be_bytes(&KECCAK_EMPTY.0).0]);
    assert!(run.memory.is_empty());
    // One gas short of the charge.
    assert_eq!(self::run(&[0x5f, 0x5f, 0x20], 4 + 29).halt, OUT_OF_GAS);
}

/// `log.py:log_n`: every operand popped, 375 + 375 per topic + 8 per byte + the expansion
/// charged, and only then the static check.
#[test]
fn logs_carry_their_topics_and_data_and_halt_in_a_static_frame_after_the_charge() {
    // MSTORE8 0xab at 1, LOG2 of 2 bytes from 0 with topics 7 (first) and 9.
    let code = [
        0x60, 0xab, 0x60, 0x01, 0x53, 0x60, 0x09, 0x60, 0x07, 0x60, 0x02, 0x5f, 0xa2,
    ];
    let run = run(&code, 10_000);
    assert_eq!(run.halt, Halt::Stop);
    let topic = |value: u8| {
        let mut bytes = [0u8; 32];
        bytes[31] = value;
        B256(bytes)
    };
    assert_eq!(
        run.logs,
        [(CONTRACT, vec![topic(7), topic(9)], vec![0x00, 0xab])]
    );
    // Two PUSH1, MSTORE8 and its word of memory, three PUSH1 and a PUSH0.
    let setup = 3 + 3 + 6 + 3 + 3 + 3 + 2;
    assert_eq!(run.gas_used, setup + 375 + 2 * 375 + 2 * 8);

    let log0 = [0x5f, 0x5f, 0xa0];
    let source = source();
    let mut state = State::new(&source, 8, 8);
    state.begin_transaction();
    let halted = run_on(&mut state, &log0, &[], 4 + 375, true);
    assert_eq!(
        halted.halt,
        Halt::Exception(Exception::WriteInStaticContext)
    );
    let short = run_on(&mut state, &log0, &[], 4 + 374, true);
    assert_eq!(short.halt, OUT_OF_GAS);
    // Too few operands: an underflow before any charge.
    assert_eq!(
        self::run(&[0x5f, 0xa1], 10_000).halt,
        Halt::Exception(Exception::StackUnderflow)
    );
}

/// `build_block_access_list`: a slot SLOAD read is one of its account's reads, and its account
/// an account of the list, though the account itself was never read.
#[test]
fn sload_makes_its_slot_a_read_of_the_list() {
    let source = source();
    let mut state = State::new(&source, 8, 8);
    state.begin_transaction();
    let run = run_on(&mut state, &[0x60, 0x05, 0x54], &[], 10_000, false);
    assert_eq!(run.halt, Halt::Stop);
    let mut list = Vec::new();
    assert_eq!(state.block_access_list(&mut list), Ok(2));
    // [[CONTRACT, [], [5], [], [], []]]
    let mut expected = vec![0xdc, 0xdb, 0x94];
    expected.extend(CONTRACT.0);
    expected.extend([0xc0, 0xc1, 0x05, 0xc0, 0xc0, 0xc0]);
    assert_eq!(list, expected);
}

/// The opcodes that push a value fixed for a frame's run: ADDRESS, ORIGIN, CALLER, CALLVALUE,
/// GASPRICE, COINBASE, TIMESTAMP, NUMBER, PREVRANDAO, GASLIMIT, CHAINID and BASEFEE.
const CONSTANT_PUSHES: [u8; 12] = [
    0x30, 0x32, 0x33, 0x34, 0x3a, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x48,
];

/// Bytes counting up from `first`, so a byte or a limb out of place changes the word.
fn counting<const N: usize>(first: u8) -> [u8; N] {
    std::array::from_fn(|index| first.wrapping_add(index as u8))
}

/// Each constant push twice in one frame, on values whose bytes all differ: the spec's
/// `U256.from_be_bytes` of the address, hash or number, the second use the same as the first.
fn constant_pushes_keep_their_byte_order<F: Fork>() {
    let target = Address(counting(0x01));
    let caller = Address(counting(0x21));
    let origin = Address(counting(0x41));
    let coinbase = Address(counting(0x61));
    let value = U256::from_be_bytes(&counting(0x81));
    let gas_price = U256::from_be_bytes(&counting(0x91));
    let chain_id = U256::from_be_bytes(&counting(0xa1));
    let base_fee = U256::from_be_bytes(&counting(0xb1));
    let prev_randao = B256(counting(0xc1));
    let env = BlockEnv {
        chain_id,
        coinbase,
        number: 0x0102_0304_0506_0708,
        timestamp: 0x1112_1314_1516_1718,
        prev_randao,
        gas_limit: 0x2122_2324_2526_2728,
        base_fee_per_gas: base_fee,
        ..block(&[])
    };
    let tx = TxEnv {
        origin,
        gas_price,
        blob_hashes: evm::transaction::CheckedList::EMPTY,
        precompiles_warm: true,
    };
    let expected: [Word; 12] = [
        address_word(&target),
        address_word(&origin),
        address_word(&caller),
        value.0,
        gas_price.0,
        address_word(&coinbase),
        word(0x1112_1314_1516_1718),
        word(0x0102_0304_0506_0708),
        U256::from_be_bytes(&prev_randao.0).0,
        word(0x2122_2324_2526_2728),
        chain_id.0,
        base_fee.0,
    ];
    let code: Vec<u8> = CONSTANT_PUSHES.repeat(2);
    let source = source();
    let mut state = State::new(&source, 8, 8);
    state.begin_transaction();
    let code = Code::new(&code);
    let mut pool = Pool::default();
    let message = Message {
        caller,
        target,
        value,
        data: &[],
        is_static: false,
    };
    let mut frame = Frame::for_message(&code, GasMeter::new(100, 0), message, pool.take());
    let halt = frame.run_with::<F, _>(&mut TxHost {
        state: &mut state,
        crypto: &HostCrypto,
        block: &env,
        tx: &tx,
        logs: &mut Logs::new(),
        precompile_output: None,
    });
    assert_eq!(halt, Halt::Stop);
    assert_eq!(frame.gas_left(), 100 - 2 * 24);
    assert_eq!(frame.stack(), expected.repeat(2));
}

#[test]
fn the_constant_pushes_keep_their_byte_order_on_every_use() {
    constant_pushes_keep_their_byte_order::<Amsterdam>();
    constant_pushes_keep_their_byte_order::<Bpo2>();
}

/// `vm/stack.py:push` raises only after the opcode's `charge_gas`: onto a full stack, one gas
/// short of the push is out of gas and the full two an overflow.
#[test]
fn the_constant_pushes_charge_before_they_overflow() {
    for op in CONSTANT_PUSHES {
        let one = run(&[op], 2);
        assert_eq!(one.halt, Halt::Stop, "{op:#04x}");
        let full = run(&[op; STACK_LIMIT], 2 * STACK_LIMIT as u64);
        assert_eq!(full.halt, Halt::Stop, "{op:#04x}");
        assert_eq!(full.stack, vec![one.stack[0]; STACK_LIMIT], "{op:#04x}");
        let over = [op; STACK_LIMIT + 1];
        let gas = 2 * (STACK_LIMIT as u64 + 1);
        assert_eq!(
            run(&over, gas).halt,
            Halt::Exception(Exception::StackOverflow),
            "{op:#04x}"
        );
        assert_eq!(run(&over, gas - 1).halt, OUT_OF_GAS, "{op:#04x}");
    }
}

/// `code` on a frame with state under `F`, in a block whose slot number has eight different
/// bytes: the halt, the gas used and the stack.
fn run_in_slot<F: Fork>(code: &[u8], gas: u64) -> (Halt, u64, Vec<Word>) {
    let env = BlockEnv {
        slot_number: 0x0102_0304_0506_0708,
        ..block(&[])
    };
    run_in::<F>(env, code, gas)
}

/// `code` on a frame with state under `F` in the block `env`: the halt, the gas used and the
/// stack.
fn run_in<F: Fork>(env: BlockEnv<'_>, code: &[u8], gas: u64) -> (Halt, u64, Vec<Word>) {
    let tx = TxEnv {
        origin: ORIGIN,
        gas_price: U256::from_u64(11),
        blob_hashes: evm::transaction::CheckedList::EMPTY,
        precompiles_warm: true,
    };
    let source = source();
    let mut state = State::new(&source, 8, 8);
    state.begin_transaction();
    let code = Code::new(code);
    let mut pool = Pool::default();
    let message = Message {
        caller: CALLER,
        target: CONTRACT,
        value: U256::ZERO,
        data: &[],
        is_static: false,
    };
    let mut frame = Frame::for_message(&code, GasMeter::new(gas, 0), message, pool.take());
    let halt = frame.run_with::<F, _>(&mut TxHost {
        state: &mut state,
        crypto: &HostCrypto,
        block: &env,
        tx: &tx,
        logs: &mut Logs::new(),
        precompile_output: None,
    });
    (halt, gas - frame.gas_left(), frame.stack().to_vec())
}

/// `block.py:slot_number` (EIP-7843): `U256(slot_number)` on every use, its two gas charged
/// before the push, so onto a full stack one gas short is out of gas and the full two an
/// overflow. BPO2 does not define SLOTNUM.
#[test]
fn slotnum_pushes_the_slot_after_its_charge_in_amsterdam_alone() {
    let slot = U256::from_u64(0x0102_0304_0506_0708).0;
    assert_eq!(
        run_in_slot::<Amsterdam>(&[0x4b, 0x4b], 4),
        (Halt::Stop, 4, vec![slot, slot])
    );
    let full = run_in_slot::<Amsterdam>(&[0x4b; STACK_LIMIT], 2 * STACK_LIMIT as u64);
    assert_eq!(
        full,
        (Halt::Stop, 2 * STACK_LIMIT as u64, vec![slot; STACK_LIMIT])
    );
    let over = [0x4b; STACK_LIMIT + 1];
    let gas = 2 * (STACK_LIMIT as u64 + 1);
    assert_eq!(
        run_in_slot::<Amsterdam>(&over, gas).0,
        Halt::Exception(Exception::StackOverflow)
    );
    assert_eq!(run_in_slot::<Amsterdam>(&over, gas - 1).0, OUT_OF_GAS);
    assert_eq!(
        run_in_slot::<Bpo2>(&[0x4b], 100).0,
        Halt::Exception(Exception::InvalidOpcode)
    );
}

/// `environment.py:blob_base_fee` in both forks: its two gas, then `U256` of the blob gas price,
/// then the push. A price past 2^256 (`None`) raises after the charge, so short of the two gas
/// it is out of gas, and before the push, so on a full stack it is still the block's end and no
/// overflow.
fn blobbasefee_charges_then_prices_then_pushes<F: Fork>() {
    let fee = U256::from_be_bytes(&counting(0xd1));
    let priced = BlockEnv {
        blob_base_fee: Some(fee),
        ..block(&[])
    };
    assert_eq!(
        run_in::<F>(priced, &[0x4a, 0x4a], 4),
        (Halt::Stop, 4, vec![fee.0, fee.0])
    );
    let full = run_in::<F>(priced, &[0x4a; STACK_LIMIT], 2 * STACK_LIMIT as u64);
    assert_eq!(
        full,
        (Halt::Stop, 2 * STACK_LIMIT as u64, vec![fee.0; STACK_LIMIT])
    );
    let over = [0x4a; STACK_LIMIT + 1];
    let gas = 2 * (STACK_LIMIT as u64 + 1);
    assert_eq!(
        run_in::<F>(priced, &over, gas).0,
        Halt::Exception(Exception::StackOverflow)
    );
    assert_eq!(run_in::<F>(priced, &over, gas - 1).0, OUT_OF_GAS);

    let unpriced = BlockEnv {
        blob_base_fee: None,
        ..block(&[])
    };
    let invalid = Halt::Abort(Fatal::Arithmetic);
    assert_eq!(run_in::<F>(unpriced, &[0x4a], 2).0, invalid);
    assert_eq!(run_in::<F>(unpriced, &[0x4a], 1).0, OUT_OF_GAS);
    let full_then_price = [&[0x5f; STACK_LIMIT][..], &[0x4a]].concat();
    assert_eq!(run_in::<F>(unpriced, &full_then_price, gas).0, invalid);
    assert_eq!(
        run_in::<F>(unpriced, &full_then_price, gas - 1).0,
        OUT_OF_GAS
    );
}

#[test]
fn blobbasefee_charges_then_prices_then_pushes_in_both_forks() {
    blobbasefee_charges_then_prices_then_pushes::<Amsterdam>();
    blobbasefee_charges_then_prices_then_pushes::<Bpo2>();
}
