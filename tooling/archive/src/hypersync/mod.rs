//! **Ethrex HyperSync** — Instant Virtual Archive, 16-Shard Progressive Verified History
//! (Temporal Merkle Sweep), Joint Live+History Columnar Wire Codec, Zero-Wire Compact Local
//! Transaction Locator, and Reverse-Time Priority Multi-Transport Materializer.
//!
//! HyperSync decouples **Time-to-Serving Verified Historical RPC** (minutes, backed by
//! cryptographically verified remote witnesses anchored to canonical Ethereum state roots) from
//! **Time-to-100%-Local** (progressive shard-by-shard verification and promotion into local
//! immutable storage with zero merge/compaction write amplification).

pub mod columnar;
pub mod scheduler;
pub mod temporal_sweep;
pub mod tx_locator;
pub mod witness;

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::Path,
};

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::error::StoreError;
use serde::{Deserialize, Serialize};

/// Modular installation profile for historical data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArchiveHistoryProfile {
    /// Serve verified historical RPC immediately via authenticated remote witnesses and remote
    /// chain history while keeping minimal local storage.
    Remote,
    /// Materialize complete live state + code + historical state (`#0..=D`) locally while leaving
    /// bulk historical bodies/receipts remote or optional.
    StateLocal,
    /// Materialize complete live state + historical state + full chain history locally with local
    /// compact transaction locator.
    FullLocal,
}

/// Honest, machine-readable synchronization and capability state reported by HyperSync.
///
/// Explicitly distinguishes remote-backed verified state, locally verified first-nibble shards,
/// full local historical segments, and EVM execution assurance so operators never mistake
/// remote-backed or state-root-verified sync for FullSync execution replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyperSyncCapabilities {
    pub profile: ArchiveHistoryProfile,
    /// Authenticated durable checkpoint block anchored to Ethereum consensus.
    pub checkpoint_block: BlockNumber,
    pub checkpoint_hash: H256,
    pub checkpoint_state_root: H256,
    /// Whether historical state RPCs are backed by cryptographically verified remote witnesses.
    pub remote_verified_state_enabled: bool,
    /// 16-bit bitmask of first-nibble account shards (`0x0..0xF`) that have completed full
    /// bottom-up Temporal Merkle Sweep verification and been promoted to 100% local serving.
    pub verified_local_shards_mask: u16,
    /// Lowest block covered by local historical state segments (when mounted).
    pub local_state_history_from: Option<BlockNumber>,
    /// Lowest block covered by local chain payloads (bodies + receipts).
    pub local_chain_history_from: Option<BlockNumber>,
    /// Lowest block covered by local compact transaction locator.
    pub local_tx_locator_from: Option<BlockNumber>,
    /// `true` ONLY if every historical state transition was independently re-executed by the EVM
    /// (FullSync) or verified by an execution validity proof; `false` for state-root-only sweep.
    pub execution_rules_verified: bool,
}

impl HyperSyncCapabilities {
    /// Returns `true` when all 16 account-hash shards (`0x0..0xF`) have been verified and
    /// promoted to local serving.
    #[inline]
    pub fn all_shards_verified_local(&self) -> bool {
        self.verified_local_shards_mask == u16::MAX
    }

    /// Returns `true` if the shard owning `hashed_address` (first nibble `0..16`) is locally
    /// verified and promoted.
    #[inline]
    pub fn is_shard_verified_local(&self, shard: u8) -> bool {
        shard < 16 && (self.verified_local_shards_mask & (1u16 << shard)) != 0
    }

    /// Number of shards (`0..=16`) promoted to local verified storage.
    #[inline]
    pub fn verified_shard_count(&self) -> u32 {
        self.verified_local_shards_mask.count_ones()
    }
}

/// Persisted atomic shard promotion state stored at `<archive_dir>/hypersync_shards.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardPromotionState {
    pub version: u32,
    pub checkpoint_block: BlockNumber,
    pub checkpoint_hash: H256,
    pub checkpoint_state_root: H256,
    /// Bitmask of verified first-nibble shards (`bit s` = shard `s` passed full Temporal Merkle
    /// Sweep across `0..=checkpoint_block`).
    pub verified_shards_mask: u16,
    /// Per-shard verified block range and root commitment digest.
    pub shard_digests: BTreeMap<u8, H256>,
}

pub const SHARD_PROMOTION_FILE: &str = "hypersync_shards.json";

impl ShardPromotionState {
    pub fn new(
        checkpoint_block: BlockNumber,
        checkpoint_hash: H256,
        checkpoint_state_root: H256,
    ) -> Self {
        Self {
            version: 1,
            checkpoint_block,
            checkpoint_hash,
            checkpoint_state_root,
            verified_shards_mask: 0,
            shard_digests: BTreeMap::new(),
        }
    }

    /// Marks `shard` (`0..16`) verified with its commitment digest.
    pub fn promote_shard(&mut self, shard: u8, digest: H256) -> Result<(), StoreError> {
        if shard >= 16 {
            return Err(StoreError::Custom(format!(
                "invalid first-nibble shard index {shard} (must be 0..16)"
            )));
        }
        self.verified_shards_mask |= 1u16 << shard;
        self.shard_digests.insert(shard, digest);
        Ok(())
    }

    /// Persists promotion state atomically (`temp -> sync_data -> rename -> dir fsync`).
    pub fn save_atomic(&self, archive_dir: &Path) -> Result<(), StoreError> {
        let target = archive_dir.join(SHARD_PROMOTION_FILE);
        let tmp = archive_dir.join(format!(
            ".{SHARD_PROMOTION_FILE}.tmp.{}",
            std::process::id()
        ));
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| StoreError::Custom(format!("failed to serialize shard state: {e}")))?;
        let mut f = File::create(&tmp)
            .map_err(|e| StoreError::Custom(format!("failed to create {}: {e}", tmp.display())))?;
        f.write_all(&json)
            .map_err(|e| StoreError::Custom(format!("failed to write {}: {e}", tmp.display())))?;
        f.sync_data()
            .map_err(|e| StoreError::Custom(format!("failed to fsync {}: {e}", tmp.display())))?;
        drop(f);
        fs::rename(&tmp, &target).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            StoreError::Custom(format!("failed to publish {}: {e}", target.display()))
        })?;
        if let Ok(dir) = File::open(archive_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Loads `<archive_dir>/hypersync_shards.json` if present (rejecting symlinks and corrupt
    /// bitmasks inconsistent with `shard_digests`).
    pub fn load_if_present(archive_dir: &Path) -> Result<Option<Self>, StoreError> {
        let path = archive_dir.join(SHARD_PROMOTION_FILE);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat {}: {e}",
                    path.display()
                )));
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::Custom(format!(
                        "refusing symlinked or non-file {}",
                        path.display()
                    )));
                }
            }
        }
        let bytes = fs::read(&path)
            .map_err(|e| StoreError::Custom(format!("failed to read {}: {e}", path.display())))?;
        let state: Self = serde_json::from_slice(&bytes)
            .map_err(|e| StoreError::Custom(format!("malformed {}: {e}", path.display())))?;
        if state.version != 1 {
            return Err(StoreError::Custom(format!(
                "unsupported shard promotion state version {}",
                state.version
            )));
        }
        for s in 0..16u8 {
            let bit = (state.verified_shards_mask & (1u16 << s)) != 0;
            if bit && !state.shard_digests.contains_key(&s) {
                return Err(StoreError::Custom(format!(
                    "corrupt shard promotion state: shard {s} marked verified without digest"
                )));
            }
        }
        Ok(Some(state))
    }
}
