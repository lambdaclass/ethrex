//! A blockchain test's chain on a full in-memory state (`conformance blocktest`):
//! each block runs `state_transition` of fork `F` (`bpo2/fork.py`, Osaka's the same but for the
//! blob schedule) through the guest's own code, over the state the blocks before it left.
//!
//! A block is decoded as `rlp.decode_to(Block, block_rlp)` decodes BPO2's `Block` (a 21-field
//! header, transactions, ommers, withdrawals), then built into the Electra/Fulu
//! `NewPayloadRequest` the engine API would carry it in, so the guest's payload path checks it:
//! the 21-field header rebuilt from the payload must be the block's own header byte for byte
//! (which checks the transactions and withdrawals roots, the ommers hash, the difficulty and the
//! nonce), the block must fit `MAX_RLP_BLOCK_SIZE`, the header must pass `validate_header`
//! against the parent, and `apply_body` and `check_outputs` (gas used, state root, receipts
//! root, bloom, blob gas used, requests hash against the header's) must pass. The state root
//! comes from the whole state with the block's diff applied, as `apply_changes_to_state`
//! applies it, never from a witness.

use std::collections::BTreeMap;

use crypto::{Crypto, KECCAK_EMPTY};
use evm::execution::BlockEnv;
use evm::fork::Fork;
use evm::state::{Account, State, StateError, StateSource};
use evm::test_vector::AccountRecord;
use primitives::rlp::{self, Decoder, Item};
use primitives::uint::Uint;
use primitives::{Address, B256, U256};
use ssz::PayloadFork;
use ssz::encode::{Input, Payload};
use stateless::header_validation::Parent;
use trie::BlockDiff;

/// The spec's `get_last_256_block_hashes` keeps at most this many.
const BLOCK_HASHES: usize = 256;

/// The chain's head and the whole state after it.
#[derive(Clone)]
pub struct Chain {
    chain_id: u64,
    accounts: BTreeMap<Address, Account>,
    /// Kept apart from the accounts, as the spec's `State._storage_tries`: only a storage
    /// clear removes them.
    storage: BTreeMap<Address, BTreeMap<B256, U256>>,
    codes: BTreeMap<B256, Vec<u8>>,
    /// The head's header RLP.
    head: Vec<u8>,
    /// Every block's hash, the genesis first.
    hashes: Vec<B256>,
}

/// The parts of a block the payload does not hold, and what the payload is built from.
struct Block<'a> {
    header: &'a [u8],
    payload: Payload,
    parent_beacon_block_root: B256,
    requests_hash: B256,
}

