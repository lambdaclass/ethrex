//! Calls and creates (`vm/instructions/system.py`, `vm/interpreter.py:process_call`,
//! `process_create`) through whole transactions: the gas a child gets, the return data,
//! deployments and collisions, self-destructs, static frames and what a failed child leaves
//! behind.

mod common;

use common::{Run, Source};
use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::interpreter::Exception;
use evm::logs::{SYSTEM_ADDRESS, TRANSFER_TOPIC};
use primitives::{Address, U256};

const CALLER: Address = Address([0xa0; 20]);
const CALLEE: Address = Address([0xb0; 20]);
const BENEFICIARY: Address = Address([0xbe; 20]);

/// `PUSH20 address`.
fn push_address(code: &mut Vec<u8>, address: &Address) {
    code.push(0x73);
    code.extend_from_slice(&address.0);
}

/// CALL(GAS, `to`, `value`, in 0..0, out `out_size` bytes at 0), then SSTORE(slot 0, status).
fn caller_code(op: u8, to: &Address, value: u8, out_size: u8) -> Vec<u8> {
    let mut code = vec![0x60, out_size, 0x5f, 0x5f, 0x5f];
    if matches!(op, 0xf1 | 0xf2) {
        code.extend([0x60, value]);
    }
    push_address(&mut code, to);
    code.extend([0x5a, op, 0x5f, 0x55]);
    code
}

fn word(value: u64) -> U256 {
    U256::from_u64(value)
}

fn executed(run: &Run) -> evm::execution::Executed {
    run.executed.expect("the transaction executes")
}

/// The gas `caller_code` has left at its CALL out of a 1,000,000-gas transaction: 15,000 of
/// intrinsic gas, then PUSH1, three PUSH0s, PUSH1 (for a value), PUSH20 and GAS.
const AT_CALL: u64 = 985_000 - (3 + 3 * 2 + 3 + 3 + 2);

/// What `calculate_message_call_gas` forwards from `gas_left` once `extra` is charged: all but
/// a 64th, plus the stipend.
fn forwarded(gas_left: u64, extra: u64, stipend: u64) -> u64 {
    let left = gas_left - extra;
    left - left / 64 + stipend
}

#[test]
fn a_child_gets_all_but_a_64th_and_the_stipend_with_value() {
    // The callee stores the gas it has left after GAS.
    let callee = [0x5a, 0x5f, 0x55, 0x00];
    for value in [0u8, 1] {
        let mut source = Source::default();
        source
            .account(CALLER, word(10), &caller_code(0xf1, &CALLEE, value, 0))
            .account(CALLEE, word(0), &callee);
        let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
        assert!(executed(&run).succeeded);
        let (extra, stipend) = if value == 0 {
            (3_000, 0)
        } else {
            (3_000 + 11_300, 2_300)
        };
        let expected = forwarded(AT_CALL, extra, stipend) - 2;
        assert_eq!(run.slot(CALLEE, 0), word(expected), "value {value}");
        assert_eq!(run.slot(CALLER, 0), U256::ONE);
        // The value moves with a transfer log; none without value.
        assert_eq!(run.logs.len(), usize::from(value));
        if value == 1 {
            let log = run.logs.iter().next().unwrap();
            assert_eq!(log.address, SYSTEM_ADDRESS);
            assert_eq!(log.topics[0], TRANSFER_TOPIC);
            assert_eq!(log.topics[2].0[12..], CALLEE.0);
            assert_eq!(run.account(CALLEE).unwrap().balance, U256::ONE);
        }
    }
}

#[test]
fn a_call_short_of_balance_returns_its_gas_and_the_stipend() {
    // The caller holds no wei: the call aborts before the child and pushes 0, its grant and
    // stipend back in the caller's gas. GAS then shows it.
    let mut code = caller_code(0xf1, &CALLEE, 1, 0);
    code.extend([0x5a, 0x60, 0x01, 0x55]);
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &code)
        .account(CALLEE, word(0), &[0x00]);
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    assert_eq!(run.slot(CALLER, 0), U256::ZERO);
    // CALL kept its 14,300 and gave the stipend back with the grant; PUSH0 and an SSTORE that
    // changes nothing (a cold access), then GAS reads what is left after its own 2.
    let after_call = AT_CALL - 14_300 + 2_300;
    let after_store = after_call - 2 - 2_100;
    assert_eq!(run.slot(CALLER, 1), word(after_store - 2));
    assert!(run.logs.is_empty());
}

