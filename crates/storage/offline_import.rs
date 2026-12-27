//! # Building a store from the records of an untrusted one
//!
//! `ethrex clone download` treats a downloaded datadir as an archive. [`HistoryArchive`] reads
//! records from its history files and hands out only what a hash commits to. The [`Store`]
//! functions here write such records into a new store that no node has opened yet.
//!
//! Nothing here decides what is trusted. A caller must check that the headers start at its own
//! genesis and end at a block hash it got from consensus.

use std::{ops::RangeInclusive, path::Path, sync::Arc};

use ethrex_common::{
    H256,
    types::{
        BlockBody, BlockHeader, BlockNumber, Receipt, TxType, compute_receipts_root_and_logs_bloom,
        normalize_legacy_withdrawals, validate_historical_block_body,
    },
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::{
    decode::{RLPDecode, decode_bytes, decode_rlp_item},
    encode::RLPEncode,
    error::RLPDecodeError,
};

use crate::{
    Store,
    api::{
        StorageReadView,
        tables::{
            ACCOUNT_CODES, BLOCK_NUMBERS, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS,
            RECEIPTS_V2,
        },
    },
    backend::pure_rust_history::open_untrusted_history_views,
    error::StoreError,
    rlp::BlockBodyRLP,
    store::{chain_data_key, receipt_key, write_flushed_upto},
    utils::ChainDataIndex,
};

/// Far above any real header, whose only variable field is 32 bytes on Mainnet.
const MAX_HEADER_BYTES: u32 = 64 * 1024;
/// Blocks are limited to 10 MiB since Osaka, and gas kept older ones smaller.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// No single body, receipt or bytecode is larger.
const MAX_VALUE_BYTES: u32 = 32 * 1024 * 1024;
/// Every transaction costs far more gas than this, today 21,000.
const MIN_TRANSACTION_GAS: u64 = 1_000;
const MAX_OMMERS: u64 = 2;
/// Mainnet allows 16.
const MAX_WITHDRAWALS: u64 = 1_024;

/// Whether an encoded body has more items than its header allows. Tiny items grow many times over
/// when decoded, so this runs first.
fn has_too_many_items(header: &BlockHeader, body: &[u8]) -> Result<bool, RLPDecodeError> {
    let (_, mut lists, _) = decode_rlp_item(body)?;
    let transactions = header.gas_used / MIN_TRANSACTION_GAS;
    for limit in [transactions, MAX_OMMERS, MAX_WITHDRAWALS] {
        if lists.is_empty() {
            break;
        }
        let (_, mut items, rest) = decode_rlp_item(lists)?;
        let mut count = 0;
        while !items.is_empty() {
            count += 1;
            if count > limit {
                return Ok(true);
            }
            items = decode_rlp_item(items)?.2;
        }
        lists = rest;
    }
    Ok(false)
}

/// Bytes of receipts that a block can produce. Log data costs 8 gas per byte.
fn max_receipts_bytes(header: &BlockHeader, transactions: usize) -> u64 {
    header.gas_used / 4 + 1_024 * (transactions as u64 + 1)
}

fn invalid(what: String) -> StoreError {
    StoreError::Custom(format!("snapshot history: {what}"))
}

/// A canonical header, with its hash computed from the encoding that will be stored.
pub struct HeaderRecord {
    number: BlockNumber,
    hash: H256,
    encoded: Vec<u8>,
}

impl HeaderRecord {
    pub fn number(&self) -> BlockNumber {
        self.number
    }

    pub fn new(header: &BlockHeader) -> Self {
        let encoded = header.encode_to_vec();
        Self {
            number: header.number,
            hash: H256(keccak_hash(&encoded)),
            encoded,
        }
    }
}

type Row = Result<(Box<[u8]>, Box<[u8]>), StoreError>;

/// Rows of a crafted index file can repeat or come in any order. An honest one is sorted, so stop
/// at the first row that does not follow the one before.
fn strictly_ordered<'a>(
    rows: Box<dyn Iterator<Item = Row> + 'a>,
) -> impl Iterator<Item = Row> + 'a {
    let mut last: Option<Box<[u8]>> = None;
    rows.map(move |row| {
        let (key, value) = row?;
        if last.as_ref().is_some_and(|last| *last >= key) {
            return Err(invalid("index rows are repeated or out of order".into()));
        }
        last = Some(key.clone());
        Ok((key, value))
    })
}

/// Read-only access to the history files of a datadir that is not trusted.
pub struct HistoryArchive {
    /// For headers and hashes, which are small.
    small: Arc<dyn StorageReadView>,
    view: Arc<dyn StorageReadView>,
}

impl HistoryArchive {
    pub fn open(datadir: &Path) -> Result<Self, StoreError> {
        let [small, view] =
            open_untrusted_history_views(datadir, [MAX_HEADER_BYTES, MAX_VALUE_BYTES])?
                .ok_or_else(|| invalid("missing chain_history".into()))?;
        Ok(Self { small, view })
    }

