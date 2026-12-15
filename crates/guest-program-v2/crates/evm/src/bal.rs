//! The block access list (EIP-7928; `block_access_lists.py`): the records the state overlay
//! keeps of each block access index's changes, and the list's encoding.
//!
//! The overlay records reads as flags on its own entries and a change as one record per index
//! and account or slot, written when a transaction is incorporated
//! ([`crate::state::State::commit_transaction`]). A change that a later incorporation at the
//! same index undoes clears its field instead of removing the record. Encoding gathers, sorts
//! and writes it all once, at the end of the block ([`crate::state::State::block_access_list`]).

use alloc::vec::Vec;

use primitives::{Address, B256, U256, rlp};

use crate::state::SlotKey;

/// An account's changes at one block access index; `None` where the index leaves the field
/// where it found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AccountChange {
    pub address: Address,
    /// The account's entry in the state's account table, its id in the block access list's
    /// ordering ([`crate::bal_order::AddressIds`]).
    pub entry: u32,
    pub index: u32,
    pub balance: Option<U256>,
    pub nonce: Option<u64>,
    /// The code's hash; its bytes are written when the list is encoded.
    pub code: Option<B256>,
}

impl AccountChange {
    pub fn is_empty(&self) -> bool {
        self.balance.is_none() && self.nonce.is_none() && self.code.is_none()
    }
}

/// A slot's value after one block access index, or `None` where the index left it unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotChange {
    pub key: SlotKey,
    pub index: u32,
    pub value: Option<U256>,
}

/// What the list holds, gathered and sorted: the accounts by address, slot changes by slot then
/// index, reads by slot (without the slots that changed), account changes by address then
/// index.
pub(crate) struct Sorted<'s> {
    pub addresses: &'s [Address],
    /// Each with a value.
    pub slot_changes: &'s [(SlotKey, u32, U256)],
    pub reads: &'s [SlotKey],
    /// Each with a field set.
    pub account_changes: &'s [AccountChange],
}

/// The lists gathered and sorted, and, when the gathering counted them, how many slot
/// changes, reads and account changes each address holds, in the lists' order.
pub(crate) struct Lists {
    pub addresses: Vec<Address>,
    pub slot_changes: Vec<(SlotKey, u32, U256)>,
    pub reads: Vec<SlotKey>,
    pub account_changes: Vec<AccountChange>,
    pub counts: Vec<[usize; 3]>,
}

impl Lists {
    pub(crate) fn sorted(&self) -> Sorted<'_> {
        Sorted {
            addresses: &self.addresses,
            slot_changes: &self.slot_changes,
            reads: &self.reads,
            account_changes: &self.account_changes,
        }
    }
}

fn slot_len(key: &SlotKey) -> usize {
    rlp::u256_len(&U256::from_be_bytes(&key.key.0))
}

/// The items of one account, each a run of its sorted list.
struct Account<'s> {
    address: Address,
    slot_changes: &'s [(SlotKey, u32, U256)],
    reads: &'s [SlotKey],
    changes: &'s [AccountChange],
}

/// The payload lengths of an account's lists, and of the account.
struct Lengths {
    storage_changes: usize,
    reads: usize,
    balances: usize,
    nonces: usize,
    codes: usize,
    account: usize,
}

/// The length of the run of `changes` that share the first one's slot.
fn first_run_len(changes: &[(SlotKey, u32, U256)]) -> usize {
    match changes.first() {
        Some((key, ..)) => changes
            .iter()
            .position(|(other, ..)| other != key)
            .unwrap_or(changes.len()),
        None => 0,
    }
}

fn change_payload(index: u32, value: &U256) -> usize {
    rlp::u64_len(u64::from(index)) + rlp::u256_len(value)
}

/// `[slot, [[index, value], ...]]`'s payload for the slot whose changes are `run`.
fn slot_changes_payload(run: &[(SlotKey, u32, U256)]) -> usize {
    let changes: usize = run
        .iter()
        .map(|(_, index, value)| rlp::list_len(change_payload(*index, value)))
        .sum();
    run.first().map_or(0, |(key, ..)| slot_len(key)) + rlp::list_len(changes)
}