#[test]
fn return_data_is_the_last_childs_output_and_reads_past_it_halt() {
    // The callee returns 40 bytes: 32 of 0x11 and 8 zeros.
    let mut callee = vec![0x7f];
    callee.extend([0x11; 32]);
    callee.extend([0x5f, 0x52, 0x60, 40, 0x5f, 0xf3]);
    // CALL with 64 bytes out, then store RETURNDATASIZE, MLOAD 0, and bytes 8..40 of the
    // return data copied to 64.
    let mut code = caller_code(0xf1, &CALLEE, 0, 64);
    code.extend([0x3d, 0x60, 0x01, 0x55]);
    code.extend([0x5f, 0x51, 0x60, 0x02, 0x55]);
    code.extend([
        0x60, 32, 0x60, 8, 0x60, 64, 0x3e, 0x60, 64, 0x51, 0x60, 0x03, 0x55,
    ]);
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &code)
        .account(CALLEE, word(0), &callee);
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    assert_eq!(run.slot(CALLER, 1), word(40));
    assert_eq!(run.slot(CALLER, 2), U256::from_be_bytes(&[0x11; 32]));
    let mut copied = [0u8; 32];
    copied[..24].fill(0x11);
    assert_eq!(run.slot(CALLER, 3), U256::from_be_bytes(&copied));

    // One byte past the end, after the copy's gas: the frame halts with every gas unit.
    let mut past = caller_code(0xf1, &CALLEE, 0, 0);
    past.extend([0x60, 32, 0x60, 9, 0x5f, 0x3e]);
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &past)
        .account(CALLEE, word(0), &callee);
    let run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
    let executed = executed(&run);
    assert_eq!(executed.exception, Some(Exception::OutOfBoundsRead));
    assert_eq!(executed.gas_used, 1_000_000);
}

#[test]
fn memory_a_child_writes_in_debt_never_reaches_its_caller() {
    // The callee stores 0xaa over its first word, then 0xbb, and RETURNs the word: 24 gas.
    // With 15 it goes into debt at the second PUSH0, stores within the memory it paid for,
    // and halts out of gas at the RETURN.
    let callee = [
        0x60, 0xaa, 0x5f, 0x52, 0x60, 0xbb, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ];
    for (gas, failed, first_word, size) in [(15u8, 1, 0x11, 0), (24, 0, 0xbb, 32)] {
        // MSTORE 0x11 at 0, CALL(gas, CALLEE, 0, in 0..0, out 0..32), then store whether the
        // call failed, the word at 0 and RETURNDATASIZE.
        let mut code = vec![0x60, 0x11, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0x5f, 0x5f, 0x5f];
        push_address(&mut code, &CALLEE);
        code.extend([0x60, gas, 0xf1, 0x15, 0x5f, 0x55]);
        code.extend([0x5f, 0x51, 0x60, 0x01, 0x55]);
        code.extend([0x3d, 0x60, 0x02, 0x55]);
        let mut source = Source::default();
        source
            .account(CALLER, word(0), &code)
            .account(CALLEE, word(0), &callee);
        let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
        assert!(executed(&run).succeeded, "{gas} gas");
        assert_eq!(run.slot(CALLER, 0), word(failed), "{gas} gas");
        assert_eq!(run.slot(CALLER, 1), word(first_word), "{gas} gas");
        assert_eq!(run.slot(CALLER, 2), word(size), "{gas} gas");
    }
}