impl Chain {
    /// The genesis and its state.
    pub fn new<C: Crypto>(
        chain_id: u64,
        genesis_header: &[u8],
        accounts: &[AccountRecord<'_>],
        crypto: &C,
    ) -> Self {
        let mut chain = Self {
            chain_id,
            accounts: BTreeMap::new(),
            storage: BTreeMap::new(),
            codes: BTreeMap::new(),
            head: genesis_header.to_vec(),
            hashes: vec![crypto.keccak256(genesis_header)],
        };
        for record in accounts {
            let code_hash = crypto.keccak256(record.code);
            if code_hash != KECCAK_EMPTY {
                chain.codes.insert(code_hash, record.code.to_vec());
            }
            chain.accounts.insert(
                record.address,
                Account {
                    nonce: record.nonce,
                    balance: record.balance,
                    code_hash,
                },
            );
            let slots: BTreeMap<B256, U256> = record
                .slots()
                .map(|(key, value)| (B256(*key), U256::from_be_bytes(value)))
                .filter(|(_, value)| !value.is_zero())
                .collect();
            if !slots.is_empty() {
                chain.storage.insert(record.address, slots);
            }
        }
        chain
    }

    /// The head's hash.
    pub fn head_hash(&self) -> B256 {
        self.hashes.last().copied().unwrap_or(B256::ZERO)
    }

    /// `state_transition` of `block_rlp` on the head under `F`'s rules: the chain moves to the
    /// block when it is valid, and stays where it was, with the reason, when it is not.
    pub fn apply<F: Fork, C: Crypto>(
        &mut self,
        block_rlp: &[u8],
        crypto: &C,
    ) -> Result<(), String> {
        let block = decode_block(block_rlp)?;
        let mut input = Input::empty(PayloadFork::ElectraFulu);
        input.payload = block.payload;
        input.parent_beacon_block_root = block.parent_beacon_block_root.0;
        input.chain_id = self.chain_id;
        let body = input.body();
        let decoded = ssz::decode_stateless_input_as(&body, PayloadFork::ElectraFulu)
            .map_err(|error| format!("the block is no Electra/Fulu payload: {error:?}"))?;
        let request = &decoded.new_payload_request;
        let payload = &request.execution_payload;

        let rebuilt = stateless::block::rebuild_header_with(request, &block.requests_hash, crypto)
            .ok_or("the payload's header does not rebuild")?;
        if rebuilt != block.header {
            return Err("the header is not the one its body implies".to_string());
        }
        if !stateless::block::block_fits(rebuilt.len(), payload) {
            return Err("the block is past MAX_RLP_BLOCK_SIZE".to_string());
        }
        let parent = stateless::header::decode_header(&self.head)
            .ok()
            .and_then(|header| Parent::of(&header))
            .ok_or("the parent header does not decode")?;
        if !stateless::header_validation::validate_header::<F>(&parent, payload) {
            return Err("header validation".to_string());
        }
        if payload.parent_hash != self.head_hash() {
            return Err("the parent hash".to_string());
        }

        let first = self.hashes.len().saturating_sub(BLOCK_HASHES);
        let block_hashes = self.hashes.get(first..).unwrap_or_default();
        let env = BlockEnv {
            chain_id: U256::from_u64(self.chain_id),
            coinbase: payload.fee_recipient,
            number: payload.block_number,
            timestamp: payload.timestamp,
            prev_randao: payload.prev_randao,
            gas_limit: payload.gas_limit,
            base_fee_per_gas: payload.base_fee_per_gas,
            excess_blob_gas: payload.excess_blob_gas,
            blob_base_fee: evm::gas::blob_base_fee::<F>(payload.excess_blob_gas),
            slot_number: payload.slot_number,
            block_hashes,
        };
        let mut state = State::new(Source { chain: self }, 0, 0);
        let output = stateless::execution::apply_body::<F, _, _>(
            &mut state,
            &env,
            request,
            self.chain_id,
            crypto,
        )
        .map_err(|stage| format!("execution stopped at {}", stage.name()))?;
        let next = self.with_diff(&mut state)?;
        let state_root = next.state_root(crypto).ok_or("the state root")?;
        stateless::execution::check_outputs::<F>(
            &output,
            payload,
            &block.requests_hash,
            &state_root,
        )
        .map_err(|stage| format!("{} mismatch", stage.name()))?;

        *self = next;
        self.head = block.header.to_vec();
        self.hashes.push(crypto.keccak256(block.header));
        Ok(())
    }

    /// The chain's state with the block diff of `state` applied (`apply_changes_to_state`):
    /// storage clears, then account changes, then storage changes, a zero slot deleted.
    fn with_diff<'a>(&self, state: &mut State<'a, Source<'a>>) -> Result<Self, String> {
        let mut next = self.clone();
        let diff = state.diff();
        for address in diff.cleared() {
            next.storage.remove(&address);
        }
        let accounts: Vec<(Address, Option<Account>)> = diff.accounts().collect();
        for address in diff.storage_addresses() {
            let slots = next.storage.entry(address).or_default();
            for (key, value) in diff.slots(&address) {
                if value.is_zero() {
                    slots.remove(&key);
                } else {
                    slots.insert(key, value);
                }
            }
            if slots.is_empty() {
                next.storage.remove(&address);
            }
        }
        for (address, account) in accounts {
            match account {
                None => {
                    next.accounts.remove(&address);
                }
                Some(account) => {
                    if account.code_hash != KECCAK_EMPTY
                        && !next.codes.contains_key(&account.code_hash)
                    {
                        let code = state
                            .code(&account.code_hash)
                            .map_err(|error| format!("a deployed code is missing: {error:?}"))?;
                        next.codes.insert(account.code_hash, code.to_vec());
                    }
                    next.accounts.insert(address, account);
                }
            }
        }
        Ok(next)
    }