impl Account<'_> {
    fn lengths<'c>(&self, code: &impl Fn(&B256) -> Option<&'c [u8]>) -> Option<Lengths> {
        let mut storage_changes = 0;
        let mut rest = self.slot_changes;
        while !rest.is_empty() {
            let (run, tail) = rest.split_at(first_run_len(rest));
            storage_changes += rlp::list_len(slot_changes_payload(run));
            rest = tail;
        }
        let reads = self.reads.iter().map(slot_len).sum();
        let mut balances = 0;
        let mut nonces = 0;
        let mut codes = 0;
        for change in self.changes {
            let index = rlp::u64_len(u64::from(change.index));
            if let Some(balance) = &change.balance {
                balances += rlp::list_len(index + rlp::u256_len(balance));
            }
            if let Some(nonce) = change.nonce {
                nonces += rlp::list_len(index + rlp::u64_len(nonce));
            }
            if let Some(hash) = &change.code {
                codes += rlp::list_len(index + rlp::bytes_len(code(hash)?));
            }
        }
        let account = rlp::bytes_len(&self.address.0)
            + rlp::list_len(storage_changes)
            + rlp::list_len(reads)
            + rlp::list_len(balances)
            + rlp::list_len(nonces)
            + rlp::list_len(codes);
        Some(Lengths {
            storage_changes,
            reads,
            balances,
            nonces,
            codes,
            account,
        })
    }

    fn write<'c>(
        &self,
        lengths: &Lengths,
        code: &impl Fn(&B256) -> Option<&'c [u8]>,
        out: &mut Vec<u8>,
    ) -> Option<()> {
        rlp::write_list_header(out, lengths.account);
        rlp::write_bytes(out, &self.address.0);
        rlp::write_list_header(out, lengths.storage_changes);
        let mut rest = self.slot_changes;
        while let Some((key, ..)) = rest.first() {
            let (run, tail) = rest.split_at(first_run_len(rest));
            rlp::write_list_header(out, slot_changes_payload(run));
            rlp::write_u256(out, &U256::from_be_bytes(&key.key.0));
            let changes = run
                .iter()
                .map(|(_, index, value)| rlp::list_len(change_payload(*index, value)))
                .sum();
            rlp::write_list_header(out, changes);
            for (_, index, value) in run {
                rlp::write_list_header(out, change_payload(*index, value));
                rlp::write_u64(out, u64::from(*index));
                rlp::write_u256(out, value);
            }
            rest = tail;
        }
        rlp::write_list_header(out, lengths.reads);
        for key in self.reads {
            rlp::write_u256(out, &U256::from_be_bytes(&key.key.0));
        }
        rlp::write_list_header(out, lengths.balances);
        for change in self.changes {
            if let Some(balance) = &change.balance {
                rlp::write_list_header(out, change_payload(change.index, balance));
                rlp::write_u64(out, u64::from(change.index));
                rlp::write_u256(out, balance);
            }
        }
        rlp::write_list_header(out, lengths.nonces);
        for change in self.changes {
            if let Some(nonce) = change.nonce {
                let index = rlp::u64_len(u64::from(change.index));
                rlp::write_list_header(out, index + rlp::u64_len(nonce));
                rlp::write_u64(out, u64::from(change.index));
                rlp::write_u64(out, nonce);
            }
        }
        rlp::write_list_header(out, lengths.codes);
        for change in self.changes {
            if let Some(hash) = &change.code {
                let bytes = code(hash)?;
                let index = rlp::u64_len(u64::from(change.index));
                rlp::write_list_header(out, index + rlp::bytes_len(bytes));
                rlp::write_u64(out, u64::from(change.index));
                rlp::write_bytes(out, bytes);
            }
        }
        Some(())
    }
}

/// The accounts of `sorted` in order, each with the runs of the other lists that are its own.
#[cfg(test)]
fn accounts<'s>(sorted: &Sorted<'s>) -> impl Iterator<Item = Account<'s>> {
    counted_accounts(sorted, &[])
}

