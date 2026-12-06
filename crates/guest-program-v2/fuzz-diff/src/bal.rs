//! Block access lists as the executors report them (`block_access_lists.py`'s `BlockAccessList`),
//! read from their RLP encoding or built from an oracle's own type, and compared account by
//! account. The guest's list is read in the order the guest encoded it, so a list it sorts
//! wrongly differs from the sorted list of an oracle on its `order` field.

use std::collections::BTreeMap;

use primitives::{Address, U256};

use crate::case::{hex, quantity};
use crate::json::Json;
use crate::outcome::Difference;

/// One account of a block access list, its lists as encoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountBal {
    pub storage_changes: Vec<(U256, Vec<(u32, U256)>)>,
    pub storage_reads: Vec<U256>,
    pub balance_changes: Vec<(u32, U256)>,
    pub nonce_changes: Vec<(u32, u64)>,
    pub code_changes: Vec<(u32, Vec<u8>)>,
}

/// A block access list: its accounts in the order given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bal {
    pub accounts: Vec<(Address, AccountBal)>,
}

impl Bal {
    /// The list in the spec's order (`_build_from_builder`): accounts by address, slots and
    /// reads by slot, every change list by index.
    pub fn sorted(&self) -> Bal {
        let mut accounts = self.accounts.clone();
        accounts.sort_by_key(|(address, _)| *address);
        for (_, account) in &mut accounts {
            account.storage_changes.sort_by_key(|(slot, _)| *slot);
            for (_, changes) in &mut account.storage_changes {
                changes.sort_by_key(|(index, _)| *index);
            }
            account.storage_reads.sort();
            account.balance_changes.sort_by_key(|(index, _)| *index);
            account.nonce_changes.sort_by_key(|(index, _)| *index);
            account.code_changes.sort_by_key(|(index, _)| *index);
        }
        Bal { accounts }
    }

    /// The list without `addresses`: a block's list less the accounts only its system calls
    /// touch. Any change left at another index than the transaction's shows as a difference.
    pub fn without(&self, addresses: &[Address]) -> Bal {
        let accounts = self
            .accounts
            .iter()
            .filter(|(address, _)| !addresses.contains(address))
            .cloned()
            .collect();
        Bal { accounts }
    }

    pub fn to_json(&self) -> Json {
        let pairs = |items: Vec<(u32, String)>| {
            Json::Array(
                items
                    .into_iter()
                    .map(|(index, value)| {
                        Json::Array(vec![Json::Number(index.to_string()), Json::str(value)])
                    })
                    .collect(),
            )
        };
        let word = |value: &U256| quantity(&value.to_be_bytes());
        Json::Array(
            self.accounts
                .iter()
                .map(|(address, account)| {
                    Json::object(vec![
                        ("address", Json::str(hex(&address.0))),
                        (
                            "storageChanges",
                            Json::Array(
                                account
                                    .storage_changes
                                    .iter()
                                    .map(|(slot, changes)| {
                                        Json::Array(vec![
                                            Json::str(word(slot)),
                                            pairs(
                                                changes
                                                    .iter()
                                                    .map(|(index, value)| (*index, word(value)))
                                                    .collect(),
                                            ),
                                        ])
                                    })
                                    .collect(),
                            ),
                        ),
                        (
                            "storageReads",
                            Json::Array(
                                account
                                    .storage_reads
                                    .iter()
                                    .map(|slot| Json::str(word(slot)))
                                    .collect(),
                            ),
                        ),
                        (
                            "balanceChanges",
                            pairs(
                                account
                                    .balance_changes
                                    .iter()
                                    .map(|(index, value)| (*index, word(value)))
                                    .collect(),
                            ),
                        ),
                        (
                            "nonceChanges",
                            pairs(
                                account
                                    .nonce_changes
                                    .iter()
                                    .map(|(index, value)| (*index, format!("{value:#x}")))
                                    .collect(),
                            ),
                        ),
                        (
                            "codeChanges",
                            pairs(
                                account
                                    .code_changes
                                    .iter()
                                    .map(|(index, code)| (*index, hex(code)))
                                    .collect(),
                            ),
                        ),
                    ])
                })
                .collect(),
        )
    }
}