    /// `state_root`: every account a leaf keyed by `keccak256(address)`, its storage root that
    /// of its nonzero slots keyed by `keccak256(key)`.
    fn state_root<C: Crypto>(&self, crypto: &C) -> Option<B256> {
        let mut leaves = Vec::with_capacity(self.accounts.len());
        for (address, account) in &self.accounts {
            let mut slots: Vec<([u8; 32], Vec<u8>)> = self
                .storage
                .get(address)
                .into_iter()
                .flatten()
                .map(|(key, value)| (crypto.keccak256(&key.0).0, storage_leaf(value)))
                .collect();
            let storage_root = trie::root(&mut slots, crypto)?;
            leaves.push((
                crypto.keccak256(&address.0).0,
                account_leaf(account, &storage_root),
            ));
        }
        trie::root(&mut leaves, crypto)
    }

    /// Whether the state is `expected` (the fixture's `postState`): the same accounts, each
    /// with the same nonce, balance, code and nonzero slots.
    pub fn compare_state<C: Crypto>(
        &self,
        expected: &[AccountRecord<'_>],
        crypto: &C,
    ) -> Result<(), String> {
        let mut differences = Vec::new();
        for record in expected {
            let Some(account) = self.accounts.get(&record.address) else {
                differences.push(format!("{} missing", hex(&record.address.0)));
                continue;
            };
            if account.nonce != record.nonce || account.balance != record.balance {
                differences.push(format!("{} nonce or balance", hex(&record.address.0)));
            }
            if account.code_hash != crypto.keccak256(record.code) {
                differences.push(format!("{} code", hex(&record.address.0)));
            }
            let want: BTreeMap<B256, U256> = record
                .slots()
                .map(|(key, value)| (B256(*key), U256::from_be_bytes(value)))
                .filter(|(_, value)| !value.is_zero())
                .collect();
            let empty = BTreeMap::new();
            if self.storage.get(&record.address).unwrap_or(&empty) != &want {
                differences.push(format!("{} storage", hex(&record.address.0)));
            }
        }
        for address in self.accounts.keys() {
            if !expected.iter().any(|record| record.address == *address) {
                differences.push(format!("{} unexpected", hex(&address.0)));
            }
        }
        if differences.is_empty() {
            Ok(())
        } else {
            differences.truncate(4);
            Err(format!("post-state differs: {}", differences.join(", ")))
        }
    }
}

/// `rlp.encode(value)`, a storage trie's value.
pub fn storage_leaf(value: &U256) -> Vec<u8> {
    let mut leaf = Vec::new();
    rlp::write_u256(&mut leaf, value);
    leaf
}

/// `encode_account(account, storage_root)`, the state trie's value.
pub fn account_leaf(account: &Account, storage_root: &B256) -> Vec<u8> {
    let payload_len = rlp::u256_len(&account.nonce) + rlp::u256_len(&account.balance) + 66;
    let mut leaf = Vec::with_capacity(rlp::list_len(payload_len));
    rlp::write_list_header(&mut leaf, payload_len);
    rlp::write_u256(&mut leaf, &account.nonce);
    rlp::write_u256(&mut leaf, &account.balance);
    rlp::write_bytes(&mut leaf, &storage_root.0);
    rlp::write_bytes(&mut leaf, &account.code_hash.0);
    leaf
}

fn hex(bytes: &[u8]) -> String {
    primitives::hex::encode(bytes)
}

/// The chain's state as the overlay's source.
struct Source<'c> {
    chain: &'c Chain,
}