/// [`accounts`] that takes as many items for an account as `counts` gives it, and, past
/// `counts`, the run of its address.
fn counted_accounts<'s>(
    sorted: &Sorted<'s>,
    counts: &'s [[usize; 3]],
) -> impl Iterator<Item = Account<'s>> {
    let mut slot_changes = sorted.slot_changes;
    let mut reads = sorted.reads;
    let mut changes = sorted.account_changes;
    sorted.addresses.iter().zip(0..).map(move |(address, at)| {
        let counted = counts.get(at).copied();
        let own = counted.map_or_else(
            || {
                slot_changes
                    .iter()
                    .position(|(key, ..)| key.address != *address)
                    .unwrap_or(slot_changes.len())
            },
            |[own, ..]| own.min(slot_changes.len()),
        );
        let (own_slot_changes, rest) = slot_changes.split_at(own);
        slot_changes = rest;
        let own = counted.map_or_else(
            || {
                reads
                    .iter()
                    .position(|key| key.address != *address)
                    .unwrap_or(reads.len())
            },
            |[_, own, _]| own.min(reads.len()),
        );
        let (own_reads, rest) = reads.split_at(own);
        reads = rest;
        let own = counted.map_or_else(
            || {
                changes
                    .iter()
                    .position(|change| change.address != *address)
                    .unwrap_or(changes.len())
            },
            |[.., own]| own.min(changes.len()),
        );
        let (own_changes, rest) = changes.split_at(own);
        changes = rest;
        Account {
            address: *address,
            slot_changes: own_slot_changes,
            reads: own_reads,
            changes: own_changes,
        }
    })
}

/// [`encode_counted`] finding each account's items by their addresses.
#[cfg(test)]
pub(crate) fn encode<'c>(
    sorted: &Sorted<'_>,
    code: impl Fn(&B256) -> Option<&'c [u8]>,
    out: &mut Vec<u8>,
) -> Option<usize> {
    encode_counted(sorted, &[], code, out)
}

