//! # Building a store from the records of an untrusted one
//!
//! `ethrex clone download` treats a downloaded datadir as an archive. [`HistoryArchive`] reads
//! records from its history files and hands out only what a hash commits to. The [`Store`]
//! functions here write such records into a new store that no node has opened yet.
//!
//! Nothing here decides what is trusted. A caller must check that the headers start at its own
//! genesis and end at a block hash it got from consensus.

use std::{
    ops::RangeInclusive,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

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
            MISC_VALUES, RECEIPTS_V2,
        },
    },
    backend::pure_rust_history::open_untrusted_history_views,
    error::StoreError,
    rlp::BlockBodyRLP,
    store::{FLUSHED_UPTO_KEY, chain_data_key, receipt_key, write_flushed_upto},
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

/// The hashes stored as canonical for numbers up to `end` that are `low` modulo 256. At most one
/// per number. Unproven until headers link them.
fn read_canonical_hashes(
    view: &dyn StorageReadView,
    low: u8,
    end: BlockNumber,
) -> Result<Vec<(BlockNumber, H256)>, StoreError> {
    // Keys are little-endian, so the lowest byte comes first.
    let rows = view.prefix_iterator(CANONICAL_BLOCK_HASHES, &[low])?;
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

/// Visit the headers whose hash starts with `first` and that `canonical` links to their parent,
/// by their number. All others are ignored.
fn visit_linked_headers(
    view: &dyn StorageReadView,
    first: u8,
    canonical: &[H256],
    visit: &mut dyn FnMut(&BlockHeader, HeaderRecord) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    // Keys are RLP strings of 32 bytes.
    let prefix = [0xa0, first];
    let rows = view.prefix_iterator(HEADERS, &prefix)?;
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
            visit(&header, record)?;
        }
    }
    Ok(())
}

/// Run `work` for every byte on all processors, and stop at the first error.
///
/// These are threads of their own because `work` may wait for another thread that needs the
/// shared pool.
fn for_each_byte(work: &(dyn Fn(u8) -> Result<(), StoreError> + Sync)) -> Result<(), StoreError> {
    let next = AtomicUsize::new(0);
    let run = || {
        while let Ok(byte) = u8::try_from(next.fetch_add(1, Ordering::Relaxed)) {
            if let Err(err) = work(byte) {
                next.store(256, Ordering::Relaxed);
                return Err(err);
            }
        }
        Ok(())
    };
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(run)).collect();
        let results: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        results.into_iter().try_for_each(|result| {
            result.map_err(|_| StoreError::Custom("history reader crashed".into()))?
        })
    })
}

/// Visit every header from 1 to `end` once, in no particular order and from several threads, and
/// fail unless they form one chain from `genesis` to `head`. Until this returns, a visited header
/// is only a claim.
///
/// Every header visited hashes to the entry for its number and names the entry before it as its
/// parent, and the first and last entry are the hashes given. This holds one hash per block in
/// memory, 850 MB for Mainnet. Reading the tables in order is many times faster than looking
/// headers up one by one.
pub(crate) fn visit_canonical_chain(
    view: &dyn StorageReadView,
    genesis: H256,
    end: BlockNumber,
    head: H256,
    visit: &(dyn Fn(&BlockHeader, HeaderRecord) -> Result<(), StoreError> + Sync),
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), StoreError> {
    let len = usize::try_from(end)
        .ok()
        .and_then(|end| end.checked_add(1))
        .ok_or_else(|| invalid("too many blocks".into()))?;
    let mut hashes = Vec::new();
    hashes
        .try_reserve_exact(len)
        .map_err(|_| StoreError::Custom("not enough memory for the chain's hashes".into()))?;
    hashes.resize(len, H256::zero());
    let shared = Mutex::new(hashes);
    for_each_byte(&|low| {
        if stop.load(Ordering::Relaxed) {
            return Err(invalid("the check was stopped".into()));
        }
        let rows = read_canonical_hashes(view, low, end)?;
        let mut hashes = shared.lock().map_err(|_| StoreError::LockError)?;
        for (number, hash) in rows {
            hashes[number as usize] = hash;
        }
        Ok(())
    })?;
    let mut canonical = shared.into_inner().map_err(|_| StoreError::LockError)?;
    canonical[0] = genesis;
    canonical[len - 1] = head;

    // A count is not enough: a repeated header could stand in for a missing one.
    let seen: Vec<AtomicU64> = (0..len / 64 + 1).map(|_| AtomicU64::new(0)).collect();
    let count = AtomicUsize::new(0);
    for_each_byte(&|first| {
        visit_linked_headers(view, first, &canonical, &mut |header, record| {
            let (word, bit) = (header.number as usize / 64, 1 << (header.number % 64));
            if seen[word].fetch_or(bit, Ordering::Relaxed) & bit != 0 {
                return Err(invalid(format!("header #{} is repeated", header.number)));
            }
            count.fetch_add(1, Ordering::Relaxed);
            visit(header, record)
        })
    })?;
    let count = count.into_inner();
    if count != len - 1 {
        return Err(invalid(format!(
            "only {count} of {end} headers lead from genesis to the expected block"
        )));
    }
    Ok(())
}

