//! How much of the guest's output must equal the fixture's `.out` (`conformance --compare`). A
//! run of the ZisK ELF judged with the same three modes passes and fails on the same bytes as
//! the host. With `--diff`, the guest's block diff must also equal the spec's `.diff`, line for
//! line.

use std::fmt::Write;

use primitives::{B256, U256, hex};
use trie::BlockDiff;

pub const OUTPUT_SIZE: usize = 43;

/// The `successful_validation` byte, the one `identity` ignores.
const VALIDITY_BYTE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// All 43 bytes.
    Full,
    /// Every byte except the validity byte: root, chain id and schema id.
    Identity,
    /// Only that the guest returned 43 bytes.
    None,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "full" => Some(Self::Full),
            "identity" => Some(Self::Identity),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// `Ok` when `got` passes against `expected` (the `.out` bytes, `None` when the file is
/// missing), otherwise the reason for the `FAIL` line.
pub fn compare(mode: Mode, got: &[u8], expected: Option<&[u8]>) -> Result<(), String> {
    if got.len() != OUTPUT_SIZE {
        return Err(format!("output is {} bytes, not {OUTPUT_SIZE}", got.len()));
    }
    let want = match (mode, expected) {
        (Mode::None, _) => return Ok(()),
        (_, Some(want)) => want,
        (_, None) => return Err("no .out file to compare with".to_string()),
    };
    let matches = match mode {
        // An expected output of another size cannot be split into fields; compared whole, it
        // fails.
        Mode::Identity if want.len() == OUTPUT_SIZE => {
            got[..VALIDITY_BYTE] == want[..VALIDITY_BYTE]
                && got[VALIDITY_BYTE + 1..] == want[VALIDITY_BYTE + 1..]
        }
        _ => got == want,
    };
    if matches {
        Ok(())
    } else {
        Err(format!(
            "output mismatch got={} want={}",
            hex::encode(got),
            hex::encode(want)
        ))
    }
}

/// The block diff in the `.diff` text the spec's `BlockDiff` is written in: `account <address>
/// <nonce> <balance> <code hash>`, or `account <address> deleted`, per account change in replay
/// order; then per address of the storage changes, in replay order, `storage <address>` and a
/// `slot <key> <value>` line per slot in replay order; then `clear <address>` per storage clear,
/// in address order. Integers are lowercase hex without leading zeros (`0` for zero);
/// addresses, keys and hashes are the lowercase hex of their bytes.
pub fn diff_text(diff: &impl BlockDiff) -> String {
    let mut text = String::new();
    for (address, account) in diff.accounts() {
        let _ = match account {
            None => writeln!(text, "account {} deleted", hex::encode(&address.0)),
            Some(account) => writeln!(
                text,
                "account {} {} {} {}",
                hex::encode(&address.0),
                integer(&account.nonce),
                integer(&account.balance),
                hash(&account.code_hash)
            ),
        };
    }
    for address in diff.storage_addresses() {
        let _ = writeln!(text, "storage {}", hex::encode(&address.0));
        for (key, value) in diff.slots(&address) {
            let _ = writeln!(text, "slot {} {}", hash(&key), integer(&value));
        }
    }
    let mut cleared: Vec<_> = diff.cleared().collect();
    cleared.sort_unstable();
    for address in cleared {
        let _ = writeln!(text, "clear {}", hex::encode(&address.0));
    }
    text
}

fn integer(value: &U256) -> String {
    let digits = hex::encode(&value.to_be_bytes());
    match digits.trim_start_matches('0') {
        "" => "0".to_string(),
        digits => digits.to_string(),
    }
}

fn hash(value: &B256) -> String {
    hex::encode(&value.0)
}