/// `rlp.encode(block_access_list)` of `sorted` into `out` (cleared first and sized once), and
/// the list's item count (`validate_block_access_list_gas_limit`: one per account and one per
/// distinct slot it changed or read). `None` when `code` does not know a changed code's hash.
/// Every list in `sorted` must hold only addresses of `sorted.addresses`. An account takes as
/// many items of each list as `counts` ([`Lists::counts`]) gives it, which spares comparing
/// every item's address with its account's, and past `counts` the run of its address.
pub(crate) fn encode_counted<'c>(
    sorted: &Sorted<'_>,
    counts: &[[usize; 3]],
    code: impl Fn(&B256) -> Option<&'c [u8]>,
    out: &mut Vec<u8>,
) -> Option<usize> {
    let mut lengths = Vec::with_capacity(sorted.addresses.len());
    let mut payload = 0usize;
    for account in counted_accounts(sorted, counts) {
        let account_lengths = account.lengths(&code)?;
        payload += rlp::list_len(account_lengths.account);
        lengths.push(account_lengths);
    }
    out.clear();
    out.reserve_exact(rlp::list_len(payload));
    rlp::write_list_header(out, payload);
    for (account, account_lengths) in counted_accounts(sorted, counts).zip(&lengths) {
        account.write(account_lengths, &code, out)?;
    }
    let mut changed_slots = 0;
    let mut rest = sorted.slot_changes;
    while !rest.is_empty() {
        rest = rest.get(first_run_len(rest)..).unwrap_or_default();
        changed_slots += 1;
    }
    Some(sorted.addresses.len() + changed_slots + sorted.reads.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use primitives::hex;

    fn slot(address: u8, key: u8) -> SlotKey {
        let mut word = [0u8; 32];
        word[31] = key;
        SlotKey {
            address: Address([address; 20]),
            key: B256(word),
        }
    }

    fn no_code(_: &B256) -> Option<&'static [u8]> {
        None
    }

    #[test]
    fn an_empty_list_is_the_empty_rlp_list() {
        let sorted = Sorted {
            addresses: &[],
            slot_changes: &[],
            reads: &[],
            account_changes: &[],
        };
        let mut out = vec![0xff];
        assert_eq!(encode(&sorted, no_code, &mut out), Some(0));
        assert_eq!(out, [0xc0]);
    }

    /// The bytes geth's `evm t8n` v1.17.8 wrote for an account whose storage the request system
    /// call read: `[address, [], [0, 1, 2, 3], [], [], []]`.
    #[test]
    fn reads_encode_as_minimal_slot_integers() {
        let address = Address([
            0x00, 0x00, 0x09, 0x61, 0xef, 0x48, 0x0e, 0xb5, 0x5e, 0x80, 0xd1, 0x9a, 0xd8, 0x35,
            0x79, 0xa6, 0x4c, 0x00, 0x70, 0x02,
        ]);
        let reads: Vec<SlotKey> = (0..4)
            .map(|key| {
                let mut word = [0u8; 32];
                word[31] = key;
                SlotKey {
                    address,
                    key: B256(word),
                }
            })
            .collect();
        let sorted = Sorted {
            addresses: &[address],
            slot_changes: &[],
            reads: &reads,
            account_changes: &[],
        };
        let mut out = Vec::new();
        assert_eq!(encode(&sorted, no_code, &mut out), Some(5));
        let expected =
            hex::decode("dfde9400000961ef480eb55e80d19ad83579a64c007002c0c480010203c0c0c0")
                .unwrap();
        assert_eq!(out, expected);
    }

    /// One account with every kind of change, built item by item from the spec's dataclass
    /// layout (`_build_from_builder`): `[address, [[slot, [[index, value]...]]...], [slot...],
    /// [[index, balance]...], [[index, nonce]...], [[index, code]...]]`.
    #[test]
    fn every_list_follows_the_dataclass_layout() {
        let address = Address([0xaa; 20]);
        let slot_changes = [
            (slot(0xaa, 1), 1, U256::from_u64(0x80)),
            (slot(0xaa, 1), 3, U256::ZERO),
            (slot(0xaa, 2), 2, U256::from_u64(5)),
        ];
        let reads = [slot(0xaa, 0)];
        let code_hash = B256([0x11; 32]);
        let account_changes = [
            AccountChange {
                address,
                entry: 0,
                index: 1,
                balance: Some(U256::from_u64(7)),
                nonce: Some(1),
                code: None,
            },
            AccountChange {
                address,
                entry: 0,
                index: 2,
                balance: None,
                nonce: None,
                code: Some(code_hash),
            },
        ];
        let sorted = Sorted {
            addresses: &[address],
            slot_changes: &slot_changes,
            reads: &reads,
            account_changes: &account_changes,
        };
        let code = |hash: &B256| (*hash == code_hash).then_some(&[0x60u8, 0x00][..]);
        let mut out = Vec::new();
        assert_eq!(encode(&sorted, code, &mut out), Some(4));

        // Every list header from its payload; the items are written out by hand.
        let list = |payload: &str| {
            let len = payload.len() / 2;
            if len < 56 {
                format!("{:02x}{payload}", 0xc0 + len)
            } else {
                format!("f8{len:02x}{payload}")
            }
        };
        // Slot 1: [01, [[01, 0x80], [03, 0]]]; slot 2: [02, [[02, 05]]].
        let slot_one = list(&format!(
            "01{}",
            list(&format!("{}{}", list("018180"), list("0380")))
        ));
        let slot_two = list(&format!("02{}", list(&list("0205"))));
        let storage_changes = list(&format!("{slot_one}{slot_two}"));
        let reads = list("80");
        let balances = list(&list("0107"));
        let nonces = list(&list("0101"));
        let codes = list(&list("02826000"));
        let account = list(&format!(
            "94{}{storage_changes}{reads}{balances}{nonces}{codes}",
            "aa".repeat(20)
        ));
        assert_eq!(slot_one, "c901c7c3018180c20380");
        assert_eq!(hex::encode(&out), list(&account));
        assert_eq!(encode(&sorted, no_code, &mut out), None);
    }

    #[test]
    fn accounts_take_their_own_runs_of_each_list() {
        let first = Address([1; 20]);
        let second = Address([2; 20]);
        let third = Address([3; 20]);
        let slot_changes = [(slot(1, 1), 1, U256::ONE), (slot(3, 1), 1, U256::ONE)];
        let reads = [slot(2, 9), slot(3, 2)];
        let account_changes = [AccountChange {
            address: second,
            entry: 0,
            index: 1,
            balance: Some(U256::ONE),
            nonce: None,
            code: None,
        }];
        let sorted = Sorted {
            addresses: &[first, second, third],
            slot_changes: &slot_changes,
            reads: &reads,
            account_changes: &account_changes,
        };
        let runs: Vec<(Address, usize, usize, usize)> = accounts(&sorted)
            .map(|account| {
                (
                    account.address,
                    account.slot_changes.len(),
                    account.reads.len(),
                    account.changes.len(),
                )
            })
            .collect();
        assert_eq!(
            runs,
            [(first, 1, 0, 0), (second, 0, 1, 1), (third, 1, 1, 0)]
        );
    }
}
