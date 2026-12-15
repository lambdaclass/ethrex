//! `evm::test_vector::run` on evm-test inputs converted from the Amsterdam state tests of
//! `tests@v21.0.0`, against roots the fixtures commit to.
//!
//! `state-tests.json` holds state tests whose transaction is rejected, so the expected
//! post-state root in their `.out` is the spec's root of the pre-state. `post-states.json` holds
//! entries built from a post-state: each entry's post-state as the pre-state, with the entry's
//! `hash` as the expected root, which brings states with tens of slots; its transaction, already
//! applied, is rejected on a nonce the sender has passed. Each runs to the fixture's output, all
//! 66 bytes. Each file records the `post_state` flag and the test filters its entries were
//! selected with.

use crypto::HostCrypto;
use evm::test_vector::{Outcome, Vector, parse, run};
use primitives::hex;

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
            // Every field is a quoted string without quotes inside, so the fields are the odd
            // pieces of a split on '"'.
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

fn check(text: &str) {
    for fixture in fixtures(text) {
        let expected = &fixture.expected;
        assert_eq!(expected.len(), 66, "{}", fixture.name);
        assert_eq!(expected[0], 0, "{}", fixture.name);
        assert_eq!(expected[65], 1, "{} is not a rejected entry", fixture.name);
        let outcome = run(&fixture.input, &HostCrypto);
        assert!(
            matches!(outcome, Outcome::State(output) if output.rejected),
            "{}: {outcome:?}",
            fixture.name
        );
        assert_eq!(&outcome.encode(), expected, "{}", fixture.name);
    }
}

#[test]
fn rejected_state_tests_block_with_the_spec_pre_state_root() {
    let text = include_str!("data/state-tests.json");
    check(text);
    // The two hold code, storage and several accounts, so each part of a record is read.
    for fixture in fixtures(text) {
        let Ok(Vector::StateTest(test)) = parse(&fixture.input) else {
            panic!("{} is not a state test", fixture.name);
        };
        assert!(test.accounts.len() >= 3, "{}", fixture.name);
        assert!(
            test.accounts.iter().any(|account| !account.code.is_empty()),
            "{}",
            fixture.name
        );
        assert!(
            test.accounts.iter().any(|account| account.slot_count() > 0),
            "{}",
            fixture.name
        );
        assert!(!test.transaction.is_empty(), "{}", fixture.name);
    }
}

#[test]
fn post_states_as_pre_states_give_the_fixture_roots() {
    let text = include_str!("data/post-states.json");
    check(text);
    let slots: usize = fixtures(text)
        .iter()
        .map(|fixture| match parse(&fixture.input) {
            Ok(Vector::StateTest(test)) => test
                .accounts
                .iter()
                .map(|account| account.slot_count())
                .sum::<usize>(),
            other => panic!("{}: {other:?}", fixture.name),
        })
        .sum();
    assert!(slots >= 40, "{slots} slots");
}

#[test]
fn a_changed_storage_value_changes_the_root() {
    let fixture = fixtures(include_str!("data/post-states.json"))
        .into_iter()
        .next()
        .unwrap();
    let Ok(Vector::StateTest(test)) = parse(&fixture.input) else {
        panic!("not a state test");
    };
    // The last byte of the first slot value of the first account with storage.
    let mut offset = 8 + 408 + 8;
    let mut value_end = None;
    for account in &test.accounts {
        offset += 32 + 64 + account.code.len().next_multiple_of(8);
        if account.slot_count() > 0 {
            value_end = Some(offset + 64);
            break;
        }
        offset += 64 * account.slot_count();
    }
    let mut changed = fixture.input.clone();
    changed[value_end.expect("an account with storage") - 1] ^= 1;
    let Outcome::State(output) = run(&changed, &HostCrypto) else {
        panic!("a changed value no longer parses");
    };
    assert!(output.rejected);
    assert_ne!(&output.post_state_root.0[..], &fixture.expected[1..33]);
}