#[test]
fn create2_deploys_once_and_a_collision_keeps_the_withheld_gas() {
    // Initcode: MSTORE the 5-byte runtime right-aligned at 0, RETURN(27, 5). The runtime
    // stores 42 in its own slot 0.
    let runtime = [0x60, 0x2a, 0x5f, 0x55, 0x00];
    let mut init = vec![0x64];
    init.extend(runtime);
    init.extend([0x5f, 0x52, 0x60, 0x05, 0x60, 0x1b, 0xf3]);
    assert_eq!(init.len(), 13);
    // PUSH13 init, MSTORE at 0 (bytes 19..32), then CREATE2(0, 19, 13, salt 0) twice, storing
    // both results, then CALL the first.
    let mut factory = vec![0x6c];
    factory.extend(&init);
    factory.extend([0x5f, 0x52]);
    for slot in [0u8, 1] {
        factory.extend([0x5f, 0x60, 13, 0x60, 19, 0x5f, 0xf5, 0x60, slot, 0x55]);
    }
    factory.extend([
        0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x54, 0x5a, 0xf1, 0x60, 0x02, 0x55,
    ]);
    // The collision withholds all but a 64th of the gas, which the call after it needs.
    let mut source = Source::default();
    source.account(CALLER, word(0), &factory);
    let mut run = common::run(source, Some(&CALLER), 30_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    let mut preimage = vec![0xff];
    preimage.extend(CALLER.0);
    preimage.extend([0u8; 32]);
    preimage.extend(HostCrypto.keccak256(&init).0);
    let created = Address::from_slice(&HostCrypto.keccak256(&preimage).0[12..]).unwrap();
    let mut created_word = [0u8; 32];
    created_word[12..].copy_from_slice(&created.0);
    assert_eq!(run.slot(CALLER, 0), U256::from_be_bytes(&created_word));
    assert_eq!(run.slot(CALLER, 1), U256::ZERO);
    assert_eq!(run.slot(CALLER, 2), U256::ONE);
    assert_eq!(run.code(created), runtime);
    assert_eq!(run.account(created).unwrap().nonce, U256::ONE);
    assert_eq!(run.slot(created, 0), word(42));
    // The creator's nonce went up for the deployment and for the collision.
    assert_eq!(run.account(CALLER).unwrap().nonce, word(3));
}

#[test]
fn a_reverted_child_leaves_no_deployment_log_or_self_destruct() {
    // The child creates a contract whose runtime is one byte, logs, then reverts.
    let init = [0x60, 0xfe, 0x5f, 0x53, 0x60, 0x01, 0x5f, 0xf3];
    let mut child = vec![0x67];
    child.extend(init);
    child.extend([0x5f, 0x52, 0x60, 8, 0x60, 24, 0x5f, 0xf0, 0x5f, 0x55]);
    child.extend([0x5f, 0x5f, 0xa0, 0x5f, 0x5f, 0xfd]);
    // The caller calls it, then stores the code size at the child's creation address.
    let created = {
        let mut encoding = vec![0xd6, 0x94];
        encoding.extend(CALLEE.0);
        encoding.push(0x01);
        Address::from_slice(&HostCrypto.keccak256(&encoding).0[12..]).unwrap()
    };
    let mut code = caller_code(0xf1, &CALLEE, 0, 0);
    push_address(&mut code, &created);
    code.extend([0x3b, 0x60, 0x01, 0x55]);
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &code)
        .account(CALLEE, word(0), &child);
    let mut run = common::run(source, Some(&CALLER), 2_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    assert_eq!(run.slot(CALLER, 0), U256::ZERO);
    assert_eq!(run.slot(CALLER, 1), U256::ZERO);
    assert!(run.account(created).is_none());
    assert_eq!(run.account(CALLEE).unwrap().nonce, U256::ONE);
    assert!(run.logs.is_empty());
}

#[test]
fn selfdestruct_clears_only_an_account_created_in_the_transaction() {
    // A contract of the pre-state sends its 100 wei away and keeps its code (EIP-6780).
    let mut destruct = Vec::new();
    push_address(&mut destruct, &BENEFICIARY);
    destruct.push(0xff);
    let mut source = Source::default();
    source.account(CALLER, word(100), &destruct);
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    assert_eq!(run.account(BENEFICIARY).unwrap().balance, word(100));
    let kept = run.account(CALLER).unwrap();
    assert_eq!((kept.balance, kept.nonce), (U256::ZERO, U256::ONE));
    assert_eq!(run.code(CALLER), destruct);
    let log = run.logs.iter().next().unwrap();
    assert_eq!(log.topics[1].0[12..], CALLER.0);

    // A creation transaction whose initcode self-destructs: the new account, endowed with
    // 5 wei that it sends on, is gone at the end of the transaction.
    let mut run = common::run(Source::default(), None, 1_000_000, 5, &destruct);
    assert!(executed(&run).succeeded);
    let created = {
        let mut encoding = vec![0xd6, 0x94];
        encoding.extend(run.sender.0);
        encoding.push(0x80);
        Address::from_slice(&HostCrypto.keccak256(&encoding).0[12..]).unwrap()
    };
    assert!(run.account(created).is_none());
    assert_eq!(run.account(BENEFICIARY).unwrap().balance, word(5));
    assert_eq!(run.logs.len(), 2);
}

#[test]
fn a_static_child_cannot_write_and_callcode_moves_nothing_to_itself() {
    // STATICCALL into an SSTORE: the child halts, the caller gets 0, nothing is written.
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &caller_code(0xfa, &CALLEE, 0, 0))
        .account(CALLEE, word(0), &[0x60, 0x01, 0x5f, 0x55]);
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    assert_eq!(run.slot(CALLER, 0), U256::ZERO);
    assert_eq!(run.slot(CALLEE, 0), U256::ZERO);

    // CALLCODE with value runs the callee's code on the caller's account, which pays itself:
    // no balance moves and no transfer log.
    let mut source = Source::default();
    source
        .account(CALLER, word(10), &caller_code(0xf2, &CALLEE, 3, 0))
        .account(CALLEE, word(0), &[0x34, 0x60, 0x07, 0x55]);
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    assert_eq!(run.slot(CALLER, 0), U256::ONE);
    assert_eq!(run.slot(CALLER, 7), word(3));
    assert_eq!(run.account(CALLER).unwrap().balance, word(10));
    assert!(run.logs.is_empty());

    // DELEGATECALL keeps the caller's caller and value: CALLER and CALLVALUE seen by the code.
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &caller_code(0xf4, &CALLEE, 0, 0))
        .account(
            CALLEE,
            word(0),
            &[0x33, 0x60, 0x08, 0x55, 0x34, 0x60, 0x09, 0x55],
        );
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 4, &[]);
    assert!(executed(&run).succeeded);
    let sender = run.sender;
    let mut sender_word = [0u8; 32];
    sender_word[12..].copy_from_slice(&sender.0);
    assert_eq!(run.slot(CALLER, 8), U256::from_be_bytes(&sender_word));
    assert_eq!(run.slot(CALLER, 9), word(4));
    assert!(run.account(CALLEE).unwrap().code_hash != KECCAK_EMPTY);
}