impl<'c> StateSource<'c> for Source<'c> {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.chain.accounts.get(address).copied())
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        _: &C,
    ) -> Result<U256, StateError> {
        Ok(self
            .chain
            .storage
            .get(address)
            .and_then(|slots| slots.get(key))
            .copied()
            .unwrap_or(U256::ZERO))
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'c [u8], StateError> {
        self.chain
            .codes
            .get(code_hash)
            .map(Vec::as_slice)
            .ok_or(StateError::MissingCode)
    }
}

/// BPO2's `Block` from its RLP, strictly, into the payload it implies: a header of exactly 21
/// fields, transactions as RLP lists (legacy) or strings whose first byte is a type 1..4
/// (`decode_transaction` raises on any other), no ommers, and withdrawals of four fields. A
/// header integer a payload cannot carry makes the block one this runner refuses.
fn decode_block(block_rlp: &[u8]) -> Result<Block<'_>, String> {
    let mut outer = Decoder::new(block_rlp);
    let mut block = outer.list().map_err(error("block"))?;
    outer.finish().map_err(error("block"))?;

    let (header_item, header) = block.item_encoded().map_err(error("header"))?;
    let Item::List(fields) = header_item else {
        return Err("the header is no list".to_string());
    };
    let mut fields = Decoder::new(fields);
    let mut payload = Payload::default();
    let field = error("header field");
    payload.parent_hash = *fields.fixed_bytes::<32>().map_err(field)?;
    fields.fixed_bytes::<32>().map_err(field)?; // ommers_hash
    payload.fee_recipient = *fields.fixed_bytes::<20>().map_err(field)?;
    payload.state_root = *fields.fixed_bytes::<32>().map_err(field)?;
    fields.fixed_bytes::<32>().map_err(field)?; // transactions_root
    payload.receipts_root = *fields.fixed_bytes::<32>().map_err(field)?;
    payload.logs_bloom = *fields.fixed_bytes::<256>().map_err(field)?;
    Uint::decode(&mut fields).map_err(field)?; // difficulty
    payload.block_number = small(&mut fields, "number")?;
    payload.gas_limit = small(&mut fields, "gas limit")?;
    payload.gas_used = small(&mut fields, "gas used")?;
    payload.timestamp = fields
        .u256()
        .map_err(field)?
        .to_u64()
        .ok_or("the timestamp does not fit a payload")?;
    payload.extra_data = fields.bytes().map_err(field)?.to_vec();
    payload.prev_randao = *fields.fixed_bytes::<32>().map_err(field)?;
    fields.fixed_bytes::<8>().map_err(field)?; // nonce
    let base_fee = Uint::decode(&mut fields)
        .map_err(field)?
        .to_u256()
        .ok_or("the base fee does not fit a payload")?;
    for (bytes, limb) in payload
        .base_fee_per_gas
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(base_fee.0)
    {
        *bytes = limb.to_le_bytes();
    }
    fields.fixed_bytes::<32>().map_err(field)?; // withdrawals_root
    payload.blob_gas_used = fields.u64().map_err(field)?;
    payload.excess_blob_gas = fields.u64().map_err(field)?;
    let parent_beacon_block_root = B256(*fields.fixed_bytes::<32>().map_err(field)?);
    let requests_hash = B256(*fields.fixed_bytes::<32>().map_err(field)?);
    fields.finish().map_err(field)?;

    let mut transactions = block.list().map_err(error("transactions"))?;
    while !transactions.is_empty() {
        let (item, encoded) = transactions.item_encoded().map_err(error("transaction"))?;
        let raw = match item {
            Item::List(_) => encoded,
            Item::Bytes(bytes) => match bytes.first() {
                Some(1..=4) => bytes,
                _ => return Err("a transaction string of no known type".to_string()),
            },
        };
        payload.transactions.push(raw.to_vec());
    }
    let ommers = block.list().map_err(error("ommers"))?;
    if !ommers.is_empty() {
        return Err("the block has ommers".to_string());
    }
    let mut withdrawals = block.list().map_err(error("withdrawals"))?;
    while !withdrawals.is_empty() {
        let mut withdrawal = withdrawals.list().map_err(error("withdrawal"))?;
        let field = error("withdrawal field");
        let index = withdrawal.u64().map_err(field)?;
        let validator_index = withdrawal.u64().map_err(field)?;
        let address = *withdrawal.fixed_bytes::<20>().map_err(field)?;
        let amount = withdrawal.u64().map_err(field)?;
        withdrawal.finish().map_err(field)?;
        let mut ssz = [0u8; ssz::decode::WITHDRAWAL_SIZE];
        ssz[..8].copy_from_slice(&index.to_le_bytes());
        ssz[8..16].copy_from_slice(&validator_index.to_le_bytes());
        ssz[16..36].copy_from_slice(&address);
        ssz[36..].copy_from_slice(&amount.to_le_bytes());
        payload.withdrawals.push(ssz);
    }
    block.finish().map_err(error("block"))?;
    Ok(Block {
        header,
        payload,
        parent_beacon_block_root,
        requests_hash,
    })
}

