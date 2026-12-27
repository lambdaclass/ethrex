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
    decode::{RLPDecode, decode_bytes},
    encode::RLPEncode,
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
    backend::pure_rust_history::open_pure_rust_history_read_only_view,
    error::StoreError,
    rlp::BlockBodyRLP,
    store::{chain_data_key, receipt_key, write_flushed_upto},
    utils::ChainDataIndex,
};

/// Far above any real header, whose only variable field is 32 bytes on Mainnet.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Far above any block that fits the gas limit.
const MAX_BLOCK_BYTES: usize = 256 * 1024 * 1024;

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
    pub fn new(header: &BlockHeader) -> Self {
        let encoded = header.encode_to_vec();
        Self {
            number: header.number,
            hash: H256(keccak_hash(&encoded)),
            encoded,
        }
    }
}

/// Read-only access to the history files of a datadir that is not trusted.
pub struct HistoryArchive {
    view: Arc<dyn StorageReadView>,
}

impl HistoryArchive {
    pub fn open(datadir: &Path) -> Result<Self, StoreError> {
        let view = open_pure_rust_history_read_only_view(datadir)?
            .ok_or_else(|| invalid("missing chain_history".into()))?;
        Ok(Self { view })
    }

    /// The hashes that the archive calls canonical, for numbers from 1 to below `hashes.len()`
    /// whose number is `low` modulo 256. Unproven until headers link them.
    pub fn read_canonical_hashes(&self, low: u8) -> Result<Vec<(BlockNumber, H256)>, StoreError> {
        // Keys are little-endian, so the lowest byte comes first.
        let rows = self
            .view
            .prefix_iterator(CANONICAL_BLOCK_HASHES, &[low])?
            .take_while(|row| {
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
            hashes.push((BlockNumber::from_le_bytes(key), H256::decode(&value)?));
        }
        Ok(hashes)
    }

    /// Visit the headers whose hash starts with `first` and that `canonical` links to their
    /// parent, by their number. All others are ignored. Each number is visited at most once.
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
        let rows = self
            .view
            .prefix_iterator(HEADERS, &prefix)?
            .take_while(|row| {
                row.as_ref()
                    .map_or(true, |(key, _)| key.starts_with(&prefix))
            });
        for row in rows {
            let (key, value) = row?;
            if value.len() > MAX_HEADER_BYTES {
                continue;
            }
            let Ok(header) = BlockHeader::decode(&value) else {
                continue;
            };
            let record = HeaderRecord::new(&header);
            let linked = usize::try_from(header.number).ok().is_some_and(|number| {
                number > 0
                    && canonical.get(number) == Some(&record.hash)
                    && canonical[number - 1] == header.parent_hash
            });
            // The key check keeps a header stored twice from being visited twice.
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
                .view
                .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
                .ok_or_else(|| invalid(format!("missing canonical hash #{number}")))?;
            let raw = self
                .view
                .get(HEADERS, &key)?
                .filter(|raw| raw.len() <= MAX_HEADER_BYTES)
                .ok_or_else(|| invalid(format!("missing or oversized header #{number}")))?;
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
        let mut size = raw.len();
        if size > MAX_BLOCK_BYTES {
            return Ok(Err("oversized body".into()));
        }
        let mut body = match BlockBodyRLP::from_bytes(raw).to() {
            Ok(body) => body,
            Err(err) => return Ok(Err(format!("undecodable body: {err}"))),
        };
        normalize_legacy_withdrawals(header, &mut body);
        if let Err(err) = validate_historical_block_body(header, &body, &NativeCrypto) {
            return Ok(Err(format!("body does not match its header: {err}")));
        }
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
            size += raw.len();
            if size > MAX_BLOCK_BYTES {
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