/// Read-only access to the history files of a datadir that is not trusted.
pub struct HistoryArchive {
    /// For headers and hashes, which are small.
    small: Arc<dyn StorageReadView>,
    view: Arc<dyn StorageReadView>,
}

impl HistoryArchive {
    /// Everything that a start reads before the checks of a node can run, apart from the bytecode: the rows
    /// of [`Self::verify_pointers`], and the roots and the free list of the state file. Quick.
    #[cfg(feature = "ethrexdb")]
    pub fn verify_start(&self, datadir: &Path) -> Result<(), StoreError> {
        use crate::EthrexDbStateIntegrity::{CorruptResettable, HardError, Ok as Intact};
        self.verify_pointers()?;
        match crate::validate_ethrexdb_state_file_readonly(datadir) {
            Intact { head: Some(_) } => Ok(()),
            Intact { head: None } => Err(StoreError::Custom("there is no state".into())),
            CorruptResettable { reason } | HardError { reason } => Err(StoreError::Custom(reason)),
        }
    }

    /// Whether the numbers that every start reads are numbers, and no mark of something unfinished is there
    /// that a snapshot cannot have.
    pub fn verify_pointers(&self) -> Result<(), StoreError> {
        for index in [
            ChainDataIndex::EarliestBlockNumber,
            ChainDataIndex::FinalizedBlockNumber,
            ChainDataIndex::SafeBlockNumber,
            ChainDataIndex::LatestBlockNumber,
            ChainDataIndex::PendingBlockNumber,
            ChainDataIndex::TxIndexFloor,
        ] {
            if let Some(raw) = self.small.get(CHAIN_DATA, &chain_data_key(index))? {
                crate::store::decode_block_number(raw)?;
            }
        }
        if let Some(raw) = self.small.get(MISC_VALUES, FLUSHED_UPTO_KEY)? {
            crate::store::decode_flushed_upto(&raw)?;
        }
        for mark in [
            crate::reorg_marker::DEEP_REORG_MARKER_KEY,
            crate::store::SNAP_RECOVERY_IN_PROGRESS_KEY,
        ] {
            if self.small.get(MISC_VALUES, mark)?.is_some() {
                let mark = String::from_utf8_lossy(mark);
                return Err(invalid(format!("it has the mark {mark}")));
            }
        }
        Ok(())
    }

    /// Check the bytecode file up to where this history says that it is complete. What a crash left after
    /// that is removed by the next start, and does not matter.
    #[cfg(feature = "ethrexdb")]
    pub fn verify_code(&self, code_slab: &Path) -> Result<(), StoreError> {
        crate::backend::ethrexdb_hybrid::verify_snapshot_code_floor(
            self.view.as_ref(),
            code_slab,
            &Default::default(),
        )
        .map(drop)
    }

    /// The history in a view of an open database.
    pub(crate) fn over(view: Arc<dyn StorageReadView>) -> Self {
        Self {
            small: view.clone(),
            view,
        }
    }

    pub fn open(datadir: &Path) -> Result<Self, StoreError> {
        let [small, view] =
            open_untrusted_history_views(datadir, [MAX_HEADER_BYTES, MAX_VALUE_BYTES])?
                .ok_or_else(|| invalid("missing chain_history".into()))?;
        Ok(Self { small, view })
    }

    /// Whether a snap sync has begun to replace the state of this database, and has not ended.
    pub fn is_snap_recovery_in_progress(&self) -> Result<bool, StoreError> {
        let mark = self.small.get(
            crate::api::tables::MISC_VALUES,
            crate::store::SNAP_RECOVERY_IN_PROGRESS_KEY,
        )?;
        Ok(mark.is_some())
    }

