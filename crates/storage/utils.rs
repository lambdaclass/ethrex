/// Represents the key for each unique value of the chain data stored in the db
//  Stores chain-specific data such as chain id and latest finalized/pending/safe block number
#[derive(Debug, Copy, Clone)]
pub enum ChainDataIndex {
    ChainConfig = 0,
    EarliestBlockNumber = 1,
    FinalizedBlockNumber = 2,
    SafeBlockNumber = 3,
    LatestBlockNumber = 4,
    PendingBlockNumber = 5,
    TxIndexFloor = 6,
    // First written, by unreleased builds only, as the marker of a reconciled
    // transaction index floor alone. The reconciliation that wrote it corrected
    // `EarliestBlockNumber` first, so it already stood for both bounds and the value
    // is kept.
    HistoryBoundsReconciled = 7,
    /// The stretch of `FULLSYNC_HEADERS` full sync has verified as one chain, a
    /// `FullSyncHeadersCheckpoint`. Absent on databases written before it existed.
    FullSyncHeadersCheckpoint = 8,
    /// The chain history the database keeps, a `RecordedChainHistory`. Absent on a database
    /// that keeps all of it.
    ChainHistoryRetention = 9,
    /// Highest block whose `FULLSYNC_REPLAY` row has been deleted, once any has. Absent
    /// before the first deletion.
    FullSyncReplayPrunedThrough = 10,
    /// Lowest block from which canonical block bodies are continuously available (including
    /// mounted immutable `HistoryFileV1` segments).
    BodyFloor = 11,
    /// Lowest block from which canonical block receipts/logs are continuously available
    /// (including mounted immutable `HistoryFileV1` segments).
    ReceiptFloor = 12,
    /// Highest block whose mounted immutable chain history has been cryptographically verified
    /// against canonical headers (`transactions_root`, `ommers_hash`, `withdrawals_root`,
    /// `receipts_root`, `logs_bloom`).
    VerifiedHistoryThrough = 13,
    /// Active published generation counter under `<datadir>/chain_history/generations/`.
    ActiveHistoryGeneration = 14,
}

/// Represents the key for each unique value of the snap state stored in the db
//  Stores the snap state from previous sync cycles. Currently stores the header & state trie download checkpoint
//, but will later on also include the body download checkpoint and the last pivot used
#[derive(Debug, Copy, Clone)]
pub enum SnapStateIndex {
    // Hash of the last downloaded header in a previous sync cycle that was aborted
    HeaderDownloadCheckpoint = 0,
    // Last key fetched from the state trie
    StateTrieKeyCheckpoint = 1,
    // Paths from the state trie in need of healing
    StateHealPaths = 2,
    // Trie Rebuild Checkpoint (Current State Trie Root, Last Inserted Key Per Segment)
    StateTrieRebuildCheckpoint = 3,
    // Storage tries awaiting rebuild (AccountHash, ExpectedRoot)
    StorageTrieRebuildPending = 4,
}

/// CRC32C (Castagnoli) of `bytes`, one bit at a time: for headers and small tables.
pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    /// The check value of the CRC-32C every catalogue of checksums gives.
    #[test]
    fn crc32c_matches_its_check_value() {
        assert_eq!(super::crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(super::crc32c(b""), 0);
    }
}