/// A contract that counts its depth in transient storage, keeps its own depth on the stack,
/// calls itself with all its gas through `op` (with one wei for a CALL with `value`), and at
/// depth 1 stores the deepest count in slot 0.
pub fn self_caller(op: u8, value: bool) -> Vec<u8> {
    let mut code = vec![0x5f, 0x5c, 0x60, 0x01, 0x01, 0x80, 0x5f, 0x5d];
    code.extend([0x5f, 0x5f, 0x5f, 0x5f]);
    if op == 0xf1 {
        code.extend(if value { vec![0x60, 0x01] } else { vec![0x5f] });
    }
    code.extend([0x30, 0x5a, op, 0x50, 0x60, 0x01, 0x14]);
    let store = code.len() as u8 + 4;
    code.extend([0x60, store, 0x57, 0x00, 0x5b, 0x5f, 0x5c, 0x5f, 0x55, 0x00]);
    code
}

#[test]
fn a_self_call_nests_until_its_gas_runs_out() {
    let mut depths = Vec::new();
    for (op, value) in [(0xf1, false), (0xf1, true), (0xf4, false)] {
        let mut source = Source::default();
        source.account(CALLER, word(1), &self_caller(op, value));
        let mut run = common::run(source, Some(&CALLER), 30_000_000, 0, &[]);
        assert!(executed(&run).succeeded);
        depths.push(run.slot(CALLER, 0).to_u64().unwrap());
    }
    // The 63/64 rule stops it far short of 1,024: near 64 ln(2^24 / (64 x 327) + 1), 425, for
    // the 327 gas a level spends, and near 64 ln(2^24 / (64 x 9,327) + 1), 214, when each
    // level pays 9,000 more to send a wei.
    assert!((400..450).contains(&depths[0]), "{depths:?}");
    assert!((200..230).contains(&depths[1]), "{depths:?}");
    assert!((400..450).contains(&depths[2]), "{depths:?}");
}