    /// The hashes that the archive calls canonical, for numbers up to `end` that are `low` modulo
    /// 256. At most one per number. Unproven until headers link them.
    pub fn read_canonical_hashes(
        &self,
        low: u8,
        end: BlockNumber,
    ) -> Result<Vec<(BlockNumber, H256)>, StoreError> {
        // Keys are little-endian, so the lowest byte comes first.
        let rows = self.small.prefix_iterator(CANONICAL_BLOCK_HASHES, &[low])?;
        let rows = strictly_ordered(rows).take_while(|row| {
            row.as_ref()
                .map_or(true, |(key, _)| key.first() == Some(&low))
        });
        let mut hashes = Vec::new();
        for row in rows {
            let (key, value) = row?;
            let key: [u8; 8] = key
                .as_ref()
                .try_into()
                .map_err(|_| invalid("malformed canonical row".into()))?;
            let number = BlockNumber::from_le_bytes(key);
            if number <= end {
                hashes.push((number, H256::decode(&value)?));
            }
        }
        Ok(hashes)
    }

    /// Visit the headers whose hash starts with `first` and that `canonical` links to their
    /// parent, by their number. All others are ignored.
    ///
    /// Going through the table in order is over ten times faster than looking headers up.
    pub fn visit_linked_headers(
        &self,
        first: u8,
        canonical: &[H256],
        visit: &mut dyn FnMut(HeaderRecord) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        // Keys are RLP strings of 32 bytes.
        let prefix = [0xa0, first];
        let rows = self.small.prefix_iterator(HEADERS, &prefix)?;
        let rows = strictly_ordered(rows).take_while(|row| {
            row.as_ref()
                .map_or(true, |(key, _)| key.starts_with(&prefix))
        });
        for row in rows {
            let (key, value) = row?;
            let Ok(header) = BlockHeader::decode(&value) else {
                continue;
            };
            let record = HeaderRecord::new(&header);
            let linked = usize::try_from(header.number).ok().is_some_and(|number| {
                number > 0
                    && canonical.get(number) == Some(&record.hash)
                    && canonical[number - 1] == header.parent_hash
            });
            // A header can also be stored under a hash that is not its own.
            if linked && key[1..] == record.hash.0 {
                visit(record)?;
            }
        }
        Ok(())
    }

    /// Read headers by canonical number. Each one has the number asked for and is the child of
    /// the one before it. Hashes are computed from the contents, never taken from a key.
    pub fn canonical_headers(
        &self,
        numbers: RangeInclusive<BlockNumber>,
    ) -> Result<Vec<BlockHeader>, StoreError> {
        let mut headers: Vec<BlockHeader> = Vec::new();
        for number in numbers {
            let key = self
                .small
                .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
                .ok_or_else(|| invalid(format!("missing canonical hash #{number}")))?;
            let raw = self
                .small
                .get(HEADERS, &key)?
                .ok_or_else(|| invalid(format!("missing header #{number}")))?;
            let header = BlockHeader::decode(&raw)?;
            if header.number != number
                || headers.last().is_some_and(|parent| {
                    parent.compute_block_hash(&NativeCrypto) != header.parent_hash
                })
            {
                return Err(invalid(format!(
                    "header #{number} does not extend its parent"
                )));
            }
            headers.push(header);
        }
        Ok(headers)
    }

    /// Read a block's body and receipts and check them against its header. The inner error says
    /// why they cannot be used.
    #[allow(clippy::type_complexity)]
    pub fn block_data(
        &self,
        header: &BlockHeader,
    ) -> Result<Result<(BlockBody, Vec<Receipt>), String>, StoreError> {
        let hash = header.compute_block_hash(&NativeCrypto);
        let Some(raw) = self.view.get(BODIES, &hash.encode_to_vec())? else {
            return Ok(Err("no body".into()));
        };
        if raw.len() > MAX_BODY_BYTES {
            return Ok(Err("oversized body".into()));
        }
        match has_too_many_items(header, &raw) {
            Ok(false) => {}
            Ok(true) => return Ok(Err("more items than the block's gas allows".into())),
            Err(err) => return Ok(Err(format!("undecodable body: {err}"))),
        }
        let mut body = match BlockBodyRLP::from_bytes(raw).to() {
            Ok(body) => body,
            Err(err) => return Ok(Err(format!("undecodable body: {err}"))),
        };
        normalize_legacy_withdrawals(header, &mut body);
        if let Err(err) = validate_historical_block_body(header, &body, &NativeCrypto) {
            return Ok(Err(format!("body does not match its header: {err}")));
        }
        let (mut size, limit) = (0, max_receipts_bytes(header, body.transactions.len()));
        let mut receipts = Vec::with_capacity(body.transactions.len());
        let keys: Vec<_> = (0..body.transactions.len() as u64)
            .map(|index| receipt_key(&hash, index))
            .collect();
        let keys: Vec<_> = keys.iter().map(Vec::as_slice).collect();
        for (index, raw) in self
            .view
            .multi_get(RECEIPTS_V2, &keys)
            .into_iter()
            .enumerate()
        {
            let Some(raw) = raw? else {
                return Ok(Err(format!("no receipt {index}")));
            };
            size += raw.len() as u64;
            if size > limit {
                return Ok(Err("oversized receipts".into()));
            }
            match Receipt::decode_storage(&raw) {
                // Their stored status and logs are outside the receipts root.
                Ok(receipt) if receipt.tx_type == TxType::Frame => {
                    return Ok(Err("frame transaction receipts are not supported".into()));
                }
                Ok(receipt) => receipts.push(receipt),
                Err(err) => return Ok(Err(format!("undecodable receipt {index}: {err}"))),
            }
        }
        let (root, bloom) = compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
        if root != header.receipts_root || bloom != header.logs_bloom {
            return Ok(Err("receipts do not match their header".into()));
        }
        Ok(Ok((body, receipts)))
    }