/// Every difference between two lists: `bal:order` when `left` is not in the spec's order,
/// then per account, an account in one list only or each of its lists that differs.
pub fn compare(left: &Bal, right: &Bal, differences: &mut Vec<Difference>) {
    let left_sorted = left.sorted();
    if left_sorted != *left {
        differences.push(Difference::new("bal:order", "unsorted", "sorted"));
    }
    let right_sorted = right.sorted();
    if right_sorted != *right {
        differences.push(Difference::new("bal:order", "sorted", "unsorted"));
    }
    let left: BTreeMap<&Address, &AccountBal> =
        left_sorted.accounts.iter().map(|(a, b)| (a, b)).collect();
    let right: BTreeMap<&Address, &AccountBal> =
        right_sorted.accounts.iter().map(|(a, b)| (a, b)).collect();
    let addresses: std::collections::BTreeSet<&&Address> =
        left.keys().chain(right.keys()).collect();
    for address in addresses {
        let at = hex(&address.0);
        match (left.get(*address), right.get(*address)) {
            (Some(_), None) => {
                differences.push(Difference::new(format!("bal:{at}"), "present", "absent"))
            }
            (None, Some(_)) => {
                differences.push(Difference::new(format!("bal:{at}"), "absent", "present"))
            }
            (Some(a), Some(b)) => {
                let mut field = |name: &str, x: String, y: String| {
                    if x != y {
                        differences.push(Difference::new(format!("bal:{at}:{name}"), x, y));
                    }
                };
                field(
                    "storage_changes",
                    format!("{:?}", a.storage_changes),
                    format!("{:?}", b.storage_changes),
                );
                field(
                    "storage_reads",
                    format!("{:?}", a.storage_reads),
                    format!("{:?}", b.storage_reads),
                );
                field(
                    "balance_changes",
                    format!("{:?}", a.balance_changes),
                    format!("{:?}", b.balance_changes),
                );
                field(
                    "nonce_changes",
                    format!("{:?}", a.nonce_changes),
                    format!("{:?}", b.nonce_changes),
                );
                field(
                    "code_changes",
                    format!(
                        "{:?}",
                        a.code_changes
                            .iter()
                            .map(|(index, code)| (*index, hex(code)))
                            .collect::<Vec<_>>()
                    ),
                    format!(
                        "{:?}",
                        b.code_changes
                            .iter()
                            .map(|(index, code)| (*index, hex(code)))
                            .collect::<Vec<_>>()
                    ),
                );
            }
            (None, None) => {}
        }
    }
}

/// An RLP item: a byte string or a list of items.
enum Item<'a> {
    Bytes(&'a [u8]),
    List(Vec<Item<'a>>),
}

/// The item at the start of `input` and the bytes after it.
fn item(input: &[u8]) -> Result<(Item<'_>, &[u8]), String> {
    let (&first, rest) = input.split_first().ok_or("truncated")?;
    let take = |rest: &'_ [u8], len_of_len: usize| -> Result<(usize, usize), String> {
        let bytes = rest.get(..len_of_len).ok_or("truncated length")?;
        let len = bytes
            .iter()
            .try_fold(0usize, |len, byte| {
                len.checked_mul(256).map(|len| len + usize::from(*byte))
            })
            .ok_or("length overflow")?;
        Ok((len_of_len, len))
    };
    let (header, len, is_list) = match first {
        0x00..=0x7f => return Ok((Item::Bytes(&input[..1]), rest)),
        0x80..=0xb7 => (0, usize::from(first - 0x80), false),
        0xb8..=0xbf => {
            let (header, len) = take(rest, usize::from(first - 0xb7))?;
            (header, len, false)
        }
        0xc0..=0xf7 => (0, usize::from(first - 0xc0), true),
        _ => {
            let (header, len) = take(rest, usize::from(first - 0xf7))?;
            (header, len, true)
        }
    };
    let body = rest.get(header..).ok_or("truncated")?;
    let payload = body.get(..len).ok_or("truncated payload")?;
    let after = body.get(len..).ok_or("truncated")?;
    if !is_list {
        return Ok((Item::Bytes(payload), after));
    }
    let mut items = Vec::new();
    let mut remaining = payload;
    while !remaining.is_empty() {
        let (next, tail) = item(remaining)?;
        items.push(next);
        remaining = tail;
    }
    Ok((Item::List(items), after))
}

fn list<'a, 'b>(item: &'b Item<'a>) -> Result<&'b [Item<'a>], String> {
    match item {
        Item::List(items) => Ok(items),
        Item::Bytes(_) => Err("expected a list".into()),
    }
}

fn bytes<'a>(item: &Item<'a>) -> Result<&'a [u8], String> {
    match item {
        Item::Bytes(bytes) => Ok(bytes),
        Item::List(_) => Err("expected a byte string".into()),
    }
}

/// A minimal big-endian integer of at most 32 bytes.
fn integer(item: &Item<'_>) -> Result<U256, String> {
    let bytes = bytes(item)?;
    if bytes.len() > 32 || bytes.first() == Some(&0) {
        return Err(format!("not a minimal integer: {}", hex(bytes)));
    }
    let mut word = [0u8; 32];
    word[32 - bytes.len()..].copy_from_slice(bytes);
    Ok(U256::from_be_bytes(&word))
}

fn index(item: &Item<'_>) -> Result<u32, String> {
    integer(item)?
        .to_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| "index past 32 bits".to_string())
}