/// `Ok` when the guest's block diff `got` (`None` when the guest stopped before the post-state
/// root) equals the spec's `want` (`None` when the spec did, so no `.diff` was written), lines
/// starting with `#` left out; otherwise the reason for the `FAIL` line.
pub fn compare_diff(got: Option<&str>, want: Option<&str>) -> Result<(), String> {
    let (got, want) = match (got, want) {
        (None, None) => return Ok(()),
        (Some(_), None) => {
            return Err("the guest reached the post-state root and the spec did not".to_string());
        }
        (None, Some(_)) => {
            return Err("the spec reached the post-state root and the guest did not".to_string());
        }
        (Some(got), Some(want)) => (got, want),
    };
    let lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect()
    };
    let (got, want) = (lines(got), lines(want));
    for (number, (ours, theirs)) in got.iter().zip(&want).enumerate() {
        if ours != theirs {
            return Err(format!(
                "block diff line {}: got `{ours}` want `{theirs}`",
                number + 1
            ));
        }
    }
    if got.len() != want.len() {
        return Err(format!(
            "block diff has {} lines, the spec's {}",
            got.len(),
            want.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(root: u8, valid: u8, chain_id: u8, schema: [u8; 2]) -> Vec<u8> {
        let mut out = vec![root; 32];
        out.push(valid);
        out.extend([chain_id, 0, 0, 0, 0, 0, 0, 0]);
        out.extend(schema);
        out
    }

    #[test]
    fn modes_parse_from_their_names() {
        assert_eq!(Mode::parse("full"), Some(Mode::Full));
        assert_eq!(Mode::parse("identity"), Some(Mode::Identity));
        assert_eq!(Mode::parse("none"), Some(Mode::None));
        assert_eq!(Mode::parse("Full"), None);
    }

    #[test]
    fn full_compares_every_byte() {
        let want = output(1, 1, 7, [0x01, 0x15]);
        assert_eq!(compare(Mode::Full, &want, Some(&want)), Ok(()));
        let flag = output(1, 0, 7, [0x01, 0x15]);
        let error = compare(Mode::Full, &flag, Some(&want)).unwrap_err();
        assert!(error.starts_with("output mismatch got="), "{error}");
        assert!(error.contains(&hex::encode(&want)), "{error}");
    }

    #[test]
    fn identity_ignores_only_the_validity_byte() {
        let want = output(1, 1, 7, [0x01, 0x15]);
        assert_eq!(
            compare(Mode::Identity, &output(1, 0, 7, [0x01, 0x15]), Some(&want)),
            Ok(())
        );
        for wrong in [
            output(2, 1, 7, [0x01, 0x15]),
            output(1, 1, 8, [0x01, 0x15]),
            output(1, 1, 7, [0x15, 0x01]),
        ] {
            assert!(compare(Mode::Identity, &wrong, Some(&want)).is_err());
        }
        let mut last_root_byte = want.clone();
        last_root_byte[31] ^= 1;
        assert!(compare(Mode::Identity, &last_root_byte, Some(&want)).is_err());
        let mut first_chain_byte = want.clone();
        first_chain_byte[33] ^= 1;
        assert!(compare(Mode::Identity, &first_chain_byte, Some(&want)).is_err());
    }

    #[test]
    fn identity_against_an_odd_sized_expectation_compares_whole() {
        let got = output(0, 0, 0, [0, 0]);
        assert!(compare(Mode::Identity, &got, Some(&got[..42])).is_err());
    }

    #[test]
    fn none_checks_only_the_size() {
        let got = output(5, 1, 1, [1, 1]);
        let other = output(6, 0, 2, [2, 2]);
        assert_eq!(compare(Mode::None, &got, Some(&other)), Ok(()));
        assert_eq!(compare(Mode::None, &got, None), Ok(()));
        assert!(compare(Mode::None, &got[..42], None).is_err());
    }

    struct TestDiff {
        accounts: Vec<(primitives::Address, Option<trie::Account>)>,
        storage: Vec<(primitives::Address, Vec<(B256, U256)>)>,
        cleared: Vec<primitives::Address>,
    }

    impl BlockDiff for TestDiff {
        fn accounts(&self) -> impl Iterator<Item = (primitives::Address, Option<trie::Account>)> {
            self.accounts.iter().copied()
        }

        fn storage_addresses(&self) -> impl Iterator<Item = primitives::Address> {
            self.storage.iter().map(|(address, _)| *address)
        }

        fn slots(&self, address: &primitives::Address) -> impl Iterator<Item = (B256, U256)> {
            self.storage
                .iter()
                .filter(move |(owner, _)| owner == address)
                .flat_map(|(_, slots)| slots.iter().copied())
        }

        fn cleared(&self) -> impl Iterator<Item = primitives::Address> {
            self.cleared.iter().copied()
        }

        fn is_cleared(&self, address: &primitives::Address) -> bool {
            self.cleared.contains(address)
        }

        fn has_account_change(&self, address: &primitives::Address) -> bool {
            self.accounts.iter().any(|(changed, _)| changed == address)
        }

        fn has_storage_changes(&self, address: &primitives::Address) -> bool {
            self.storage.iter().any(|(owner, _)| owner == address)
        }
    }

    #[test]
    fn diff_text_keeps_replay_order_and_sorts_clears() {
        let a = primitives::Address([0xaa; 20]);
        let b = primitives::Address([0x0b; 20]);
        let account = trie::Account {
            nonce: U256::from_u64(1),
            balance: U256::ZERO,
            code_hash: B256([0x22; 32]),
        };
        let diff = TestDiff {
            accounts: vec![(a, Some(account)), (b, None)],
            storage: vec![
                (b, vec![(B256([2; 32]), U256::from_u64(0x1f0))]),
                (
                    a,
                    vec![(B256([9; 32]), U256::ZERO), (B256([1; 32]), U256::ONE)],
                ),
            ],
            cleared: vec![a, b],
        };
        let text = diff_text(&diff);
        let expected = [
            format!("account {} 1 0 {}", "aa".repeat(20), "22".repeat(32)),
            format!("account {} deleted", "0b".repeat(20)),
            format!("storage {}", "0b".repeat(20)),
            format!("slot {} 1f0", "02".repeat(32)),
            format!("storage {}", "aa".repeat(20)),
            format!("slot {} 0", "09".repeat(32)),
            format!("slot {} 1", "01".repeat(32)),
            format!("clear {}", "0b".repeat(20)),
            format!("clear {}", "aa".repeat(20)),
        ];
        assert_eq!(text.lines().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn diffs_compare_line_by_line_without_comments() {
        let want = "# the spec's diff of input 00\naccount x deleted\nstorage y\n";
        assert_eq!(
            compare_diff(Some("account x deleted\nstorage y\n"), Some(want)),
            Ok(())
        );
        let error = compare_diff(Some("storage y\naccount x deleted\n"), Some(want)).unwrap_err();
        assert!(error.starts_with("block diff line 1:"), "{error}");
        let error = compare_diff(Some("account x deleted\n"), Some(want)).unwrap_err();
        assert_eq!(error, "block diff has 1 lines, the spec's 2");
        assert_eq!(compare_diff(None, None), Ok(()));
        assert!(compare_diff(Some(""), None).is_err());
        assert!(compare_diff(None, Some(want)).is_err());
    }

    #[test]
    fn missing_expectation_fails_a_comparing_mode() {
        let got = output(0, 0, 0, [0, 0]);
        assert!(compare(Mode::Full, &got, None).is_err());
        assert!(compare(Mode::Identity, &got, None).is_err());
    }
}