    /// The bytecode stored for `code_hash` outside the code slab, if it hashes to that. The jump
    /// destinations stored next to it are not covered by the hash and are left behind.
    pub fn bytecode(&self, code_hash: H256) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(raw) = self.view.get(ACCOUNT_CODES, code_hash.as_bytes())? else {
            return Ok(None);
        };
        let (code, _) = decode_bytes(&raw)?;
        Ok((keccak_hash(code) == code_hash.0).then(|| code.to_vec()))
    }
}

impl Store {
    /// Write canonical headers above genesis into a new, unpublished store. The head does not
    /// move, so nothing takes these rows for canonical before [`Self::finish_offline_import`].
    /// Callers split long chains: a history batch holds at most a million rows, three per header.
    pub fn import_canonical_headers(&self, headers: &[HeaderRecord]) -> Result<(), StoreError> {
        self.ensure_unpublished()?;
        let mut tx = self.backend.begin_write()?;
        for header in headers {
            let hash = header.hash.encode_to_vec();
            let number = header.number.to_le_bytes();
            tx.put(HEADERS, &hash, &header.encoded)?;
            tx.put(BLOCK_NUMBERS, &hash, &number)?;
            tx.put(CANONICAL_BLOCK_HASHES, &number, &hash)?;
        }
        tx.commit()
    }

    /// Make `head` the head of a new store that already holds its header, body and state. The
    /// caches of this `Store` still describe genesis, so shut it down and open the store again.
    pub fn finish_offline_import(&self, head: &BlockHeader) -> Result<(), StoreError> {
        self.ensure_unpublished()?;
        let hash = head.compute_block_hash(&NativeCrypto);
        if self.inline_merkle_v2_durable_head_block() != Some((head.number, hash, head.state_root))
        {
            return Err(StoreError::Custom(format!(
                "the state database does not hold block {} ({hash:#x})",
                head.number
            )));
        }
        let view = self.backend.begin_read()?;
        let key = hash.encode_to_vec();
        if view.get(CANONICAL_BLOCK_HASHES, &head.number.to_le_bytes())? != Some(key.clone())
            || view.get(BODIES, &key)?.is_none()
        {
            return Err(StoreError::Custom(format!(
                "block {} was not imported",
                head.number
            )));
        }
        drop(view);
        let mut tx = self.backend.begin_write()?;
        tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::LatestBlockNumber),
            &head.number.to_le_bytes(),
        )?;
        write_flushed_upto(tx.as_mut(), head.number)?;
        tx.commit()?;
        self.backend.sync_wal()
    }

    fn ensure_unpublished(&self) -> Result<(), StoreError> {
        let number = self
            .backend
            .begin_read()?
            .get(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
            )?
            .unwrap_or_default();
        if number.iter().any(|byte| *byte != 0) {
            return Err(StoreError::Custom(
                "offline import needs a store that only holds genesis".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_rlp::encode::encode_length;

    #[test]
    fn bodies_are_measured_before_they_are_decoded() {
        let header = BlockHeader {
            gas_used: 42_000,
            ..Default::default()
        };
        // Empty lists stand for the items. Only their number matters here.
        let list = |items: usize| vec![Vec::<u8>::new(); items];
        let body = |transactions, ommers, withdrawals| {
            let lists =
                [transactions, ommers, withdrawals].map(|items| list(items).encode_to_vec());
            let mut body = Vec::new();
            encode_length(lists.iter().map(Vec::len).sum(), &mut body);
            body.extend(lists.concat());
            body
        };
        let check = |header: &BlockHeader, body: &[u8]| has_too_many_items(header, body).ok();
        assert_eq!(check(&header, &body(42, 2, 1_024)), Some(false));
        assert_eq!(check(&header, &body(43, 0, 0)), Some(true));
        assert_eq!(check(&header, &body(2, 3, 16)), Some(true));
        assert_eq!(check(&header, &body(2, 0, 1_025)), Some(true));
        let empty = BlockHeader::default();
        assert_eq!(check(&empty, &body(1, 0, 0)), Some(true));
        assert_eq!(check(&empty, &body(0, 0, 0)), Some(false));
        // Bodies from before withdrawals have two lists.
        assert_eq!(check(&empty, &[0xc2, 0xc0, 0xc0]), Some(false));
        assert_eq!(check(&empty, &[]), None);
    }
}