fn pairs<T>(
    item: &Item<'_>,
    value: impl Fn(&Item<'_>) -> Result<T, String>,
) -> Result<Vec<(u32, T)>, String> {
    list(item)?
        .iter()
        .map(|pair| match list(pair)? {
            [at, v] => Ok((index(at)?, value(v)?)),
            _ => Err("expected [index, value]".into()),
        })
        .collect()
}

/// A block access list from `rlp.encode(block_access_list)`, every item checked: a list of
/// `[address, storage_changes, storage_reads, balance_changes, nonce_changes, code_changes]`.
pub fn decode(encoded: &[u8]) -> Result<Bal, String> {
    let (top, rest) = item(encoded)?;
    if !rest.is_empty() {
        return Err("bytes after the list".into());
    }
    let mut accounts = Vec::new();
    for account in list(&top)? {
        let [address, changes, reads, balances, nonces, codes] = list(account)? else {
            return Err("an account is not six items".into());
        };
        let address = Address::from_slice(bytes(address)?).ok_or("bad address")?;
        let storage_changes = list(changes)?
            .iter()
            .map(|slot| match list(slot)? {
                [key, changes] => Ok((integer(key)?, pairs(changes, integer)?)),
                _ => Err("expected [slot, changes]".to_string()),
            })
            .collect::<Result<_, String>>()?;
        let storage_reads = list(reads)?
            .iter()
            .map(integer)
            .collect::<Result<_, String>>()?;
        let nonce = |item: &Item<'_>| {
            integer(item)?
                .to_u64()
                .ok_or_else(|| "nonce past 64 bits".to_string())
        };
        accounts.push((
            address,
            AccountBal {
                storage_changes,
                storage_reads,
                balance_changes: pairs(balances, integer)?,
                nonce_changes: pairs(nonces, nonce)?,
                code_changes: pairs(codes, |item| Ok(bytes(item)?.to_vec()))?,
            },
        ));
    }
    Ok(Bal { accounts })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list geth's `evm t8n` v1.17.8 wrote for one call (crasher 0002's case), with the
    /// four request contracts and the beacon-roots contract that its system calls touched.
    const GETH_BLOCK: &str = "f8ecde9400000961ef480eb55e80d19ad83579a64c007002c0c480010203c0c0c0\
        de94000064d678505ad48f8ccb093bc65613800e8282c0c480010203c0c0c0de940000bbddc7ce488642fb5\
        79f8b00f3a590007251c0c480010203c0c0c0de940000bff46984e3725691fa540a8c7589300d8282c0c4\
        80010203c0c0c0da94000f3df6d732807ef1319fb7b8bb8522d0beac02c0c0c0c0c0f838945cbdd86a2fa8\
        dc4bddd8a8f69dba48572eec07fbc0c0dbda019838eff844c78463afe25c3447f140122957c694e477a70c\
        20c3c20101c0da94c0de000000000000000000000000000000000001c0c0c0c0c0";

    #[test]
    fn a_geth_block_list_decodes_and_without_the_system_contracts_is_two_accounts() {
        let bytes = primitives::hex::decode(GETH_BLOCK).unwrap();
        let bal = decode(&bytes).unwrap();
        assert_eq!(bal.accounts.len(), 7);
        assert_eq!(bal.sorted(), bal);
        let request = &bal.accounts[0].1;
        let reads: Vec<u64> = request
            .storage_reads
            .iter()
            .map(|slot| slot.to_u64().unwrap())
            .collect();
        assert_eq!(reads, [0, 1, 2, 3]);
        let system: Vec<Address> = bal.accounts[..5].iter().map(|(a, _)| *a).collect();
        let part = bal.without(&system);
        assert_eq!(part.accounts.len(), 2);
        let sender = &part.accounts[0].1;
        assert_eq!(sender.nonce_changes, [(1, 1)]);
        assert_eq!(sender.balance_changes.len(), 1);
        assert_eq!(part.accounts[1].1, AccountBal::default());
    }

    #[test]
    fn decoding_refuses_what_is_not_a_list_of_accounts() {
        assert!(decode(&[0xc0]).unwrap().accounts.is_empty());
        assert!(decode(&[0xc0, 0x00]).is_err());
        assert!(decode(&[0x80]).is_err());
        // An account of five items.
        assert!(decode(&[0xc6, 0xc5, 0x80, 0xc0, 0xc0, 0xc0, 0xc0]).is_err());
        // A slot with a leading zero byte is no minimal integer.
        let mut account = vec![0x94];
        account.extend([0x11; 20]);
        account.extend([0xc0, 0xc3, 0x82, 0x00, 0x01, 0xc0, 0xc0, 0xc0]);
        let mut encoded = vec![0xc0 + account.len() as u8 + 1, 0xc0 + account.len() as u8];
        encoded.extend(account);
        assert!(decode(&encoded).unwrap_err().contains("minimal"));
    }

    #[test]
    fn comparison_names_the_account_and_list_that_differ() {
        let address = Address([7; 20]);
        let mut left = Bal {
            accounts: vec![(address, AccountBal::default())],
        };
        let right = left.clone();
        let mut differences = Vec::new();
        compare(&left, &right, &mut differences);
        assert!(differences.is_empty());
        left.accounts[0].1.storage_reads.push(U256::ONE);
        left.accounts
            .push((Address([1; 20]), AccountBal::default()));
        compare(&left, &right, &mut differences);
        let fields: Vec<&str> = differences.iter().map(|d| d.field.as_str()).collect();
        assert_eq!(
            fields,
            [
                "bal:order",
                "bal:0x0101010101010101010101010101010101010101",
                "bal:0x0707070707070707070707070707070707070707:storage_reads",
            ]
        );
    }
}