/// A decode error's reason, naming what failed to decode.
fn error(what: &'static str) -> impl Fn(rlp::DecodeError) -> String + Copy {
    move |error| format!("{what}: {error:?}")
}

/// A header `Uint` the payload carries as a `u64`.
fn small(fields: &mut Decoder<'_>, what: &str) -> Result<u64, String> {
    Uint::decode(fields)
        .map_err(|error| format!("header {what}: {error:?}"))?
        .to_u256()
        .and_then(|value| value.to_u64())
        .ok_or_else(|| format!("the {what} does not fit a payload"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;

    /// A block of `fields` header fields with one legacy and one typed transaction, no ommers
    /// and one withdrawal.
    fn block(fields: usize, typed_first_byte: u8, ommers: bool) -> Vec<u8> {
        let mut header = Vec::new();
        for index in 0..fields {
            match index {
                1 | 0 | 3 | 4 | 5 | 13 | 16 | 19 | 20 => rlp::write_bytes(&mut header, &[7; 32]),
                2 => rlp::write_bytes(&mut header, &[9; 20]),
                6 => rlp::write_bytes(&mut header, &[0; 256]),
                14 => rlp::write_bytes(&mut header, &[0; 8]),
                12 => rlp::write_bytes(&mut header, b"extra"),
                _ => rlp::write_u64(&mut header, index as u64 + 1),
            }
        }
        let mut transactions = Vec::new();
        let legacy = [0xc2, 0x01, 0x02];
        transactions.extend_from_slice(&legacy);
        rlp::write_bytes(&mut transactions, &[typed_first_byte, 0xc0]);
        let mut withdrawal = Vec::new();
        rlp::write_u64(&mut withdrawal, 1);
        rlp::write_u64(&mut withdrawal, 2);
        rlp::write_bytes(&mut withdrawal, &[3; 20]);
        rlp::write_u64(&mut withdrawal, 4);
        let mut withdrawals = Vec::new();
        rlp::write_list_header(&mut withdrawals, withdrawal.len());
        withdrawals.extend_from_slice(&withdrawal);
        let mut body = Vec::new();
        rlp::write_list_header(&mut body, header.len());
        body.extend_from_slice(&header);
        rlp::write_list_header(&mut body, transactions.len());
        body.extend_from_slice(&transactions);
        if ommers {
            let mut ommer = Vec::new();
            rlp::write_list_header(&mut ommer, 0);
            rlp::write_list_header(&mut body, ommer.len());
            body.extend_from_slice(&ommer);
        } else {
            rlp::write_list_header(&mut body, 0);
        }
        rlp::write_list_header(&mut body, withdrawals.len());
        body.extend_from_slice(&withdrawals);
        let mut out = Vec::new();
        rlp::write_list_header(&mut out, body.len());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn a_block_decodes_into_its_payload() {
        let rlp = block(21, 2, false);
        let decoded = decode_block(&rlp).unwrap();
        assert_eq!(decoded.payload.parent_hash, [7; 32]);
        assert_eq!(decoded.payload.fee_recipient, [9; 20]);
        assert_eq!(
            (
                decoded.payload.block_number,
                decoded.payload.gas_limit,
                decoded.payload.gas_used,
                decoded.payload.timestamp
            ),
            (9, 10, 11, 12)
        );
        assert_eq!(decoded.payload.extra_data, b"extra");
        assert_eq!(decoded.payload.base_fee_per_gas[0], 16);
        assert_eq!(
            (
                decoded.payload.blob_gas_used,
                decoded.payload.excess_blob_gas
            ),
            (18, 19)
        );
        assert_eq!(decoded.requests_hash, B256([7; 32]));
        assert_eq!(
            decoded.payload.transactions,
            vec![vec![0xc2, 0x01, 0x02], vec![0x02, 0xc0]]
        );
        let mut withdrawal = [0u8; ssz::decode::WITHDRAWAL_SIZE];
        withdrawal[0] = 1;
        withdrawal[8] = 2;
        withdrawal[16..36].copy_from_slice(&[3; 20]);
        withdrawal[36] = 4;
        assert_eq!(decoded.payload.withdrawals, vec![withdrawal]);
        // The header is the block's first item, its list header and its 21 fields.
        let mut fields = Decoder::new(decoded.header).list().unwrap();
        let mut count = 0;
        while !fields.is_empty() {
            fields.skip().unwrap();
            count += 1;
        }
        assert_eq!(count, 21);
        assert!(rlp[3..].starts_with(decoded.header));
    }

    #[test]
    fn blocks_the_spec_refuses_do_not_decode() {
        // An Amsterdam-shaped header, an untyped transaction string, ommers.
        assert!(decode_block(&block(23, 2, false)).is_err());
        assert!(decode_block(&block(20, 2, false)).is_err());
        for first in [0x00, 0x05, 0x7f, 0xc0] {
            assert!(
                decode_block(&block(21, first, false)).is_err(),
                "{first:#x}"
            );
        }
        assert!(decode_block(&block(21, 2, true)).is_err());
        let mut trailing = block(21, 2, false);
        trailing.push(0);
        assert!(decode_block(&trailing).is_err());
    }

    #[test]
    fn the_state_root_is_the_specs() {
        // keccak256(rlp(b"")) for no account; one empty-code account with one slot computed
        // with the execution specs' `state_root` (`ethereum.state_mpt`).
        let crypto = HostCrypto;
        let empty = Chain::new(1, &[0xc0], &[], &crypto);
        assert_eq!(empty.state_root(&crypto), Some(trie::EMPTY_TRIE_ROOT));
        let mut chain = empty.clone();
        let address = Address([0x11; 20]);
        chain.accounts.insert(
            address,
            Account {
                nonce: U256::ONE,
                balance: U256::from_u64(1_000),
                code_hash: KECCAK_EMPTY,
            },
        );
        let slots = BTreeMap::from([(B256([0; 32]), U256::from_u64(5))]);
        chain.storage.insert(address, slots);
        let root = chain.state_root(&crypto).unwrap();
        assert_eq!(
            primitives::hex::encode(&root.0),
            "62911ec00d27f38474d18973b439d9aa5155275e122045cdac81ea50916f1514"
        );
    }
}