    /// The newest canonical block, as the last process left it.
    pub fn latest_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        let key = chain_data_key(ChainDataIndex::LatestBlockNumber);
        let latest = self.small.get(CHAIN_DATA, &key)?;
        latest.map(crate::store::decode_block_number).transpose()
    }

    /// Check the blocks after the one of the state, which a node executes when it starts: without a good
    /// one it may not start at all. Quick, as there are few of them.
    #[cfg(feature = "ethrexdb")]
    pub fn verify_replay_tail(&self, durable: (BlockNumber, H256)) -> Result<(), StoreError> {
        use crate::store::{decode_block_number, decode_flushed_upto};
        const PART: u64 = 256;
        let view = self.view.as_ref();
        let tip = view
            .get(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
            )?
            .map(decode_block_number)
            .transpose()?
            .ok_or(StoreError::MissingLatestBlockNumber)?;
        let flushed = view.get(MISC_VALUES, FLUSHED_UPTO_KEY)?;
        let flushed = flushed.map(|raw| decode_flushed_upto(&raw)).transpose()?;
        if tip < durable.0 || flushed.is_some_and(|flushed| flushed < tip) {
            return Err(invalid("it is incomplete".into()));
        }
        let mut parent = durable;
        loop {
            let last = tip.min(parent.0.saturating_add(PART));
            let headers = self.canonical_headers(parent.0..=last)?;
            let hash = |header: &BlockHeader| header.compute_block_hash(&NativeCrypto);
            if headers.first().map(hash) != Some(parent.1) {
                return Err(invalid(format!("block #{} is another one", parent.0)));
            }
            for header in &headers[1..] {
                let number = header.number;
                let raw = view
                    .get(BODIES, &hash(header).encode_to_vec())?
                    .ok_or_else(|| invalid(format!("missing body #{number}")))?;
                let mut body = BlockBodyRLP::from_bytes(raw).to()?;
                normalize_legacy_withdrawals(header, &mut body);
                validate_historical_block_body(header, &body, &NativeCrypto)
                    .map_err(|err| invalid(format!("body #{number}: {err}")))?;
            }
            if last == tip {
                return Ok(());
            }
            parent = (last, headers.last().map(hash).unwrap_or_default());
        }
    }

    /// What [`Store::verify_snapshot_history`] and [`Store::verify_snapshot_code_slab`] check, before the
    /// state of block `durable` is there. The caller has to make sure that it is of that block. `stop`
    /// ends it with an error.
    #[cfg(feature = "ethrexdb")]
    pub fn verify_snapshot(
        &self,
        durable: (BlockNumber, H256),
        code_slab: &Path,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<(BlockNumber, H256), StoreError> {
        use crate::store::{decode_block_number, decode_flushed_upto};
        let view = self.view.as_ref();
        let flushed = view.get(MISC_VALUES, FLUSHED_UPTO_KEY)?;
        let flushed = flushed.map(|raw| decode_flushed_upto(&raw)).transpose()?;
        let earliest = view
            .get(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::EarliestBlockNumber),
            )?
            .map(decode_block_number)
            .transpose()?
            .ok_or(StoreError::MissingEarliestBlockNumber)?;
        let tip = crate::store::verify_canonical_history(view, durable, flushed, earliest, stop)?;
        crate::store::verify_code_slab(view, code_slab, stop)?;
        Ok(tip)
    }

    /// [`visit_canonical_chain`] over this archive.
    pub fn visit_canonical_chain(
        &self,
        genesis: H256,
        end: BlockNumber,
        head: H256,
        visit: &(dyn Fn(&BlockHeader, HeaderRecord) -> Result<(), StoreError> + Sync),
    ) -> Result<(), StoreError> {
        visit_canonical_chain(
            self.small.as_ref(),
            genesis,
            end,
            head,
            visit,
            &Default::default(),
        )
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
            if key != header.compute_block_hash(&NativeCrypto).encode_to_vec()
                || header.number != number
                || headers.last().is_some_and(|parent| {
                    parent.compute_block_hash(&NativeCrypto) != header.parent_hash
                })
            {
                return Err(invalid(format!(
                    "header #{number} is not the one that its key names, or does not extend its parent"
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
        // One at a time: many keys can point to the same large value, so a batch could load far
        // more than the block's limit before anyone adds it up.
        for index in 0..body.transactions.len() as u64 {
            let Some(raw) = self.view.get(RECEIPTS_V2, &receipt_key(&hash, index))? else {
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
    use ethrex_common::types::{Transaction, compute_transactions_root};
    use ethrex_rlp::encode::encode_length;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Answers every receipt with the same large value and counts what it handed out.
    struct LargeReceipts {
        body: Vec<u8>,
        loaded: AtomicU64,
    }

    impl StorageReadView for LargeReceipts {
        fn get(&self, table: &'static str, _: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            if table == BODIES {
                return Ok(Some(self.body.clone()));
            }
            let value = vec![0; 1024 * 1024];
            self.loaded.fetch_add(value.len() as u64, Ordering::Relaxed);
            Ok(Some(value))
        }

        fn prefix_iterator(
            &self,
            _: &'static str,
            _: &[u8],
        ) -> Result<Box<dyn Iterator<Item = Row> + '_>, StoreError> {
            Ok(Box::new(std::iter::empty()))
        }

        fn first_key(&self, _: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            Ok(None)
        }

        fn last_key(&self, _: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            Ok(None)
        }
    }

    #[test]
    fn receipts_are_added_up_while_they_load() {
        let body = BlockBody {
            transactions: vec![Transaction::EIP1559Transaction(Default::default()); 500],
            ..Default::default()
        };
        let header = BlockHeader {
            gas_used: 500 * MIN_TRANSACTION_GAS,
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            transactions_root: compute_transactions_root(&body.transactions, &NativeCrypto),
            ..Default::default()
        };
        let view = Arc::new(LargeReceipts {
            body: BlockBodyRLP::from(body).bytes().clone(),
            loaded: AtomicU64::new(0),
        });
        let archive = HistoryArchive {
            small: view.clone(),
            view: view.clone(),
        };
        let why = archive.block_data(&header).unwrap().unwrap_err();
        assert!(why.contains("receipt"), "{why}");
        assert!(view.loaded.load(Ordering::Relaxed) <= 2 * 1024 * 1024);
    }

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