/// RETURN of what ADDRESS, CALLER, CALLVALUE and ORIGIN push, one word each.
const REPORTER: [u8; 19] = [
    0x30, 0x5f, 0x52, 0x33, 0x60, 0x20, 0x52, 0x34, 0x60, 0x40, 0x52, 0x32, 0x60, 0x60, 0x52, 0x60,
    0x80, 0x5f, 0xf3,
];

/// Twenty bytes counting up from `first`, so a byte out of place changes the word.
fn counting(first: u8) -> Address {
    Address(std::array::from_fn(|index| first.wrapping_add(index as u8)))
}

fn address_word(address: &Address) -> U256 {
    let mut bytes = [0u8; 32];
    bytes[12..].copy_from_slice(&address.0);
    U256::from_be_bytes(&bytes)
}

/// `vm/instructions/system.py`: a CALL or STATICCALL child runs at the callee for its caller,
/// CALLCODE at the caller with the value sent, DELEGATECALL at the caller with the caller's own
/// caller and value, and a created contract at its new address; ORIGIN is the sender in every
/// frame. The caller reads its own ADDRESS, CALLER and CALLVALUE before its child and again
/// after it.
#[test]
fn each_frame_pushes_its_own_address_caller_and_value() {
    let parent = counting(0x11);
    let child = counting(0x31);
    for op in [0xf1, 0xf2, 0xf4, 0xfa, 0xf0, 0xf5] {
        let creates = matches!(op, 0xf0 | 0xf5);
        // ADDRESS, CALLER and CALLVALUE kept on the stack for slots 8..=10.
        let mut code = vec![0x30, 0x33, 0x34];
        if creates {
            // The initcode is the call data: CREATE(9, 0, size) or CREATE2 with salt 0, its
            // address in slot 0.
            code.extend([0x36, 0x5f, 0x5f, 0x37]);
            if op == 0xf5 {
                code.push(0x5f);
            }
            code.extend([0x36, 0x5f, 0x60, 0x09, op, 0x5f, 0x55]);
        } else {
            // The child's four words land in memory 0..128, then in slots 1..=4.
            code.extend(caller_code(op, &child, 9, 0x80));
            for (offset, slot) in [(0x00, 1), (0x20, 2), (0x40, 3), (0x60, 4)] {
                code.extend([0x60, offset, 0x51, 0x60, slot, 0x55]);
            }
        }
        code.extend([
            0x30, 0x60, 5, 0x55, 0x33, 0x60, 6, 0x55, 0x34, 0x60, 7, 0x55,
        ]);
        code.extend([0x60, 10, 0x55, 0x60, 9, 0x55, 0x60, 8, 0x55]);
        let mut source = Source::default();
        source
            .account(parent, word(100), &code)
            .account(child, word(0), &REPORTER);
        let data: &[u8] = if creates { &REPORTER } else { &[] };
        let mut run = common::run(source, Some(&parent), 30_000_000, 4, data);
        assert!(executed(&run).succeeded, "{op:#04x}");
        let sender = run.sender;
        let (reported, address, caller, value): (Vec<U256>, _, _, _) = if creates {
            // The deployed code is the initcode's four words.
            let created = Address::from_slice(&run.slot(parent, 0).to_be_bytes()[12..]).unwrap();
            assert_ne!(created, Address::ZERO, "{op:#04x}");
            let code = run.code(created);
            assert_eq!(code.len(), 128, "{op:#04x}");
            let words = code
                .chunks(32)
                .map(|chunk| U256::from_be_bytes(chunk.try_into().unwrap()))
                .collect();
            (words, created, parent, 9)
        } else {
            assert_eq!(run.slot(parent, 0), U256::ONE, "{op:#04x}");
            let words = (1..=4).map(|slot| run.slot(parent, slot)).collect();
            match op {
                0xf2 => (words, parent, parent, 9),
                0xf4 => (words, parent, sender, 4),
                0xfa => (words, child, parent, 0),
                _ => (words, child, parent, 9),
            }
        };
        let expected = [
            address_word(&address),
            address_word(&caller),
            word(value),
            address_word(&sender),
        ];
        assert_eq!(reported, expected, "{op:#04x}");
        let own = [address_word(&parent), address_word(&sender), word(4)];
        let after: Vec<U256> = (5..=7).map(|slot| run.slot(parent, slot)).collect();
        let before: Vec<U256> = (8..=10).map(|slot| run.slot(parent, slot)).collect();
        assert_eq!((after, before), (own.to_vec(), own.to_vec()), "{op:#04x}");
    }
}

/// Returns SELFBALANCE as one word.
const BALANCE_REPORTER: [u8; 7] = [0x47, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3];

/// MLOAD of the word at memory 0, then SSTORE to `slot`.
fn store_returned(code: &mut Vec<u8>, slot: u8) {
    code.extend([0x5f, 0x51, 0x60, slot, 0x55]);
}

/// `self_balance` reads the account the frame runs at, as it stands then: the caller's before
/// and after a CALL that sent 9 wei, the callee's with those 9 in a CALL or STATICCALL child,
/// and the caller's own in a DELEGATECALL or CALLCODE child, which runs at the caller's address.
#[test]
fn selfbalance_reads_the_account_each_frame_runs_at() {
    let mut code = vec![0x47, 0x60, 0x01, 0x55];
    code.extend(caller_code(0xf1, &CALLEE, 9, 0x20));
    store_returned(&mut code, 2);
    code.extend([0x47, 0x60, 0x03, 0x55]);
    for (op, value, slot) in [(0xf4, 0, 4), (0xf2, 3, 5), (0xfa, 0, 6)] {
        code.extend(caller_code(op, &CALLEE, value, 0x20));
        store_returned(&mut code, slot);
    }
    let mut source = Source::default();
    source
        .account(CALLER, word(100), &code)
        .account(CALLEE, word(0), &BALANCE_REPORTER);
    let mut run = common::run(source, Some(&CALLER), 30_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    let slots: Vec<U256> = (0..=6).map(|slot| run.slot(CALLER, slot)).collect();
    assert_eq!(slots, [1, 100, 9, 91, 91, 91, 9].map(word));
}

/// SELFBALANCE reads the same twice in a row, and anew after each call that moved the frame's
/// balance: 7 wei to an account without code and 5 to IDENTITY, both made in place, then a
/// DELEGATECALL whose code self-destructs, at the caller's address, to BENEFICIARY.
#[test]
fn selfbalance_reads_anew_after_each_call_in_place_or_not() {
    const WITHOUT_CODE: Address = Address([0xe0; 20]);
    let mut identity = [0; 20];
    identity[19] = 4;
    let mut destructs = Vec::new();
    push_address(&mut destructs, &BENEFICIARY);
    destructs.push(0xff);
    let mut code = vec![0x47, 0x47, 0x60, 0x01, 0x55, 0x60, 0x02, 0x55];
    let calls = [
        (0xf1, WITHOUT_CODE, 7, 3),
        (0xf1, Address(identity), 5, 4),
        (0xf4, CALLEE, 0, 5),
    ];
    for (op, to, value, slot) in calls {
        code.extend(caller_code(op, &to, value, 0));
        code.extend([0x47, 0x60, slot, 0x55]);
    }
    let mut source = Source::default();
    source
        .account(CALLER, word(100), &code)
        .account(WITHOUT_CODE, word(0), &[])
        .account(CALLEE, word(0), &destructs);
    let mut run = common::run(source, Some(&CALLER), 30_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    let slots: Vec<U256> = (0..=5).map(|slot| run.slot(CALLER, slot)).collect();
    assert_eq!(slots, [1, 100, 100, 93, 88, 0].map(word));
    assert_eq!(run.account(WITHOUT_CODE).unwrap().balance, word(7));
    assert_eq!(run.account(BENEFICIARY).unwrap().balance, word(88));
}

/// A child creates an account with 5 of its 50 wei, reads it, and reverts: inside the child
/// BALANCE of the new account is 5 and SELFBALANCE 45; after the revert the new account is
/// gone and the child holds its 50 again, as its caller reads them.
#[test]
fn balances_read_inside_a_reverted_creation_are_undone_with_it() {
    // The initcode stores its own balance and deploys nothing.
    let init = [0x47, 0x5f, 0x55, 0x00];
    // MSTORE the initcode at 28..32, CREATE(5, 28, 4); then BALANCE(new) at memory 0,
    // SELFBALANCE at 32, the new address at 64, and REVERT(0, 96).
    let mut child = vec![0x63];
    child.extend(init);
    child.extend([0x5f, 0x52, 0x60, 0x04, 0x60, 0x1c, 0x60, 0x05, 0xf0]);
    child.extend([
        0x80, 0x31, 0x5f, 0x52, 0x47, 0x60, 0x20, 0x52, 0x60, 0x40, 0x52,
    ]);
    child.extend([0x60, 0x60, 0x5f, 0xfd]);
    // The caller stores the three reverted words in slots 1..=3, then BALANCE of the new
    // account, BALANCE of the child and its own SELFBALANCE in slots 4..=6.
    let mut code = caller_code(0xf1, &CALLEE, 0, 0x60);
    for (offset, slot) in [(0x00, 1), (0x20, 2), (0x40, 3)] {
        code.extend([0x60, offset, 0x51, 0x60, slot, 0x55]);
    }
    code.extend([0x60, 0x40, 0x51, 0x31, 0x60, 0x04, 0x55]);
    push_address(&mut code, &CALLEE);
    code.extend([0x31, 0x60, 0x05, 0x55, 0x47, 0x60, 0x06, 0x55]);
    let created = {
        let mut encoding = vec![0xd6, 0x94];
        encoding.extend(CALLEE.0);
        encoding.push(0x01);
        Address::from_slice(&HostCrypto.keccak256(&encoding).0[12..]).unwrap()
    };
    let mut source = Source::default();
    source
        .account(CALLER, word(100), &code)
        .account(CALLEE, word(50), &child);
    let mut run = common::run(source, Some(&CALLER), 30_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    let slots: Vec<U256> = (0..=6).map(|slot| run.slot(CALLER, slot)).collect();
    let expected = [
        word(0),
        word(5),
        word(45),
        address_word(&created),
        word(0),
        word(50),
        word(100),
    ];
    assert_eq!(slots, expected);
    assert!(run.account(created).is_none());
}

/// A contract of the pre-state that self-destructs keeps its code (EIP-6780) but not its 50
/// wei: SELFBALANCE in a later call to it and BALANCE from its caller read 0, and the
/// beneficiary holds the 50.
#[test]
fn selfbalance_after_a_selfdestruct_reads_the_balance_it_left() {
    // With call data it self-destructs to BENEFICIARY; without, it reports SELFBALANCE.
    let mut destructible = vec![0x36, 0x15, 0x60, 27, 0x57];
    push_address(&mut destructible, &BENEFICIARY);
    destructible.extend([0xff, 0x5b]);
    assert_eq!(destructible.len(), 28);
    destructible.extend(BALANCE_REPORTER);
    let mut code = caller_code(0xf1, &CALLEE, 0, 0x20);
    store_returned(&mut code, 1);
    // CALL(GAS, CALLEE, 0, in 0..1, out 0..0), its status dropped.
    code.extend([0x5f, 0x5f, 0x60, 0x01, 0x5f, 0x5f]);
    push_address(&mut code, &CALLEE);
    code.extend([0x5a, 0xf1, 0x50]);
    for (address, slot) in [(CALLEE, 2), (BENEFICIARY, 3)] {
        push_address(&mut code, &address);
        code.extend([0x31, 0x60, slot, 0x55]);
    }
    code.extend(caller_code(0xf1, &CALLEE, 0, 0x20));
    store_returned(&mut code, 4);
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &code)
        .account(CALLEE, word(50), &destructible);
    let mut run = common::run(source, Some(&CALLER), 30_000_000, 0, &[]);
    assert!(executed(&run).succeeded);
    let slots: Vec<U256> = (1..=4).map(|slot| run.slot(CALLER, slot)).collect();
    assert_eq!(slots, [50, 0, 50, 0].map(word));
    assert_eq!(run.code(CALLEE), destructible);
}
