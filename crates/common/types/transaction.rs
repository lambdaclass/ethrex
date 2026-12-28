use std::{cmp::min, fmt::Display};
#[cfg(not(target_os = "zkvm"))]
use std::{
    hash::BuildHasher,
    num::NonZeroUsize,
    sync::{LazyLock, Mutex},
};

use crate::utils::keccak;
use bytes::Bytes;
use ethereum_types::{Address, H256, U256};
use ethrex_crypto::{Crypto, CryptoError, NativeCrypto};
#[cfg(not(target_os = "zkvm"))]
use lru::LruCache;
pub use mempool::MempoolTransaction;

#[cfg(not(target_os = "zkvm"))]
const MAX_SIGNER_CACHE_ENTRIES: usize = 100_000;
#[cfg(not(target_os = "zkvm"))]
const SIGNER_CACHE_SHARDS: usize = 64;
#[cfg(not(target_os = "zkvm"))]
const SIGNER_CACHE_ENTRIES_PER_SHARD: usize = MAX_SIGNER_CACHE_ENTRIES / SIGNER_CACHE_SHARDS;
/// Per-shard capacity reserved for verified active-mempool signers promoted via
/// `refresh_global_signer_cache` (~25% of total capacity, ~25k entries), isolated from gossip
/// churn in the probationary LRU.
#[cfg(not(target_os = "zkvm"))]
const SIGNER_CACHE_PROTECTED_PER_SHARD: usize = SIGNER_CACHE_ENTRIES_PER_SHARD / 4;
#[cfg(not(target_os = "zkvm"))]
const SIGNER_CACHE_PROBATIONARY_PER_SHARD: usize =
    SIGNER_CACHE_ENTRIES_PER_SHARD - SIGNER_CACHE_PROTECTED_PER_SHARD;

#[cfg(not(target_os = "zkvm"))]
struct SignerCacheShard {
    probationary: LruCache<H256, Address, crate::seeded_hash::SeededState>,
    protected: LruCache<H256, Address, crate::seeded_hash::SeededState>,
}

#[cfg(not(target_os = "zkvm"))]
impl SignerCacheShard {
    fn new() -> Self {
        Self {
            probationary: LruCache::with_hasher(
                NonZeroUsize::new(SIGNER_CACHE_PROBATIONARY_PER_SHARD)
                    .expect("SIGNER_CACHE_PROBATIONARY_PER_SHARD is non-zero"),
                crate::seeded_hash::SeededState::default(),
            ),
            protected: LruCache::with_hasher(
                NonZeroUsize::new(SIGNER_CACHE_PROTECTED_PER_SHARD)
                    .expect("SIGNER_CACHE_PROTECTED_PER_SHARD is non-zero"),
                crate::seeded_hash::SeededState::default(),
            ),
        }
    }

    fn get(&mut self, tx_hash: &H256) -> Option<Address> {
        if let Some(&addr) = self.protected.get(tx_hash) {
            return Some(addr);
        }
        self.probationary.get(tx_hash).copied()
    }

    fn insert_probationary(&mut self, tx_hash: H256, addr: Address) {
        if self.protected.get(&tx_hash).is_some() {
            return;
        }
        self.probationary.put(tx_hash, addr);
    }

    fn promote_if_present(&mut self, tx_hash: &H256) {
        if self.protected.get(tx_hash).is_some() {
            return;
        }
        if let Some(addr) = self.probationary.pop(tx_hash) {
            self.protected.put(*tx_hash, addr);
        }
    }

    fn insert_protected(&mut self, tx_hash: H256, addr: Address) {
        self.probationary.pop(&tx_hash);
        self.protected.put(tx_hash, addr);
    }
}

/// Lightweight handle created exclusively by [`Transaction::prepare_global_signer_cache_promotion`]
/// that promotes an already-verified `(tx_hash, sender)` entry in `GLOBAL_SIGNER_CACHE` into the
/// bounded protected tier without re-borrowing the moved [`Transaction`]. Never inserts unverified
/// signers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedSignerPromotion {
    #[cfg(not(target_os = "zkvm"))]
    tx_hash: H256,
}

impl VerifiedSignerPromotion {
    /// Promotes the already-verified entry in `GLOBAL_SIGNER_CACHE` into the bounded protected
    /// tier if present. No-op on `zkvm` targets.
    pub fn promote(self) {
        #[cfg(not(target_os = "zkvm"))]
        {
            let shard = signer_cache_shard(&self.tx_hash);
            let mut cache = shard.lock().unwrap_or_else(|e| e.into_inner());
            cache.promote_if_present(&self.tx_hash);
        }
    }
}

/// Cryptographically verified `(tx_hash, sender)` record produced solely by
/// [`Transaction::verify_signer_record`] from freshly encoded canonical bytes and ECDSA recovery
/// (or a verified `GLOBAL_SIGNER_CACHE` hit), never from caller-writable transaction cells.
/// Allows repeated O(1) promotion and restoration into `GLOBAL_SIGNER_CACHE`'s protected tier
/// without re-encoding, rehashing, or re-running secp256k1 recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedSignerRecord {
    tx_hash: H256,
    sender: Address,
}

impl VerifiedSignerRecord {
    /// Returns the verified canonical transaction hash.
    #[inline]
    pub fn tx_hash(&self) -> H256 {
        self.tx_hash
    }

    /// Returns the verified recovered sender address.
    #[inline]
    pub fn sender(&self) -> Address {
        self.sender
    }

    /// Promotes or restores this verified `(tx_hash, sender)` entry in `GLOBAL_SIGNER_CACHE`'s
    /// bounded protected tier with zero hashing or ECDSA work. No-op on `zkvm` targets.
    pub fn refresh_in_global_cache(&self) {
        #[cfg(not(target_os = "zkvm"))]
        {
            let shard = signer_cache_shard(&self.tx_hash);
            let mut cache = shard.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert_protected(self.tx_hash, self.sender);
        }
    }

    /// Promotes or restores a batch of verified `(tx_hash, sender)` records into
    /// `GLOBAL_SIGNER_CACHE`'s bounded protected tier, acquiring each shard mutex at most once
    /// (at most `SIGNER_CACHE_SHARDS` lock acquisitions regardless of batch size). No-op on
    /// `zkvm` targets.
    pub fn refresh_batch_in_global_cache<'a>(
        records: impl IntoIterator<Item = &'a VerifiedSignerRecord>,
    ) {
        Self::refresh_batch_in_global_cache_until(records, || false);
    }

    /// Like [`Self::refresh_batch_in_global_cache`], checking `should_stop` before acquiring each
    /// shard mutex so an incoming `engine_newPayload` cancellation yields immediately.
    pub fn refresh_batch_in_global_cache_until<'a>(
        records: impl IntoIterator<Item = &'a VerifiedSignerRecord>,
        should_stop: impl Fn() -> bool,
    ) {
        #[cfg(target_os = "zkvm")]
        {
            let _ = (records, should_stop);
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            if should_stop() {
                return;
            }
            let mut buckets: [Vec<VerifiedSignerRecord>; SIGNER_CACHE_SHARDS] =
                core::array::from_fn(|_| Vec::new());
            for &rec in records {
                let idx = signer_cache_shard_index(&rec.tx_hash);
                buckets[idx].push(rec);
            }
            for (idx, bucket) in buckets.into_iter().enumerate() {
                if bucket.is_empty() {
                    continue;
                }
                if should_stop() {
                    break;
                }
                let mut cache = GLOBAL_SIGNER_CACHE[idx]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for rec in bucket {
                    cache.insert_protected(rec.tx_hash, rec.sender);
                }
            }
        }
    }
}

/// Opaque, crate-sealed verified canonical transaction digest paired with an immutable snapshot
/// of the transaction's signed/canonical fields.
///
/// External crates can only construct the empty [`Default`] instance; only
/// [`Transaction::decode_canonical_seeded`] populates it from freshly decoded canonical bytes.
/// Before reusing the cached digest in `GLOBAL_SIGNER_CACHE`, [`Transaction`] checks that every
/// canonical field still matches the snapshot (comparing `data: Bytes` in O(1) via refcounted
/// buffer identity), automatically invalidating the digest if any public field was mutated or if
/// a digest was copied from another transaction.
#[derive(Clone, Debug, Default)]
pub struct VerifiedTxDigest(OnceCell<Box<VerifiedTxDigestInner>>);

impl PartialEq for VerifiedTxDigest {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for VerifiedTxDigest {}

#[derive(Clone, Debug)]
struct VerifiedTxDigestInner {
    hash: H256,
    snapshot: VerifiedTxSnapshot,
}

#[derive(Clone, Debug)]
enum VerifiedTxSnapshot {
    Legacy {
        nonce: u64,
        gas_price: U256,
        gas: u64,
        to: TxKind,
        value: U256,
        data: Bytes,
        v: U256,
        r: U256,
        s: U256,
    },
    EIP2930 {
        chain_id: u64,
        nonce: u64,
        gas_price: U256,
        gas_limit: u64,
        to: TxKind,
        value: U256,
        data: Bytes,
        access_list: AccessList,
        signature_y_parity: U256,
        signature_r: U256,
        signature_s: U256,
    },
    EIP1559 {
        chain_id: u64,
        nonce: u64,
        max_priority_fee_per_gas: u64,
        max_fee_per_gas: u64,
        gas_limit: u64,
        to: TxKind,
        value: U256,
        data: Bytes,
        access_list: AccessList,
        signature_y_parity: U256,
        signature_r: U256,
        signature_s: U256,
    },
    EIP4844 {
        chain_id: u64,
        nonce: u64,
        max_priority_fee_per_gas: u64,
        max_fee_per_gas: u64,
        gas: u64,
        to: Address,
        value: U256,
        data: Bytes,
        access_list: AccessList,
        max_fee_per_blob_gas: U256,
        blob_versioned_hashes: Vec<H256>,
        signature_y_parity: U256,
        signature_r: U256,
        signature_s: U256,
    },
    EIP7702 {
        chain_id: u64,
        nonce: u64,
        max_priority_fee_per_gas: u64,
        max_fee_per_gas: u64,
        gas_limit: u64,
        to: Address,
        value: U256,
        data: Bytes,
        access_list: AccessList,
        authorization_list: AuthorizationList,
        signature_y_parity: U256,
        signature_r: U256,
        signature_s: U256,
    },
    FeeToken {
        chain_id: u64,
        nonce: u64,
        max_priority_fee_per_gas: u64,
        max_fee_per_gas: u64,
        gas_limit: u64,
        to: TxKind,
        value: U256,
        data: Bytes,
        access_list: AccessList,
        fee_token: Address,
        signature_y_parity: U256,
        signature_r: U256,
        signature_s: U256,
    },
}

/// O(1) identity check for refcounted immutable `Bytes`: while `saved` is held alive in
/// `VerifiedTxSnapshot`, its backing slice is immutable and cannot be freed or reused by another
/// allocation, so matching `(as_ptr(), len())` guarantees identical contents without scanning.
#[inline]
fn bytes_identical(a: &Bytes, b: &Bytes) -> bool {
    (a.is_empty() && b.is_empty()) || (a.len() == b.len() && a.as_ptr() == b.as_ptr())
}

/// Process-seeded shard selector so crafted transaction hashes cannot concentrate contention or
/// evictions onto a chosen `GLOBAL_SIGNER_CACHE` shard.
#[cfg(not(target_os = "zkvm"))]
static SIGNER_CACHE_SHARD_HASHER: LazyLock<crate::seeded_hash::SeededState> =
    LazyLock::new(crate::seeded_hash::SeededState::default);

/// Global sharded cache mapping transaction hash → recovered sender address.
/// Sharded across 64 independent mutexes with process-seeded shard routing and a bounded
/// protected tier for verified active-mempool signers. Compiled out on `zkvm` targets.
#[cfg(not(target_os = "zkvm"))]
static GLOBAL_SIGNER_CACHE: LazyLock<[Mutex<SignerCacheShard>; SIGNER_CACHE_SHARDS]> =
    LazyLock::new(|| core::array::from_fn(|_| Mutex::new(SignerCacheShard::new())));

#[cfg(not(target_os = "zkvm"))]
#[inline]
fn signer_cache_shard_index(tx_hash: &H256) -> usize {
    (SIGNER_CACHE_SHARD_HASHER.hash_one(tx_hash) as usize) & (SIGNER_CACHE_SHARDS - 1)
}

#[cfg(not(target_os = "zkvm"))]
#[inline]
fn signer_cache_shard(tx_hash: &H256) -> &'static Mutex<SignerCacheShard> {
    &GLOBAL_SIGNER_CACHE[signer_cache_shard_index(tx_hash)]
}

/// Eagerly initializes the process-wide signer cache shards and shard hasher at node startup so
/// the first `engine_newPayload` incurs no lazy `LazyLock` initialization overhead.
pub fn warm_up_signer_cache() {
    #[cfg(not(target_os = "zkvm"))]
    {
        core::hint::black_box(&*SIGNER_CACHE_SHARD_HASHER);
        core::hint::black_box(&*GLOBAL_SIGNER_CACHE);
    }
}
use rkyv::{Archive, Deserialize as RDeserialize, Serialize as RSerialize};
use serde::{Serialize, ser::SerializeStruct};
pub use serde_impl::{
    AccessListEntry, AuthorizationTupleEntry, FrameEntry, GenericTransaction,
    GenericTransactionError,
};

/// The serialized length of a default eip1559 transaction
pub const EIP1559_DEFAULT_SERIALIZED_LENGTH: usize = 15;

use ethrex_rlp::{
    constants::RLP_NULL,
    decode::{RLPDecode, decode_bytes, decode_rlp_item},
    encode::{PayloadRLPEncode, RLPEncode, list_length},
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};

#[cfg(all(feature = "zisk", target_os = "zkvm", target_vendor = "zisk"))]
use super::unsync_cell::OnceCell;
use crate::types::{
    AccessList, AuthorizationList, BlobsBundle,
    constants::{CELLS_PER_EXT_BLOB, VERSIONED_HASH_VERSION_KZG},
    frame_ssz::{self, FrameHashError, SIGNING_PREIMAGE_LENGTH, SSZ_BYTES_PER_CHUNK, SszRoot},
};
#[cfg(not(all(feature = "zisk", target_os = "zkvm", target_vendor = "zisk")))]
use once_cell::sync::OnceCell;

// The `#[serde(untagged)]` attribute allows the `Transaction` enum to be serialized without
// a tag indicating the variant type. This means that Serde will serialize the enum's variants
// directly according to the structure of the variant itself.
// For each variant, Serde will use the serialization logic implemented
// for the inner type of that variant (like `LegacyTransaction`, `EIP2930Transaction`, etc.).
// The serialization will fail if the data does not match the structure of any variant.
//
// A custom Deserialization method is implemented to match the specific transaction `type`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, RSerialize, RDeserialize, Archive)]
#[serde(untagged)]
pub enum Transaction {
    LegacyTransaction(LegacyTransaction),
    EIP2930Transaction(EIP2930Transaction),
    EIP1559Transaction(EIP1559Transaction),
    EIP4844Transaction(EIP4844Transaction),
    EIP7702Transaction(EIP7702Transaction),
    PrivilegedL2Transaction(PrivilegedL2Transaction),
    FeeTokenTransaction(FeeTokenTransaction),
    FrameTransaction(FrameTransaction),
}

/// The same as a Transaction enum, only that blob transactions are in wrapped format, including
/// the blobs bundle.
/// PrivilegedL2Transaction is not included as it is not expected to be sent over P2P.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum P2PTransaction {
    LegacyTransaction(LegacyTransaction),
    EIP2930Transaction(EIP2930Transaction),
    EIP1559Transaction(EIP1559Transaction),
    EIP4844TransactionWithBlobs(WrappedEIP4844Transaction),
    EIP7702Transaction(EIP7702Transaction),
    FeeTokenTransaction(FeeTokenTransaction),
    FrameTransaction(FrameTransaction),
    /// An EIP-8141 frame transaction carrying blobs, in its EIP-7594 network
    /// wrapper. A blobless frame transaction travels as `FrameTransaction`.
    FrameTransactionWithBlobs(WrappedFrameTransaction),
}

impl TryInto<Transaction> for P2PTransaction {
    type Error = String;

    fn try_into(self) -> Result<Transaction, Self::Error> {
        match self {
            P2PTransaction::LegacyTransaction(itx) => Ok(Transaction::LegacyTransaction(itx)),
            P2PTransaction::EIP2930Transaction(itx) => Ok(Transaction::EIP2930Transaction(itx)),
            P2PTransaction::EIP1559Transaction(itx) => Ok(Transaction::EIP1559Transaction(itx)),
            P2PTransaction::EIP7702Transaction(itx) => Ok(Transaction::EIP7702Transaction(itx)),
            P2PTransaction::FrameTransaction(itx) => Ok(Transaction::FrameTransaction(itx)),
            _ => Err("Can't convert blob p2p transaction into regular transaction. Blob bundle would be lost.".to_string()),
        }
    }
}

impl P2PTransaction {
    /// The network form of a blob-carrying `tx` with its `blobs_bundle`: the
    /// EIP-7594 wrapper of an EIP-4844 transaction or of an EIP-8141 frame
    /// transaction with blobs. `None` for a transaction that carries no blobs.
    pub fn with_blobs_bundle(tx: Transaction, blobs_bundle: BlobsBundle) -> Option<Self> {
        let wrapper_version = (blobs_bundle.version != 0).then_some(blobs_bundle.version);
        match tx {
            Transaction::EIP4844Transaction(tx) => Some(Self::EIP4844TransactionWithBlobs(
                WrappedEIP4844Transaction {
                    tx,
                    wrapper_version,
                    blobs_bundle,
                },
            )),
            Transaction::FrameTransaction(tx) if !tx.blob_versioned_hashes.is_empty() => {
                Some(Self::FrameTransactionWithBlobs(WrappedFrameTransaction {
                    tx,
                    wrapper_version,
                    blobs_bundle,
                }))
            }
            _ => None,
        }
    }

    /// Splits a transaction received from a peer into the transaction and, for a
    /// network-wrapped blob-carrying one, its blobs bundle.
    pub fn into_transaction_and_blobs(self) -> Result<(Transaction, Option<BlobsBundle>), String> {
        match self {
            Self::EIP4844TransactionWithBlobs(wrapped) => Ok((
                Transaction::EIP4844Transaction(wrapped.tx),
                Some(wrapped.blobs_bundle),
            )),
            Self::FrameTransactionWithBlobs(wrapped) => Ok((
                Transaction::FrameTransaction(wrapped.tx),
                Some(wrapped.blobs_bundle),
            )),
            other => Ok((other.try_into()?, None)),
        }
    }

    /// The versioned hashes and blobs bundle of a network-wrapped blob-carrying
    /// transaction.
    pub fn blob_parts(&self) -> Option<(&[H256], &BlobsBundle)> {
        match self {
            Self::EIP4844TransactionWithBlobs(wrapped) => {
                Some((&wrapped.tx.blob_versioned_hashes, &wrapped.blobs_bundle))
            }
            Self::FrameTransactionWithBlobs(wrapped) => {
                Some((&wrapped.tx.blob_versioned_hashes, &wrapped.blobs_bundle))
            }
            _ => None,
        }
    }

    /// Whether a network-wrapped blob-carrying transaction came without its whole sidecar: a
    /// blob, its commitment and its proofs for each of its versioned hashes, of which there is
    /// at least one. Where `elides_blobs` is set, as in eth/72 (EIP-8070), an EIP-4844
    /// transaction in the version 1 wrapper (EIP-7594) may leave its blobs out, all of them:
    /// its cell proofs verify the cells fetched in their place, which the blob proofs of a
    /// version 0 wrapper cannot. An EIP-8141 frame transaction never leaves them out. Only
    /// lengths are compared: whether the commitments are those the versioned hashes name takes
    /// hashing them (see `BlobsBundle::validate_cheap_for_hashes`).
    pub fn lacks_sidecar(&self, elides_blobs: bool) -> bool {
        let Some((blob_versioned_hashes, bundle)) = self.blob_parts() else {
            return false;
        };
        let blob_count = blob_versioned_hashes.len();
        let proofs_per_blob = if bundle.version == 0 {
            1
        } else {
            CELLS_PER_EXT_BLOB
        };
        let blobs_elided = elides_blobs
            && bundle.version == 1
            && bundle.blobs.is_empty()
            && matches!(self, Self::EIP4844TransactionWithBlobs(_));
        blob_count == 0
            || bundle.commitments.len() != blob_count
            || bundle.proofs.len() != blob_count.saturating_mul(proofs_per_blob)
            || (!blobs_elided && bundle.blobs.len() != blob_count)
    }
}

impl RLPEncode for P2PTransaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self {
            P2PTransaction::LegacyTransaction(t) => t.encode(buf),
            tx => <[u8] as RLPEncode>::encode(&tx.encode_canonical_to_vec(), buf),
        };
    }
}

impl RLPDecode for P2PTransaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (is_list, payload, remainder) = decode_rlp_item(rlp)?;
        if !is_list {
            let tx_type = *payload.first().ok_or(RLPDecodeError::InvalidLength)?;
            let tx_encoding = payload.get(1..).ok_or(RLPDecodeError::InvalidLength)?;
            // `from_type_byte` is the single gate for valid envelope types: it rejects 0x00
            // (legacy is the bare-list branch below) and any unassigned type byte.
            let tx = match EnvelopeTxType::from_type_byte(tx_type)? {
                EnvelopeTxType::EIP2930 => {
                    P2PTransaction::EIP2930Transaction(EIP2930Transaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::EIP1559 => {
                    P2PTransaction::EIP1559Transaction(EIP1559Transaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::EIP4844 => P2PTransaction::EIP4844TransactionWithBlobs(
                    WrappedEIP4844Transaction::decode(tx_encoding)?,
                ),
                EnvelopeTxType::EIP7702 => {
                    P2PTransaction::EIP7702Transaction(EIP7702Transaction::decode(tx_encoding)?)
                }
                // EIP-8141 §Networking: a frame transaction with blob versioned hashes
                // travels in the EIP-7594 network wrapper and one without them as the
                // plain payload. Either form holding the other's body is malformed, so
                // it is rejected here and never answers a request. Block bodies decode
                // the bare transaction through `Transaction`, not through this type.
                EnvelopeTxType::Frame => {
                    if WrappedFrameTransaction::is_wrapped(tx_encoding)? {
                        let wrapped = WrappedFrameTransaction::decode(tx_encoding)?;
                        if wrapped.tx.blob_versioned_hashes.is_empty() {
                            return Err(RLPDecodeError::Custom(
                                "a frame transaction without blobs is sent without the network wrapper"
                                    .to_string(),
                            ));
                        }
                        P2PTransaction::FrameTransactionWithBlobs(wrapped)
                    } else {
                        let tx = FrameTransaction::decode(tx_encoding)?;
                        if !tx.blob_versioned_hashes.is_empty() {
                            return Err(RLPDecodeError::Custom(
                                "a frame transaction with blobs is sent in the network wrapper"
                                    .to_string(),
                            ));
                        }
                        P2PTransaction::FrameTransaction(tx)
                    }
                }
                EnvelopeTxType::FeeToken => {
                    P2PTransaction::FeeTokenTransaction(FeeTokenTransaction::decode(tx_encoding)?)
                }
                // Privileged (L2) transactions are never gossiped over p2p.
                EnvelopeTxType::Privileged => {
                    return Err(RLPDecodeError::Custom(
                        "privileged transactions are not sent over p2p".to_string(),
                    ));
                }
            };
            Ok((tx, remainder))
        } else {
            // LegacyTransaction
            LegacyTransaction::decode_unfinished(rlp)
                .map(|(tx, rem)| (P2PTransaction::LegacyTransaction(tx), rem))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedEIP4844Transaction {
    pub tx: EIP4844Transaction,
    pub wrapper_version: Option<u8>,
    pub blobs_bundle: BlobsBundle,
}

/// Computes the RLP payload length contributed by the optional `wrapper_version` and the
/// `blobs_bundle` fields (`blobs`, `commitments`, `proofs`) inside a `WrappedEIP4844Transaction`
/// list, without encoding or cloning the sidecar buffers.
pub fn wrapped_eip4844_sidecar_fields_rlp_len(
    wrapper_version: Option<u8>,
    blobs_bundle: &BlobsBundle,
) -> usize {
    wrapper_version.map_or(0, |version| version.length())
        + blobs_bundle.blobs.length()
        + blobs_bundle.commitments.length()
        + blobs_bundle.proofs.length()
}

/// Computes the exact EIP-2718 canonical byte length (`0x03 || rlp([tx, wrapper_version?, blobs,
/// commitments, proofs])`) of a wrapped EIP-4844 transaction from `tx` and precomputed sidecar
/// field lengths (`wrapped_eip4844_sidecar_fields_rlp_len`), eliminating sidecar-sized allocations.
pub fn wrapped_eip4844_canonical_len_from_sidecar_fields(
    tx: &EIP4844Transaction,
    sidecar_fields_rlp_len: usize,
) -> usize {
    1 + list_length(tx.length() + sidecar_fields_rlp_len)
}

/// Computes the exact EIP-2718 canonical byte length of a blob-carrying transaction in its
/// network-wrapped form from `tx` and precomputed sidecar field lengths
/// (`wrapped_eip4844_sidecar_fields_rlp_len`): an EIP-4844 transaction, or an EIP-8141 frame
/// transaction with blobs, whose wrapper (`0x06 || rlp([tx, wrapper_version?, blobs,
/// commitments, proofs])`) has the same sidecar layout. `None` for any other transaction,
/// mirroring [`P2PTransaction::with_blobs_bundle`].
pub fn wrapped_blob_carrying_canonical_len_from_sidecar_fields(
    tx: &Transaction,
    sidecar_fields_rlp_len: usize,
) -> Option<usize> {
    match tx {
        Transaction::EIP4844Transaction(tx) => Some(
            wrapped_eip4844_canonical_len_from_sidecar_fields(tx, sidecar_fields_rlp_len),
        ),
        Transaction::FrameTransaction(tx) if !tx.blob_versioned_hashes.is_empty() => {
            Some(1 + list_length(tx.length() + sidecar_fields_rlp_len))
        }
        _ => None,
    }
}

impl RLPEncode for WrappedEIP4844Transaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let encoder = Encoder::new(buf);
        encoder
            .encode_field(&self.tx)
            .encode_optional_field(&self.wrapper_version)
            .encode_field(&self.blobs_bundle.blobs)
            .encode_field(&self.blobs_bundle.commitments)
            .encode_field(&self.blobs_bundle.proofs)
            .finish();
    }

    fn length(&self) -> usize {
        list_length(
            self.tx.length()
                + wrapped_eip4844_sidecar_fields_rlp_len(self.wrapper_version, &self.blobs_bundle),
        )
    }
}

impl RLPDecode for WrappedEIP4844Transaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(WrappedEIP4844Transaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let Ok((tx, decoder)) = decoder.decode_field("tx") else {
            // Handle the case of blobless transaction
            let (tx, rest) = EIP4844Transaction::decode_unfinished(rlp)?;
            return Ok((
                WrappedEIP4844Transaction {
                    tx,
                    wrapper_version: None,
                    // Empty blobs bundles are not valid
                    blobs_bundle: BlobsBundle::empty(),
                },
                rest,
            ));
        };

        let (wrapper_version, decoder) = decoder.decode_optional_field();
        let (blobs, decoder) = decoder.decode_field("blobs")?;
        let (commitments, decoder) = decoder.decode_field("commitments")?;
        let (proofs, decoder) = decoder.decode_field("proofs")?;

        let wrapped = WrappedEIP4844Transaction {
            tx,
            wrapper_version,
            blobs_bundle: BlobsBundle {
                blobs,
                commitments,
                proofs,
                version: wrapper_version.unwrap_or_default(),
            },
        };
        Ok((wrapped, decoder.finish()?))
    }
}

/// An EIP-8141 frame transaction carrying blobs, in the network wrapper EIP-8141
/// takes from EIP-7594: `rlp([tx_payload_body, wrapper_version, blobs, commitments,
/// cell_proofs])`. It is used wherever an EIP-4844 transaction travels with its
/// sidecar (`PooledTransactions`, `eth_sendRawTransaction`), and never inside a
/// block body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedFrameTransaction {
    pub tx: FrameTransaction,
    pub wrapper_version: Option<u8>,
    pub blobs_bundle: BlobsBundle,
}

impl WrappedFrameTransaction {
    /// Whether a type-6 payload is the network wrapper rather than a bare frame
    /// transaction: the wrapper's first item is the transaction body, a list, where
    /// a bare transaction's first item is its `chain_id`.
    pub fn is_wrapped(rlp: &[u8]) -> Result<bool, RLPDecodeError> {
        let (is_list, payload, _) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::UnexpectedString);
        }
        let (first_is_list, _, _) = decode_rlp_item(payload)?;
        Ok(first_is_list)
    }
}

impl RLPEncode for WrappedFrameTransaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let encoder = Encoder::new(buf);
        encoder
            .encode_field(&self.tx)
            .encode_optional_field(&self.wrapper_version)
            .encode_field(&self.blobs_bundle.blobs)
            .encode_field(&self.blobs_bundle.commitments)
            .encode_field(&self.blobs_bundle.proofs)
            .finish();
    }
}

impl RLPDecode for WrappedFrameTransaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(WrappedFrameTransaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (tx, decoder) = decoder.decode_field("tx")?;
        let (wrapper_version, decoder) = decoder.decode_optional_field();
        let (blobs, decoder) = decoder.decode_field("blobs")?;
        let (commitments, decoder) = decoder.decode_field("commitments")?;
        let (proofs, decoder) = decoder.decode_field("proofs")?;
        let wrapped = WrappedFrameTransaction {
            tx,
            wrapper_version,
            blobs_bundle: BlobsBundle {
                blobs,
                commitments,
                proofs,
                version: wrapper_version.unwrap_or_default(),
            },
        };
        Ok((wrapped, decoder.finish()?))
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct LegacyTransaction {
    pub nonce: u64,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub gas_price: U256,
    pub gas: u64,
    /// The recipient of the transaction.
    /// Create transactions contain a [`null`](RLP_NULL) value in this field.
    pub to: TxKind,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub v: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub r: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub s: U256,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub verified_digest: VerifiedTxDigest,
}

impl PartialEq for LegacyTransaction {
    fn eq(&self, other: &Self) -> bool {
        self.nonce == other.nonce
            && self.gas_price == other.gas_price
            && self.gas == other.gas
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.v == other.v
            && self.r == other.r
            && self.s == other.s
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct EIP2930Transaction {
    pub chain_id: u64,
    pub nonce: u64,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub gas_price: U256,
    pub gas_limit: u64,
    pub to: TxKind,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::AccessListItemWrapper>)]
    pub access_list: AccessList,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_y_parity: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_r: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_s: U256,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
    #[rkyv(with=rkyv::with::Skip)]
    pub verified_digest: VerifiedTxDigest,
}

impl PartialEq for EIP2930Transaction {
    fn eq(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id
            && self.nonce == other.nonce
            && self.gas_price == other.gas_price
            && self.gas_limit == other.gas_limit
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.access_list == other.access_list
            && self.signature_y_parity == other.signature_y_parity
            && self.signature_r == other.signature_r
            && self.signature_s == other.signature_s
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct EIP1559Transaction {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u64,
    pub max_fee_per_gas: u64,
    pub gas_limit: u64,
    pub to: TxKind,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::AccessListItemWrapper>)]
    pub access_list: AccessList,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_y_parity: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_r: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_s: U256,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
    #[rkyv(with=rkyv::with::Skip)]
    pub verified_digest: VerifiedTxDigest,
}

impl PartialEq for EIP1559Transaction {
    fn eq(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id
            && self.nonce == other.nonce
            && self.max_priority_fee_per_gas == other.max_priority_fee_per_gas
            && self.max_fee_per_gas == other.max_fee_per_gas
            && self.gas_limit == other.gas_limit
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.access_list == other.access_list
            && self.signature_y_parity == other.signature_y_parity
            && self.signature_r == other.signature_r
            && self.signature_s == other.signature_s
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct EIP4844Transaction {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u64,
    pub max_fee_per_gas: u64,
    pub gas: u64,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub to: Address,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::AccessListItemWrapper>)]
    pub access_list: AccessList,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub max_fee_per_blob_gas: U256,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::H256Wrapper>)]
    pub blob_versioned_hashes: Vec<H256>,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_y_parity: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_r: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_s: U256,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
    #[rkyv(with=rkyv::with::Skip)]
    pub verified_digest: VerifiedTxDigest,
}

impl PartialEq for EIP4844Transaction {
    fn eq(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id
            && self.nonce == other.nonce
            && self.max_priority_fee_per_gas == other.max_priority_fee_per_gas
            && self.max_fee_per_gas == other.max_fee_per_gas
            && self.gas == other.gas
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.access_list == other.access_list
            && self.max_fee_per_blob_gas == other.max_fee_per_blob_gas
            && self.blob_versioned_hashes == other.blob_versioned_hashes
            && self.signature_y_parity == other.signature_y_parity
            && self.signature_r == other.signature_r
            && self.signature_s == other.signature_s
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct EIP7702Transaction {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u64,
    pub max_fee_per_gas: u64,
    pub gas_limit: u64,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub to: Address,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::AccessListItemWrapper>)]
    pub access_list: AccessList,
    pub authorization_list: AuthorizationList,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_y_parity: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_r: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_s: U256,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
    #[rkyv(with=rkyv::with::Skip)]
    pub verified_digest: VerifiedTxDigest,
}

impl PartialEq for EIP7702Transaction {
    fn eq(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id
            && self.nonce == other.nonce
            && self.max_priority_fee_per_gas == other.max_priority_fee_per_gas
            && self.max_fee_per_gas == other.max_fee_per_gas
            && self.gas_limit == other.gas_limit
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.access_list == other.access_list
            && self.authorization_list == other.authorization_list
            && self.signature_y_parity == other.signature_y_parity
            && self.signature_r == other.signature_r
            && self.signature_s == other.signature_s
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct PrivilegedL2Transaction {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u64,
    pub max_fee_per_gas: u64,
    pub gas_limit: u64,
    pub to: TxKind,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::AccessListItemWrapper>)]
    pub access_list: AccessList,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub from: Address,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
}

impl PartialEq for PrivilegedL2Transaction {
    fn eq(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id
            && self.nonce == other.nonce
            && self.max_priority_fee_per_gas == other.max_priority_fee_per_gas
            && self.max_fee_per_gas == other.max_fee_per_gas
            && self.gas_limit == other.gas_limit
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.access_list == other.access_list
            && self.from == other.from
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TxType {
    #[default]
    Legacy = 0x00,
    EIP2930 = 0x01,
    EIP1559 = 0x02,
    EIP4844 = 0x03,
    EIP7702 = 0x04,
    Frame = 0x06,
    FeeToken = 0x7d,
    // We take the same approach as Optimism to define the privileged tx prefix
    // https://github.com/ethereum-optimism/specs/blob/c6903a3b2cad575653e1f5ef472debb573d83805/specs/protocol/deposits.md#the-deposited-transaction-type
    Privileged = 0x7e,
}

/// The EIP-2718 typed-transaction **envelope** types — the subset of [`TxType`] that
/// can be encoded as a `0x{type} || payload` envelope. Excludes [`TxType::Legacy`]:
/// a legacy transaction is a bare RLP list, never a typed envelope. Decoders that
/// dispatch on the leading type byte match this exhaustively, so there is no
/// impossible `Legacy` arm to handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeTxType {
    EIP2930,
    EIP1559,
    EIP4844,
    EIP7702,
    Frame,
    FeeToken,
    Privileged,
}

impl EnvelopeTxType {
    /// Resolve a typed-transaction **envelope** type byte (EIP-2718) to its type.
    ///
    /// Reuses [`TxType::from_u8`] for the byte mapping (single source of truth) and
    /// [`TxType::as_envelope`] to reject non-envelope types. **Rejects `0x00`**: per EIP-2718
    /// a legacy transaction is a bare RLP list, never a `0x00`-typed envelope, so
    /// `0x00 || rlp(..)` is non-canonical and must be rejected (matching go-ethereum) rather
    /// than silently decoded as legacy. Unassigned type bytes are rejected too.
    pub fn from_type_byte(byte: u8) -> Result<Self, RLPDecodeError> {
        TxType::from_u8(byte)
            .and_then(TxType::as_envelope)
            .ok_or_else(|| RLPDecodeError::Custom(format!("Invalid transaction type: {byte}")))
    }
}

impl From<TxType> for u8 {
    fn from(val: TxType) -> Self {
        match val {
            TxType::Legacy => 0x00,
            TxType::EIP2930 => 0x01,
            TxType::EIP1559 => 0x02,
            TxType::EIP4844 => 0x03,
            TxType::EIP7702 => 0x04,
            TxType::Frame => 0x06,
            TxType::FeeToken => 0x7d,
            TxType::Privileged => 0x7e,
        }
    }
}

impl Display for TxType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TxType::Legacy => write!(f, "Legacy"),
            TxType::EIP2930 => write!(f, "EIP2930"),
            TxType::EIP1559 => write!(f, "EIP1559"),
            TxType::EIP4844 => write!(f, "EIP4844"),
            TxType::EIP7702 => write!(f, "EIP7702"),
            TxType::Frame => write!(f, "Frame"),
            TxType::Privileged => write!(f, "Privileged"),
            TxType::FeeToken => write!(f, "FeeToken"),
        }
    }
}

impl Transaction {
    pub fn tx_type(&self) -> TxType {
        match self {
            Transaction::LegacyTransaction(_) => TxType::Legacy,
            Transaction::EIP2930Transaction(_) => TxType::EIP2930,
            Transaction::EIP1559Transaction(_) => TxType::EIP1559,
            Transaction::EIP4844Transaction(_) => TxType::EIP4844,
            Transaction::EIP7702Transaction(_) => TxType::EIP7702,
            Transaction::FeeTokenTransaction(_) => TxType::FeeToken,
            Transaction::PrivilegedL2Transaction(_) => TxType::Privileged,
            Transaction::FrameTransaction(_) => TxType::Frame,
        }
    }

    fn calc_effective_gas_price(&self, base_fee_per_gas: Option<u64>) -> Option<U256> {
        let base_fee = U256::from(base_fee_per_gas?);
        let max_fee = self.max_fee_per_gas()?;
        if max_fee < base_fee {
            // This is invalid, can't calculate
            return None;
        }

        let priority_fee_per_gas = min(self.max_priority_fee()?, max_fee.saturating_sub(base_fee));
        Some(priority_fee_per_gas + base_fee)
    }

    pub fn effective_gas_price(&self, base_fee_per_gas: Option<u64>) -> Option<U256> {
        match self.tx_type() {
            TxType::Legacy => Some(self.gas_price()),
            TxType::EIP2930 => Some(self.gas_price()),
            TxType::EIP1559 => self.calc_effective_gas_price(base_fee_per_gas),
            TxType::EIP4844 => self.calc_effective_gas_price(base_fee_per_gas),
            TxType::EIP7702 => self.calc_effective_gas_price(base_fee_per_gas),
            // An EIP-8141 frame transaction has no fee cap per gas: its price comes
            // from the `max_fee` budget, the blob base fee and the gas it uses (see
            // `FrameFeeBudget`).
            TxType::Frame => None,
            TxType::FeeToken => self.calc_effective_gas_price(base_fee_per_gas),
            TxType::Privileged => Some(self.gas_price()),
        }
    }

    pub fn cost_without_base_fee(&self) -> Option<U256> {
        // EIP-8141: `max_fee` bounds everything the payer can be charged, at any
        // base fees. A frame transaction moves no value at the top level.
        if let Transaction::FrameTransaction(tx) = self {
            return Some(tx.max_fee);
        }
        let price = match self.tx_type() {
            TxType::Legacy => self.gas_price(),
            TxType::EIP2930 => self.gas_price(),
            TxType::EIP1559 => self.max_fee_per_gas()?,
            TxType::EIP4844 => self.max_fee_per_gas()?,
            TxType::EIP7702 => self.max_fee_per_gas()?,
            TxType::Frame => return None, // returned above
            TxType::FeeToken => self.max_fee_per_gas()?,
            TxType::Privileged => self.gas_price(),
        };

        let base = U256::saturating_add(
            U256::saturating_mul(price, self.gas_limit().into()),
            self.value(),
        );

        // EIP-4844 blob txs pay an additional `blob_gas * max_fee_per_blob_gas`
        // upfront. Every peer client (geth, reth, nethermind, erigon, besu)
        // includes this in the balance-sufficiency check.
        if let Transaction::EIP4844Transaction(tx) = self {
            let blob_gas = U256::from(crate::constants::GAS_PER_BLOB)
                .saturating_mul(U256::from(tx.blob_versioned_hashes.len() as u64));
            let blob_cost = blob_gas.saturating_mul(tx.max_fee_per_blob_gas);
            return Some(base.saturating_add(blob_cost));
        }

        Some(base)
    }

    pub fn fee_token(&self) -> Option<Address> {
        if let Transaction::FeeTokenTransaction(tx) = self {
            Some(tx.fee_token)
        } else {
            None
        }
    }

    /// Returns a reference to the `cached_canonical` cell for the transaction types
    /// that have one, or `None` for legacy and for frame transactions, which cache no
    /// encoding.
    fn cached_canonical_cell(&self) -> Option<&OnceCell<Vec<u8>>> {
        match self {
            Transaction::LegacyTransaction(_) | Transaction::FrameTransaction(_) => None,
            Transaction::EIP2930Transaction(t) => Some(&t.cached_canonical),
            Transaction::EIP1559Transaction(t) => Some(&t.cached_canonical),
            Transaction::EIP4844Transaction(t) => Some(&t.cached_canonical),
            Transaction::EIP7702Transaction(t) => Some(&t.cached_canonical),
            Transaction::PrivilegedL2Transaction(t) => Some(&t.cached_canonical),
            Transaction::FeeTokenTransaction(t) => Some(&t.cached_canonical),
        }
    }
}

impl RLPEncode for Transaction {
    /// Transactions can be encoded in the following formats:
    /// A) Legacy transactions: rlp(LegacyTransaction)
    /// B) Non legacy transactions: rlp(Bytes) where Bytes represents the canonical encoding for the transaction as a bytes object.
    /// Checkout [Transaction::encode_canonical] for more information
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self {
            Transaction::LegacyTransaction(t) => t.encode(buf),
            _ => {
                // Encode directly from the transaction's immutable fields rather than the
                // caller-writable `cached_canonical` cell so `RLPEncode::encode` and
                // `RLPEncode::length` always agree bit-for-bit.
                // Non-legacy EIP-2718 canonical bytes always have length >= 2 (1-byte type
                // prefix + RLP list), so the single-byte < 0x80 shortcut never applies.
                let canonical_len = self.encode_canonical_len();
                debug_assert!(canonical_len >= 2);
                if canonical_len < 56 {
                    buf.put_u8(ethrex_rlp::constants::RLP_NULL + canonical_len as u8);
                } else {
                    let bytes = canonical_len.to_be_bytes();
                    let start = (canonical_len.leading_zeros() / 8) as usize;
                    let len_of_len = bytes.len() - start;
                    buf.put_u8(0xb7 + len_of_len as u8);
                    buf.put_slice(&bytes[start..]);
                }
                self.encode_canonical(buf);
            }
        }
    }

    fn length(&self) -> usize {
        match self {
            Transaction::LegacyTransaction(t) => t.length(),
            _ => {
                // Always compute canonical length from the immutable transaction fields rather
                // than the caller-writable `cached_canonical` cell so `RLPEncode::length` is a
                // pure function of the transaction's fields.
                let canonical_len = self.encode_canonical_len();
                // Non-legacy EIP-2718 canonical bytes always have length >= 2 (1-byte type prefix
                // + RLP list), so `bytes_length` never takes the single-byte <= 0x7f shortcut.
                ethrex_rlp::encode::bytes_length(canonical_len, 0x80)
            }
        }
    }
}

impl RLPDecode for Transaction {
    /// Transactions can be encoded in the following formats:
    /// A) Legacy transactions: rlp(LegacyTransaction)
    /// B) Non legacy transactions: rlp(Bytes) where Bytes represents the canonical encoding for the transaction as a bytes object.
    /// Checkout [Transaction::decode_canonical] for more information
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (is_list, payload, remainder) = decode_rlp_item(rlp)?;
        if !is_list {
            let tx_type = *payload.first().ok_or(RLPDecodeError::InvalidLength)?;
            let tx_encoding = payload.get(1..).ok_or(RLPDecodeError::InvalidLength)?;
            // `from_type_byte` is the single gate for valid envelope types: it rejects 0x00
            // (a legacy tx is a bare RLP list, handled below, not a typed envelope) and any
            // unassigned type byte.
            let tx = match EnvelopeTxType::from_type_byte(tx_type)? {
                EnvelopeTxType::EIP2930 => {
                    Transaction::EIP2930Transaction(EIP2930Transaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::EIP1559 => {
                    Transaction::EIP1559Transaction(EIP1559Transaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::EIP4844 => {
                    Transaction::EIP4844Transaction(EIP4844Transaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::EIP7702 => {
                    Transaction::EIP7702Transaction(EIP7702Transaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::Frame => {
                    Transaction::FrameTransaction(FrameTransaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::FeeToken => {
                    Transaction::FeeTokenTransaction(FeeTokenTransaction::decode(tx_encoding)?)
                }
                EnvelopeTxType::Privileged => Transaction::PrivilegedL2Transaction(
                    PrivilegedL2Transaction::decode(tx_encoding)?,
                ),
            };
            Ok((tx, remainder))
        } else {
            // LegacyTransaction
            LegacyTransaction::decode_unfinished(rlp)
                .map(|(tx, rem)| (Transaction::LegacyTransaction(tx), rem))
        }
    }
}

/// The transaction's kind: call or create.
#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
pub enum TxKind {
    Call(#[rkyv(with=crate::rkyv_utils::H160Wrapper)] Address),
    #[default]
    Create,
}

impl RLPEncode for TxKind {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self {
            Self::Call(address) => address.encode(buf),
            Self::Create => buf.put_u8(RLP_NULL),
        }
    }
}

impl RLPDecode for TxKind {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let first_byte = rlp.first().ok_or(RLPDecodeError::InvalidLength)?;
        if *first_byte == RLP_NULL {
            return Ok((Self::Create, &rlp[1..]));
        }
        Address::decode_unfinished(rlp).map(|(t, rest)| (Self::Call(t), rest))
    }
}

impl RLPEncode for LegacyTransaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.nonce)
            .encode_field(&self.gas_price)
            .encode_field(&self.gas)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.v)
            .encode_field(&self.r)
            .encode_field(&self.s)
            .finish();
    }
}

impl RLPEncode for EIP2930Transaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.gas_price)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.signature_y_parity)
            .encode_field(&self.signature_r)
            .encode_field(&self.signature_s)
            .finish()
    }
}

impl RLPEncode for EIP1559Transaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.signature_y_parity)
            .encode_field(&self.signature_r)
            .encode_field(&self.signature_s)
            .finish()
    }
}

impl RLPEncode for EIP4844Transaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.max_fee_per_blob_gas)
            .encode_field(&self.blob_versioned_hashes)
            .encode_field(&self.signature_y_parity)
            .encode_field(&self.signature_r)
            .encode_field(&self.signature_s)
            .finish()
    }
}

impl RLPEncode for EIP7702Transaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.authorization_list)
            .encode_field(&self.signature_y_parity)
            .encode_field(&self.signature_r)
            .encode_field(&self.signature_s)
            .finish()
    }
}

impl RLPEncode for PrivilegedL2Transaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.from)
            .finish()
    }
}

impl RLPEncode for FeeTokenTransaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.fee_token)
            .encode_field(&self.signature_y_parity)
            .encode_field(&self.signature_r)
            .encode_field(&self.signature_s)
            .finish()
    }
}

impl PayloadRLPEncode for Transaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        match self {
            Transaction::LegacyTransaction(tx) => tx.encode_payload(buf),
            Transaction::EIP1559Transaction(tx) => tx.encode_payload(buf),
            Transaction::EIP2930Transaction(tx) => tx.encode_payload(buf),
            Transaction::EIP4844Transaction(tx) => tx.encode_payload(buf),
            Transaction::EIP7702Transaction(tx) => tx.encode_payload(buf),
            Transaction::PrivilegedL2Transaction(tx) => tx.encode_payload(buf),
            Transaction::FeeTokenTransaction(tx) => tx.encode_payload(buf),
            Transaction::FrameTransaction(tx) => tx.encode_payload(buf),
        }
    }
}

impl PayloadRLPEncode for LegacyTransaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.nonce)
            .encode_field(&self.gas_price)
            .encode_field(&self.gas)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .finish();
    }
}

impl PayloadRLPEncode for EIP1559Transaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .finish();
    }
}

impl PayloadRLPEncode for EIP2930Transaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.gas_price)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .finish();
    }
}

impl PayloadRLPEncode for EIP4844Transaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.max_fee_per_blob_gas)
            .encode_field(&self.blob_versioned_hashes)
            .finish();
    }
}

impl PayloadRLPEncode for EIP7702Transaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.authorization_list)
            .finish();
    }
}

impl PayloadRLPEncode for PrivilegedL2Transaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.from)
            .finish();
    }
}

impl PayloadRLPEncode for FeeTokenTransaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce)
            .encode_field(&self.max_priority_fee_per_gas)
            .encode_field(&self.max_fee_per_gas)
            .encode_field(&self.gas_limit)
            .encode_field(&self.to)
            .encode_field(&self.value)
            .encode_field(&self.data)
            .encode_field(&self.access_list)
            .encode_field(&self.fee_token)
            .finish();
    }
}

/// Decode a transaction `nonce` field.
///
/// EEST encodes an over-`u64` nonce (a value >= 2**64, i.e. more than 8
/// significant bytes) to exercise `TransactionException.NONCE_IS_MAX`. ethrex
/// represents the nonce as a `u64`, so a plain RLP decode fails with a generic
/// field-decode error that the EEST/Hive exception mapper classifies as
/// `RLP_STRUCTURES_ENCODING` instead of `NONCE_IS_MAX`. Detect the over-`u64`
/// case and surface a "Nonce is max" message so it maps to `NONCE_IS_MAX` in
/// both the upstream Python `ethrex.py` mapper and the local Rust mapper.
fn decode_nonce_field(decoder: Decoder) -> Result<(u64, Decoder), RLPDecodeError> {
    // Wrap every decode failure exactly as `Decoder::decode_field` would, so
    // non-overflow errors keep their original wording (and mapper classification);
    // only the intentional over-u64 case below diverges.
    let wrap =
        |err| RLPDecodeError::Custom(format!("Error decoding field 'nonce' of type u64: {err}"));
    let (item, rest) = decoder.get_encoded_item_ref().map_err(wrap)?;
    // A *canonical* over-u64 nonce (>= 2**64) has more than 8 significant bytes and,
    // being canonical, no leading zero byte. EEST uses it for
    // TransactionException.NONCE_IS_MAX; surface a nonce-domain rejection rather than
    // a generic RLP field-decode error so the exception mapper maps it to NONCE_IS_MAX
    // in both the upstream Python and local Rust mappers.
    //
    // A non-canonical >8-byte encoding (leading-zero padding) is a malformed RLP
    // integer, not an over-u64 value, so it must NOT be reported as NONCE_IS_MAX. Leave
    // it to fall through to `u64::decode_unfinished` below, which rejects it as an
    // ordinary field-decode error (mapped to RLP_STRUCTURES_ENCODING) — matching strict
    // mappers like Hive.
    if let Ok((content, _)) = decode_bytes(item)
        && content.len() > 8
        && content.first() != Some(&0)
    {
        return Err(RLPDecodeError::Custom("Nonce is max".into()));
    }
    let (nonce, _) = u64::decode_unfinished(item).map_err(wrap)?;
    Ok((nonce, rest))
}

impl RLPDecode for LegacyTransaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(LegacyTransaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (gas_price, decoder) = decoder.decode_field("gas_price")?;
        let (gas, decoder) = decoder.decode_field("gas")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (v, decoder) = decoder.decode_field("v")?;
        let (r, decoder) = decoder.decode_field("r")?;
        let (s, decoder) = decoder.decode_field("s")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();

        let tx = LegacyTransaction {
            nonce,
            gas_price,
            gas,
            to,
            value,
            data,
            v,
            r,
            s,
            inner_hash,
            sender_cache,
            verified_digest: VerifiedTxDigest::default(),
        };
        Ok((tx, decoder.finish()?))
    }
}

impl RLPDecode for EIP2930Transaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(EIP2930Transaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (gas_price, decoder) = decoder.decode_field("gas_price")?;
        let (gas_limit, decoder) = decoder.decode_field("gas_limit")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (access_list, decoder) = decoder.decode_field("access_list")?;
        let (signature_y_parity, decoder) = decoder.decode_field("signature_y_parity")?;
        let (signature_r, decoder) = decoder.decode_field("signature_r")?;
        let (signature_s, decoder) = decoder.decode_field("signature_s")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();
        let cached_canonical = OnceCell::new();

        let tx = EIP2930Transaction {
            chain_id,
            nonce,
            gas_price,
            gas_limit,
            to,
            value,
            data,
            access_list,
            signature_y_parity,
            signature_r,
            signature_s,
            inner_hash,
            sender_cache,
            cached_canonical,
            verified_digest: VerifiedTxDigest::default(),
        };
        Ok((tx, decoder.finish()?))
    }
}

impl RLPDecode for EIP1559Transaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(EIP1559Transaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (max_priority_fee_per_gas, decoder) =
            decoder.decode_field("max_priority_fee_per_gas")?;
        let (max_fee_per_gas, decoder) = decoder.decode_field("max_fee_per_gas")?;
        let (gas_limit, decoder) = decoder.decode_field("gas_limit")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (access_list, decoder) = decoder.decode_field("access_list")?;
        let (signature_y_parity, decoder) = decoder.decode_field("signature_y_parity")?;
        let (signature_r, decoder) = decoder.decode_field("signature_r")?;
        let (signature_s, decoder) = decoder.decode_field("signature_s")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();
        let cached_canonical = OnceCell::new();

        let tx = EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas_limit,
            to,
            value,
            data,
            access_list,
            signature_y_parity,
            signature_r,
            signature_s,
            inner_hash,
            sender_cache,
            cached_canonical,
            verified_digest: VerifiedTxDigest::default(),
        };
        Ok((tx, decoder.finish()?))
    }
}

impl RLPDecode for EIP4844Transaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(EIP4844Transaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (max_priority_fee_per_gas, decoder) =
            decoder.decode_field("max_priority_fee_per_gas")?;
        let (max_fee_per_gas, decoder) = decoder.decode_field("max_fee_per_gas")?;
        let (gas, decoder) = decoder.decode_field("gas")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (access_list, decoder) = decoder.decode_field("access_list")?;
        let (max_fee_per_blob_gas, decoder) = decoder.decode_field("max_fee_per_blob_gas")?;
        let (blob_versioned_hashes, decoder) = decoder.decode_field("blob_versioned_hashes")?;
        let (signature_y_parity, decoder) = decoder.decode_field("signature_y_parity")?;
        let (signature_r, decoder) = decoder.decode_field("signature_r")?;
        let (signature_s, decoder) = decoder.decode_field("signature_s")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();
        let cached_canonical = OnceCell::new();

        let tx = EIP4844Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas,
            to,
            value,
            data,
            access_list,
            max_fee_per_blob_gas,
            blob_versioned_hashes,
            signature_y_parity,
            signature_r,
            signature_s,
            inner_hash,
            sender_cache,
            cached_canonical,
            verified_digest: VerifiedTxDigest::default(),
        };
        Ok((tx, decoder.finish()?))
    }
}

impl RLPDecode for EIP7702Transaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(EIP7702Transaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (max_priority_fee_per_gas, decoder) =
            decoder.decode_field("max_priority_fee_per_gas")?;
        let (max_fee_per_gas, decoder) = decoder.decode_field("max_fee_per_gas")?;
        let (gas_limit, decoder) = decoder.decode_field("gas_limit")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (access_list, decoder) = decoder.decode_field("access_list")?;
        let (authorization_list, decoder) = decoder.decode_field("authorization_list")?;
        let (signature_y_parity, decoder) = decoder.decode_field("signature_y_parity")?;
        let (signature_r, decoder) = decoder.decode_field("signature_r")?;
        let (signature_s, decoder) = decoder.decode_field("signature_s")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();
        let cached_canonical = OnceCell::new();

        let tx = EIP7702Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas_limit,
            to,
            value,
            data,
            access_list,
            authorization_list,
            signature_y_parity,
            signature_r,
            signature_s,
            inner_hash,
            sender_cache,
            cached_canonical,
            verified_digest: VerifiedTxDigest::default(),
        };
        Ok((tx, decoder.finish()?))
    }
}

impl RLPDecode for PrivilegedL2Transaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(PrivilegedL2Transaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (max_priority_fee_per_gas, decoder) =
            decoder.decode_field("max_priority_fee_per_gas")?;
        let (max_fee_per_gas, decoder) = decoder.decode_field("max_fee_per_gas")?;
        let (gas_limit, decoder) = decoder.decode_field::<u64>("gas_limit")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (access_list, decoder) = decoder.decode_field("access_list")?;
        let (from, decoder) = decoder.decode_field("from")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();
        let cached_canonical = OnceCell::new();

        let tx = PrivilegedL2Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas_limit,
            to,
            value,
            data,
            access_list,
            from,
            inner_hash,
            sender_cache,
            cached_canonical,
        };
        Ok((tx, decoder.finish()?))
    }
}

impl RLPDecode for FeeTokenTransaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(FeeTokenTransaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        let (nonce, decoder) = decode_nonce_field(decoder)?;
        let (max_priority_fee_per_gas, decoder) =
            decoder.decode_field("max_priority_fee_per_gas")?;
        let (max_fee_per_gas, decoder) = decoder.decode_field("max_fee_per_gas")?;
        let (gas_limit, decoder) = decoder.decode_field("gas_limit")?;
        let (to, decoder) = decoder.decode_field("to")?;
        let (value, decoder) = decoder.decode_field("value")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let (access_list, decoder) = decoder.decode_field("access_list")?;
        let (fee_token, decoder) = decoder.decode_field("fee_token")?;
        let (signature_y_parity, decoder) = decoder.decode_field("signature_y_parity")?;
        let (signature_r, decoder) = decoder.decode_field("signature_r")?;
        let (signature_s, decoder) = decoder.decode_field("signature_s")?;
        let inner_hash = OnceCell::new();
        let sender_cache = OnceCell::new();
        let cached_canonical = OnceCell::new();

        let tx = FeeTokenTransaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas_limit,
            to,
            value,
            data,
            access_list,
            fee_token,
            signature_y_parity,
            signature_r,
            signature_s,
            inner_hash,
            sender_cache,
            cached_canonical,
            verified_digest: VerifiedTxDigest::default(),
        };
        Ok((tx, decoder.finish()?))
    }
}

/// The bytes a transaction's signature covers, paired with the 65-byte
/// `r || s || v` signature itself. See [`Transaction::signing_payload`].
pub type SigningPayload = (Vec<u8>, [u8; 65]);

fn signature_parity(value: U256) -> Result<u8, CryptoError> {
    if value.is_zero() {
        Ok(0)
    } else if value == U256::one() {
        Ok(1)
    } else {
        Err(CryptoError::InvalidSignature)
    }
}

impl Transaction {
    /// Whether `crypto` is allowed to read/write the provider-agnostic per-transaction
    /// `inner_hash` and `sender_cache` cells: always allowed for `is_native_crypto()` (host and
    /// zkVM), and on non-zkVM host builds also allowed when `uses_global_recovery_cache()` is
    /// true. Gating the host-only opt-in out on `zkvm` prevents a host-equivalent provider with
    /// different guest behavior from inheriting or populating native guest cells.
    #[inline]
    pub fn crypto_allows_tx_cache(crypto: &dyn Crypto) -> bool {
        crypto.is_native_crypto()
            || (cfg!(not(target_os = "zkvm")) && crypto.uses_global_recovery_cache())
    }

    pub fn sender(&self, crypto: &dyn Crypto) -> Result<Address, CryptoError> {
        // Frame and privileged L2 transactions carry an explicit sender (no ECDSA recovery);
        // bypass `sender_cache` and `GLOBAL_SIGNER_CACHE` completely so privileged transactions
        // with missing/zero privileged hashes can never alias in the signer cache.
        match self {
            Transaction::FrameTransaction(tx) => return Ok(tx.sender),
            Transaction::PrivilegedL2Transaction(tx) => return Ok(tx.from),
            _ => {}
        }
        // Providers that opt out of native/host caching bypass both `sender_cache` and
        // `GLOBAL_SIGNER_CACHE` on every target (host and zkVM).
        if !Self::crypto_allows_tx_cache(crypto) {
            return self.compute_sender(crypto);
        }
        let sender_cache = match self {
            Transaction::LegacyTransaction(tx) => &tx.sender_cache,
            Transaction::EIP2930Transaction(tx) => &tx.sender_cache,
            Transaction::EIP1559Transaction(tx) => &tx.sender_cache,
            Transaction::EIP4844Transaction(tx) => &tx.sender_cache,
            Transaction::EIP7702Transaction(tx) => &tx.sender_cache,
            Transaction::FeeTokenTransaction(tx) => &tx.sender_cache,
            Transaction::PrivilegedL2Transaction(_) | Transaction::FrameTransaction(_) => {
                unreachable!()
            }
        };
        // On zkVM, the global LRU is compiled out and only the per-tx `sender_cache` is used.
        #[cfg(target_os = "zkvm")]
        {
            return sender_cache
                .get_or_try_init(|| self.compute_sender(crypto))
                .copied();
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            if let Some(&addr) = sender_cache.get() {
                return Ok(addr);
            }
            // Compute outside `OnceCell::get_or_try_init` so a preempted background warmer or
            // early-recovery worker can never block Core 0 on a futex across secp256k1 recovery.
            if !crypto.uses_global_recovery_cache() {
                let sender = self.compute_sender(crypto)?;
                let _ = sender_cache.set(sender);
                return Ok(sender);
            }
            // Reuse the crate-sealed verified decoded digest when all canonical fields
            // still match its snapshot (O(1) on payload misses), falling back to fresh
            // canonical encoding + hashing if unseeded or mutated — never trusting
            // caller-writable `inner_hash` or `cached_canonical` cells.
            let tx_hash = self.verified_hash(crypto);
            let shard = signer_cache_shard(&tx_hash);
            // Fast path: check process-level sharded signer cache
            let cached = shard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&tx_hash);
            let sender = if let Some(addr) = cached {
                addr
            } else {
                // Slow path: actual secp256k1 recovery
                let sender = self.compute_sender(crypto)?;
                // Store in global cache probationary tier for future lookups
                shard
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert_probationary(tx_hash, sender);
                sender
            };
            let _ = sender_cache.set(sender);
            Ok(sender)
        }
    }

    /// The bytes that were signed, plus the 65-byte `r || s || v` signature.
    ///
    /// `Ok(None)` for transactions that carry an explicit sender and no signature
    /// (privileged L2 and frame), for which there is nothing to recover.
    ///
    /// Exposed so callers needing the *public key* rather than the address can
    /// reuse this logic: the per-variant EIP-155 and typed-transaction handling
    /// below is subtle and must exist in exactly one place.
    pub fn signing_payload(&self) -> Result<Option<SigningPayload>, CryptoError> {
        let (buf, sig) = match self {
            Transaction::LegacyTransaction(tx) => {
                // EIP-155: valid legacy `v` is 27/28 (pre-155) or
                // {35,36} + chain_id * 2. Any other value is a malformed
                // signature and must be rejected rather than coerced into a
                // parity bit (which would recover a bogus sender). `v` is taken
                // at its full width: a chain id near 2^64 still fits in 64 bits,
                // but its `v` does not.
                let chain_id = derive_legacy_chain_id(tx.v);
                let signature_y_parity = match chain_id {
                    // The chain id is derived from this `v` as (v - 35) / 2, so `v` is
                    // 35 + chain_id * 2 + parity, which is odd exactly when the parity is 0.
                    Some(_) => !tx.v.bit(0),
                    None if tx.v == U256::from(27) => false,
                    None if tx.v == U256::from(28) => true,
                    None => return Err(CryptoError::InvalidSignature),
                };
                let mut buf = vec![];
                match chain_id {
                    None => Encoder::new(&mut buf)
                        .encode_field(&tx.nonce)
                        .encode_field(&tx.gas_price)
                        .encode_field(&tx.gas)
                        .encode_field(&tx.to)
                        .encode_field(&tx.value)
                        .encode_field(&tx.data)
                        .finish(),
                    Some(chain_id) => Encoder::new(&mut buf)
                        .encode_field(&tx.nonce)
                        .encode_field(&tx.gas_price)
                        .encode_field(&tx.gas)
                        .encode_field(&tx.to)
                        .encode_field(&tx.value)
                        .encode_field(&tx.data)
                        .encode_field(&chain_id)
                        .encode_field(&0u8)
                        .encode_field(&0u8)
                        .finish(),
                }
                let mut sig = [0u8; 65];
                sig[..32].copy_from_slice(&tx.r.to_big_endian());
                sig[32..64].copy_from_slice(&tx.s.to_big_endian());
                sig[64] = signature_y_parity as u8;
                (buf, sig)
            }
            Transaction::EIP2930Transaction(tx) => {
                let mut buf = vec![self.tx_type() as u8];
                Encoder::new(&mut buf)
                    .encode_field(&tx.chain_id)
                    .encode_field(&tx.nonce)
                    .encode_field(&tx.gas_price)
                    .encode_field(&tx.gas_limit)
                    .encode_field(&tx.to)
                    .encode_field(&tx.value)
                    .encode_field(&tx.data)
                    .encode_field(&tx.access_list)
                    .finish();
                let mut sig = [0u8; 65];
                sig[..32].copy_from_slice(&tx.signature_r.to_big_endian());
                sig[32..64].copy_from_slice(&tx.signature_s.to_big_endian());
                sig[64] = signature_parity(tx.signature_y_parity)?;
                (buf, sig)
            }
            Transaction::EIP1559Transaction(tx) => {
                let mut buf = vec![self.tx_type() as u8];
                Encoder::new(&mut buf)
                    .encode_field(&tx.chain_id)
                    .encode_field(&tx.nonce)
                    .encode_field(&tx.max_priority_fee_per_gas)
                    .encode_field(&tx.max_fee_per_gas)
                    .encode_field(&tx.gas_limit)
                    .encode_field(&tx.to)
                    .encode_field(&tx.value)
                    .encode_field(&tx.data)
                    .encode_field(&tx.access_list)
                    .finish();
                let mut sig = [0u8; 65];
                sig[..32].copy_from_slice(&tx.signature_r.to_big_endian());
                sig[32..64].copy_from_slice(&tx.signature_s.to_big_endian());
                sig[64] = signature_parity(tx.signature_y_parity)?;
                (buf, sig)
            }
            Transaction::EIP4844Transaction(tx) => {
                let mut buf = vec![self.tx_type() as u8];
                Encoder::new(&mut buf)
                    .encode_field(&tx.chain_id)
                    .encode_field(&tx.nonce)
                    .encode_field(&tx.max_priority_fee_per_gas)
                    .encode_field(&tx.max_fee_per_gas)
                    .encode_field(&tx.gas)
                    .encode_field(&tx.to)
                    .encode_field(&tx.value)
                    .encode_field(&tx.data)
                    .encode_field(&tx.access_list)
                    .encode_field(&tx.max_fee_per_blob_gas)
                    .encode_field(&tx.blob_versioned_hashes)
                    .finish();
                let mut sig = [0u8; 65];
                sig[..32].copy_from_slice(&tx.signature_r.to_big_endian());
                sig[32..64].copy_from_slice(&tx.signature_s.to_big_endian());
                sig[64] = signature_parity(tx.signature_y_parity)?;
                (buf, sig)
            }
            Transaction::EIP7702Transaction(tx) => {
                let mut buf = vec![self.tx_type() as u8];
                Encoder::new(&mut buf)
                    .encode_field(&tx.chain_id)
                    .encode_field(&tx.nonce)
                    .encode_field(&tx.max_priority_fee_per_gas)
                    .encode_field(&tx.max_fee_per_gas)
                    .encode_field(&tx.gas_limit)
                    .encode_field(&tx.to)
                    .encode_field(&tx.value)
                    .encode_field(&tx.data)
                    .encode_field(&tx.access_list)
                    .encode_field(&tx.authorization_list)
                    .finish();
                let mut sig = [0u8; 65];
                sig[..32].copy_from_slice(&tx.signature_r.to_big_endian());
                sig[32..64].copy_from_slice(&tx.signature_s.to_big_endian());
                sig[64] = signature_parity(tx.signature_y_parity)?;
                (buf, sig)
            }
            // Explicit sender, no signature: nothing to recover from.
            Transaction::PrivilegedL2Transaction(_) | Transaction::FrameTransaction(_) => {
                return Ok(None);
            }
            Transaction::FeeTokenTransaction(tx) => {
                let mut buf = vec![self.tx_type() as u8];
                Encoder::new(&mut buf)
                    .encode_field(&tx.chain_id)
                    .encode_field(&tx.nonce)
                    .encode_field(&tx.max_priority_fee_per_gas)
                    .encode_field(&tx.max_fee_per_gas)
                    .encode_field(&tx.gas_limit)
                    .encode_field(&tx.to)
                    .encode_field(&tx.value)
                    .encode_field(&tx.data)
                    .encode_field(&tx.access_list)
                    .encode_field(&tx.fee_token)
                    .finish();
                let mut sig = [0u8; 65];
                sig[..32].copy_from_slice(&tx.signature_r.to_big_endian());
                sig[32..64].copy_from_slice(&tx.signature_s.to_big_endian());
                sig[64] = signature_parity(tx.signature_y_parity)?;
                (buf, sig)
            }
        };
        Ok(Some((buf, sig)))
    }

    fn compute_sender(&self, crypto: &dyn Crypto) -> Result<Address, CryptoError> {
        match self {
            Transaction::PrivilegedL2Transaction(tx) => return Ok(tx.from),
            Transaction::FrameTransaction(tx) => return Ok(tx.sender),
            _ => {}
        }
        let Some((buf, sig)) = self.signing_payload()? else {
            // Unreachable: the two signature-less variants are handled above.
            return Err(CryptoError::InvalidSignature);
        };
        let msg = crypto.keccak256(&buf);
        crypto.recover_signer(&sig, &msg)
    }

    pub fn gas_limit(&self) -> u64 {
        match self {
            Transaction::LegacyTransaction(tx) => tx.gas,
            Transaction::EIP2930Transaction(tx) => tx.gas_limit,
            Transaction::EIP1559Transaction(tx) => tx.gas_limit,
            Transaction::EIP7702Transaction(tx) => tx.gas_limit,
            Transaction::EIP4844Transaction(tx) => tx.gas,
            Transaction::PrivilegedL2Transaction(tx) => tx.gas_limit,
            Transaction::FeeTokenTransaction(tx) => tx.gas_limit,
            Transaction::FrameTransaction(tx) => tx.max_gas(),
        }
    }

    //TODO: It's not very correct to return gas price for legacy and eip-2930 txs but return the max fee per gas for the others, make necessary changes for it to be technically correct.
    pub fn gas_price(&self) -> U256 {
        match self {
            Transaction::LegacyTransaction(tx) => tx.gas_price,
            Transaction::EIP2930Transaction(tx) => tx.gas_price,
            Transaction::EIP1559Transaction(tx) => U256::from(tx.max_fee_per_gas),
            Transaction::EIP7702Transaction(tx) => U256::from(tx.max_fee_per_gas),
            Transaction::EIP4844Transaction(tx) => U256::from(tx.max_fee_per_gas),
            Transaction::PrivilegedL2Transaction(tx) => U256::from(tx.max_fee_per_gas),
            Transaction::FeeTokenTransaction(tx) => U256::from(tx.max_fee_per_gas),
            Transaction::FrameTransaction(tx) => tx.max_fee_per_gas_share(),
        }
    }

    pub fn to(&self) -> TxKind {
        match self {
            Transaction::LegacyTransaction(tx) => tx.to.clone(),
            Transaction::EIP2930Transaction(tx) => tx.to.clone(),
            Transaction::EIP1559Transaction(tx) => tx.to.clone(),
            Transaction::EIP4844Transaction(tx) => TxKind::Call(tx.to),
            Transaction::EIP7702Transaction(tx) => TxKind::Call(tx.to),
            Transaction::PrivilegedL2Transaction(tx) => tx.to.clone(),
            Transaction::FeeTokenTransaction(tx) => tx.to.clone(),
            Transaction::FrameTransaction(tx) => TxKind::Call(tx.sender),
        }
    }

    pub fn value(&self) -> U256 {
        match self {
            Transaction::LegacyTransaction(tx) => tx.value,
            Transaction::EIP2930Transaction(tx) => tx.value,
            Transaction::EIP1559Transaction(tx) => tx.value,
            Transaction::EIP4844Transaction(tx) => tx.value,
            Transaction::EIP7702Transaction(tx) => tx.value,
            Transaction::PrivilegedL2Transaction(tx) => tx.value,
            Transaction::FeeTokenTransaction(tx) => tx.value,
            Transaction::FrameTransaction(_) => U256::zero(),
        }
    }

    /// Widened to `U256` for the same reason as [`Self::max_fee_per_gas`].
    pub fn max_priority_fee(&self) -> Option<U256> {
        match self {
            Transaction::LegacyTransaction(_tx) => None,
            Transaction::EIP2930Transaction(_tx) => None,
            Transaction::EIP1559Transaction(tx) => Some(U256::from(tx.max_priority_fee_per_gas)),
            Transaction::EIP4844Transaction(tx) => Some(U256::from(tx.max_priority_fee_per_gas)),
            Transaction::EIP7702Transaction(tx) => Some(U256::from(tx.max_priority_fee_per_gas)),
            Transaction::PrivilegedL2Transaction(tx) => {
                Some(U256::from(tx.max_priority_fee_per_gas))
            }
            Transaction::FeeTokenTransaction(tx) => Some(U256::from(tx.max_priority_fee_per_gas)),
            Transaction::FrameTransaction(tx) => Some(tx.max_priority_fee_per_gas),
        }
    }

    /// The chain id the transaction is bound to, or `None` for a legacy transaction
    /// without EIP-155 replay protection. It is 256 bits wide because an EIP-8141
    /// frame transaction's `chain_id` is a `uint256`; every other type's fits in 64
    /// bits.
    pub fn chain_id(&self) -> Option<U256> {
        match self {
            Transaction::LegacyTransaction(tx) => derive_legacy_chain_id(tx.v).map(U256::from),
            Transaction::EIP2930Transaction(tx) => Some(U256::from(tx.chain_id)),
            Transaction::EIP1559Transaction(tx) => Some(U256::from(tx.chain_id)),
            Transaction::EIP4844Transaction(tx) => Some(U256::from(tx.chain_id)),
            Transaction::EIP7702Transaction(tx) => Some(U256::from(tx.chain_id)),
            Transaction::PrivilegedL2Transaction(tx) => Some(U256::from(tx.chain_id)),
            Transaction::FeeTokenTransaction(tx) => Some(U256::from(tx.chain_id)),
            Transaction::FrameTransaction(tx) => Some(tx.chain_id),
        }
    }

    pub fn access_list(&self) -> &AccessList {
        static EMPTY_ACCESS_LIST: AccessList = Vec::new();
        match self {
            Transaction::LegacyTransaction(_tx) => &EMPTY_ACCESS_LIST,
            Transaction::EIP2930Transaction(tx) => &tx.access_list,
            Transaction::EIP1559Transaction(tx) => &tx.access_list,
            Transaction::EIP4844Transaction(tx) => &tx.access_list,
            Transaction::EIP7702Transaction(tx) => &tx.access_list,
            Transaction::PrivilegedL2Transaction(tx) => &tx.access_list,
            Transaction::FeeTokenTransaction(tx) => &tx.access_list,
            Transaction::FrameTransaction(_) => &EMPTY_ACCESS_LIST,
        }
    }
    pub fn authorization_list(&self) -> Option<&AuthorizationList> {
        match self {
            Transaction::LegacyTransaction(_) => None,
            Transaction::EIP2930Transaction(_) => None,
            Transaction::EIP1559Transaction(_) => None,
            Transaction::EIP4844Transaction(_) => None,
            Transaction::EIP7702Transaction(tx) => Some(&tx.authorization_list),
            Transaction::PrivilegedL2Transaction(_) => None,
            Transaction::FeeTokenTransaction(_) => None,
            Transaction::FrameTransaction(_) => None,
        }
    }

    pub fn nonce(&self) -> u64 {
        match self {
            Transaction::LegacyTransaction(tx) => tx.nonce,
            Transaction::EIP2930Transaction(tx) => tx.nonce,
            Transaction::EIP1559Transaction(tx) => tx.nonce,
            Transaction::EIP4844Transaction(tx) => tx.nonce,
            Transaction::EIP7702Transaction(tx) => tx.nonce,
            Transaction::PrivilegedL2Transaction(tx) => tx.nonce,
            Transaction::FeeTokenTransaction(tx) => tx.nonce,
            Transaction::FrameTransaction(tx) => tx.nonce,
        }
    }

    pub fn data(&self) -> &Bytes {
        match self {
            Transaction::LegacyTransaction(tx) => &tx.data,
            Transaction::EIP2930Transaction(tx) => &tx.data,
            Transaction::EIP1559Transaction(tx) => &tx.data,
            Transaction::EIP4844Transaction(tx) => &tx.data,
            Transaction::EIP7702Transaction(tx) => &tx.data,
            Transaction::PrivilegedL2Transaction(tx) => &tx.data,
            Transaction::FeeTokenTransaction(tx) => &tx.data,
            Transaction::FrameTransaction(_) => {
                static EMPTY_DATA: Bytes = Bytes::new();
                &EMPTY_DATA
            }
        }
    }

    pub fn blob_versioned_hashes(&self) -> Vec<H256> {
        match self {
            Transaction::LegacyTransaction(_) => Vec::new(),
            Transaction::EIP2930Transaction(_) => Vec::new(),
            Transaction::EIP1559Transaction(_) => Vec::new(),
            Transaction::EIP4844Transaction(tx) => tx.blob_versioned_hashes.clone(),
            Transaction::EIP7702Transaction(_) => Vec::new(),
            Transaction::PrivilegedL2Transaction(_) => Vec::new(),
            Transaction::FeeTokenTransaction(_) => Vec::new(),
            Transaction::FrameTransaction(tx) => tx.blob_versioned_hashes.clone(),
        }
    }

    pub fn max_fee_per_blob_gas(&self) -> Option<U256> {
        match self {
            Transaction::LegacyTransaction(_) => None,
            Transaction::EIP2930Transaction(_) => None,
            Transaction::EIP1559Transaction(_) => None,
            Transaction::EIP4844Transaction(tx) => Some(tx.max_fee_per_blob_gas),
            Transaction::EIP7702Transaction(_) => None,
            Transaction::PrivilegedL2Transaction(_) => None,
            Transaction::FeeTokenTransaction(_) => None,
            // EIP-8141 pays blob gas from the `max_fee` budget: there is no fee cap
            // per blob gas, even when the transaction carries blobs.
            Transaction::FrameTransaction(_) => None,
        }
    }

    /// Whether this transaction carries blob data, and therefore an expensive
    /// EIP-4844 sidecar. True for EIP-4844 transactions and for EIP-8141 frame
    /// transactions with a non-empty `blob_versioned_hashes`. Prefer this over
    /// matching on `EIP4844Transaction` alone when the question is "does this tx
    /// have a sidecar to re-propagate".
    pub fn is_blob_carrying(&self) -> bool {
        match self {
            Transaction::EIP4844Transaction(_) => true,
            Transaction::FrameTransaction(tx) => !tx.blob_versioned_hashes.is_empty(),
            _ => false,
        }
    }

    pub fn is_contract_creation(&self) -> bool {
        match &self {
            Transaction::LegacyTransaction(t) => matches!(t.to, TxKind::Create),
            Transaction::EIP2930Transaction(t) => matches!(t.to, TxKind::Create),
            Transaction::EIP1559Transaction(t) => matches!(t.to, TxKind::Create),
            Transaction::EIP4844Transaction(_) => false,
            Transaction::EIP7702Transaction(_) => false,
            Transaction::PrivilegedL2Transaction(t) => matches!(t.to, TxKind::Create),
            Transaction::FeeTokenTransaction(t) => matches!(t.to, TxKind::Create),
            Transaction::FrameTransaction(_) => false,
        }
    }

    pub fn is_privileged(&self) -> bool {
        matches!(self, Transaction::PrivilegedL2Transaction(_))
    }

    /// The transaction's `max_fee_per_gas`, widened to `U256` like
    /// [`Self::max_priority_fee`]. `None` for an EIP-8141 frame transaction, whose
    /// `max_fee` caps its total fee rather than its price per gas.
    pub fn max_fee_per_gas(&self) -> Option<U256> {
        match self {
            Transaction::LegacyTransaction(_tx) => None,
            Transaction::EIP2930Transaction(_tx) => None,
            Transaction::EIP1559Transaction(tx) => Some(U256::from(tx.max_fee_per_gas)),
            Transaction::EIP4844Transaction(tx) => Some(U256::from(tx.max_fee_per_gas)),
            Transaction::EIP7702Transaction(tx) => Some(U256::from(tx.max_fee_per_gas)),
            Transaction::PrivilegedL2Transaction(tx) => Some(U256::from(tx.max_fee_per_gas)),
            Transaction::FeeTokenTransaction(tx) => Some(U256::from(tx.max_fee_per_gas)),
            Transaction::FrameTransaction(_) => None,
        }
    }

    fn compute_hash(&self, crypto: &dyn Crypto) -> H256 {
        match self {
            Transaction::PrivilegedL2Transaction(tx) => {
                return tx.get_privileged_hash().unwrap_or_default();
            }
            // EIP-8141: a frame transaction's hash is not that of its encoding.
            Transaction::FrameTransaction(tx) => {
                if let Ok(hash) = tx.compute_tx_hash() {
                    return hash;
                }
                // A proof frame without a well-formed claim, or a fee field of
                // 2**128 or more, gives the transaction no EIP-8141 hash. Decoding
                // and static validation both reject either, so only a transaction
                // built or edited in memory reaches here. It takes the Keccak-256
                // hash of its typed encoding, never a SHAKE256 output like a valid
                // transaction hash. `try_hash` reports why there is no EIP-8141
                // hash instead.
            }
            _ => {}
        }
        H256(crypto.keccak256(&self.encode_canonical_to_vec()))
    }

    /// Computes the transaction hash directly from freshly encoded canonical fields, bypassing
    /// caller-writable `inner_hash` and `cached_canonical` cells so `GLOBAL_SIGNER_CACHE` lookups
    /// and promotions are always bound to this transaction's own signed payload.
    fn compute_verified_hash(&self, crypto: &dyn Crypto) -> H256 {
        match self {
            Transaction::PrivilegedL2Transaction(tx) => {
                return tx.get_privileged_hash().unwrap_or_default();
            }
            // EIP-8141: a frame transaction's hash is not that of its encoding,
            // except for one without EIP-8141 hashes (see `compute_hash`).
            Transaction::FrameTransaction(tx) => {
                if let Ok(hash) = tx.compute_tx_hash() {
                    return hash;
                }
            }
            _ => {}
        }
        let mut buf = Vec::with_capacity(self.encode_canonical_len());
        self.encode_canonical(&mut buf);
        H256(crypto.keccak256(&buf))
    }

    /// Returns the sealed decoded canonical digest if populated and every signed/canonical field
    /// still matches its immutable snapshot (automatically invalidating on any field mutation or
    /// cross-transaction digest copy).
    fn verified_decoded_hash(&self) -> Option<H256> {
        match self {
            Transaction::LegacyTransaction(tx) => {
                let inner = tx.verified_digest.0.get()?;
                match &inner.snapshot {
                    VerifiedTxSnapshot::Legacy {
                        nonce,
                        gas_price,
                        gas,
                        to,
                        value,
                        data,
                        v,
                        r,
                        s,
                    } if tx.nonce == *nonce
                        && tx.gas_price == *gas_price
                        && tx.gas == *gas
                        && tx.to == *to
                        && tx.value == *value
                        && bytes_identical(&tx.data, data)
                        && tx.v == *v
                        && tx.r == *r
                        && tx.s == *s =>
                    {
                        Some(inner.hash)
                    }
                    _ => None,
                }
            }
            Transaction::EIP2930Transaction(tx) => {
                let inner = tx.verified_digest.0.get()?;
                match &inner.snapshot {
                    VerifiedTxSnapshot::EIP2930 {
                        chain_id,
                        nonce,
                        gas_price,
                        gas_limit,
                        to,
                        value,
                        data,
                        access_list,
                        signature_y_parity,
                        signature_r,
                        signature_s,
                    } if tx.chain_id == *chain_id
                        && tx.nonce == *nonce
                        && tx.gas_price == *gas_price
                        && tx.gas_limit == *gas_limit
                        && tx.to == *to
                        && tx.value == *value
                        && bytes_identical(&tx.data, data)
                        && tx.access_list == *access_list
                        && tx.signature_y_parity == *signature_y_parity
                        && tx.signature_r == *signature_r
                        && tx.signature_s == *signature_s =>
                    {
                        Some(inner.hash)
                    }
                    _ => None,
                }
            }
            Transaction::EIP1559Transaction(tx) => {
                let inner = tx.verified_digest.0.get()?;
                match &inner.snapshot {
                    VerifiedTxSnapshot::EIP1559 {
                        chain_id,
                        nonce,
                        max_priority_fee_per_gas,
                        max_fee_per_gas,
                        gas_limit,
                        to,
                        value,
                        data,
                        access_list,
                        signature_y_parity,
                        signature_r,
                        signature_s,
                    } if tx.chain_id == *chain_id
                        && tx.nonce == *nonce
                        && tx.max_priority_fee_per_gas == *max_priority_fee_per_gas
                        && tx.max_fee_per_gas == *max_fee_per_gas
                        && tx.gas_limit == *gas_limit
                        && tx.to == *to
                        && tx.value == *value
                        && bytes_identical(&tx.data, data)
                        && tx.access_list == *access_list
                        && tx.signature_y_parity == *signature_y_parity
                        && tx.signature_r == *signature_r
                        && tx.signature_s == *signature_s =>
                    {
                        Some(inner.hash)
                    }
                    _ => None,
                }
            }
            Transaction::EIP4844Transaction(tx) => {
                let inner = tx.verified_digest.0.get()?;
                match &inner.snapshot {
                    VerifiedTxSnapshot::EIP4844 {
                        chain_id,
                        nonce,
                        max_priority_fee_per_gas,
                        max_fee_per_gas,
                        gas,
                        to,
                        value,
                        data,
                        access_list,
                        max_fee_per_blob_gas,
                        blob_versioned_hashes,
                        signature_y_parity,
                        signature_r,
                        signature_s,
                    } if tx.chain_id == *chain_id
                        && tx.nonce == *nonce
                        && tx.max_priority_fee_per_gas == *max_priority_fee_per_gas
                        && tx.max_fee_per_gas == *max_fee_per_gas
                        && tx.gas == *gas
                        && tx.to == *to
                        && tx.value == *value
                        && bytes_identical(&tx.data, data)
                        && tx.access_list == *access_list
                        && tx.max_fee_per_blob_gas == *max_fee_per_blob_gas
                        && tx.blob_versioned_hashes == *blob_versioned_hashes
                        && tx.signature_y_parity == *signature_y_parity
                        && tx.signature_r == *signature_r
                        && tx.signature_s == *signature_s =>
                    {
                        Some(inner.hash)
                    }
                    _ => None,
                }
            }
            Transaction::EIP7702Transaction(tx) => {
                let inner = tx.verified_digest.0.get()?;
                match &inner.snapshot {
                    VerifiedTxSnapshot::EIP7702 {
                        chain_id,
                        nonce,
                        max_priority_fee_per_gas,
                        max_fee_per_gas,
                        gas_limit,
                        to,
                        value,
                        data,
                        access_list,
                        authorization_list,
                        signature_y_parity,
                        signature_r,
                        signature_s,
                    } if tx.chain_id == *chain_id
                        && tx.nonce == *nonce
                        && tx.max_priority_fee_per_gas == *max_priority_fee_per_gas
                        && tx.max_fee_per_gas == *max_fee_per_gas
                        && tx.gas_limit == *gas_limit
                        && tx.to == *to
                        && tx.value == *value
                        && bytes_identical(&tx.data, data)
                        && tx.access_list == *access_list
                        && tx.authorization_list == *authorization_list
                        && tx.signature_y_parity == *signature_y_parity
                        && tx.signature_r == *signature_r
                        && tx.signature_s == *signature_s =>
                    {
                        Some(inner.hash)
                    }
                    _ => None,
                }
            }
            Transaction::FeeTokenTransaction(tx) => {
                let inner = tx.verified_digest.0.get()?;
                match &inner.snapshot {
                    VerifiedTxSnapshot::FeeToken {
                        chain_id,
                        nonce,
                        max_priority_fee_per_gas,
                        max_fee_per_gas,
                        gas_limit,
                        to,
                        value,
                        data,
                        access_list,
                        fee_token,
                        signature_y_parity,
                        signature_r,
                        signature_s,
                    } if tx.chain_id == *chain_id
                        && tx.nonce == *nonce
                        && tx.max_priority_fee_per_gas == *max_priority_fee_per_gas
                        && tx.max_fee_per_gas == *max_fee_per_gas
                        && tx.gas_limit == *gas_limit
                        && tx.to == *to
                        && tx.value == *value
                        && bytes_identical(&tx.data, data)
                        && tx.access_list == *access_list
                        && tx.fee_token == *fee_token
                        && tx.signature_y_parity == *signature_y_parity
                        && tx.signature_r == *signature_r
                        && tx.signature_s == *signature_s =>
                    {
                        Some(inner.hash)
                    }
                    _ => None,
                }
            }
            Transaction::PrivilegedL2Transaction(_) | Transaction::FrameTransaction(_) => None,
        }
    }

    /// Seeds the crate-sealed `verified_digest` from a hash computed directly over canonical bytes
    /// inside `decode_canonical_seeded`, capturing a lightweight field snapshot (O(1) refcounted
    /// `Bytes::clone()` for calldata) so subsequent `sender()` recovery on a signer-cache miss
    /// avoids re-encoding and rehashing while invalidating automatically on any field mutation.
    fn seed_verified_digest(&self, hash: H256) {
        match self {
            Transaction::LegacyTransaction(tx) => {
                let _ = tx.verified_digest.0.set(Box::new(VerifiedTxDigestInner {
                    hash,
                    snapshot: VerifiedTxSnapshot::Legacy {
                        nonce: tx.nonce,
                        gas_price: tx.gas_price,
                        gas: tx.gas,
                        to: tx.to.clone(),
                        value: tx.value,
                        data: tx.data.clone(),
                        v: tx.v,
                        r: tx.r,
                        s: tx.s,
                    },
                }));
            }
            Transaction::EIP2930Transaction(tx) => {
                let _ = tx.verified_digest.0.set(Box::new(VerifiedTxDigestInner {
                    hash,
                    snapshot: VerifiedTxSnapshot::EIP2930 {
                        chain_id: tx.chain_id,
                        nonce: tx.nonce,
                        gas_price: tx.gas_price,
                        gas_limit: tx.gas_limit,
                        to: tx.to.clone(),
                        value: tx.value,
                        data: tx.data.clone(),
                        access_list: tx.access_list.clone(),
                        signature_y_parity: tx.signature_y_parity,
                        signature_r: tx.signature_r,
                        signature_s: tx.signature_s,
                    },
                }));
            }
            Transaction::EIP1559Transaction(tx) => {
                let _ = tx.verified_digest.0.set(Box::new(VerifiedTxDigestInner {
                    hash,
                    snapshot: VerifiedTxSnapshot::EIP1559 {
                        chain_id: tx.chain_id,
                        nonce: tx.nonce,
                        max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                        max_fee_per_gas: tx.max_fee_per_gas,
                        gas_limit: tx.gas_limit,
                        to: tx.to.clone(),
                        value: tx.value,
                        data: tx.data.clone(),
                        access_list: tx.access_list.clone(),
                        signature_y_parity: tx.signature_y_parity,
                        signature_r: tx.signature_r,
                        signature_s: tx.signature_s,
                    },
                }));
            }
            Transaction::EIP4844Transaction(tx) => {
                let _ = tx.verified_digest.0.set(Box::new(VerifiedTxDigestInner {
                    hash,
                    snapshot: VerifiedTxSnapshot::EIP4844 {
                        chain_id: tx.chain_id,
                        nonce: tx.nonce,
                        max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                        max_fee_per_gas: tx.max_fee_per_gas,
                        gas: tx.gas,
                        to: tx.to,
                        value: tx.value,
                        data: tx.data.clone(),
                        access_list: tx.access_list.clone(),
                        max_fee_per_blob_gas: tx.max_fee_per_blob_gas,
                        blob_versioned_hashes: tx.blob_versioned_hashes.clone(),
                        signature_y_parity: tx.signature_y_parity,
                        signature_r: tx.signature_r,
                        signature_s: tx.signature_s,
                    },
                }));
            }
            Transaction::EIP7702Transaction(tx) => {
                let _ = tx.verified_digest.0.set(Box::new(VerifiedTxDigestInner {
                    hash,
                    snapshot: VerifiedTxSnapshot::EIP7702 {
                        chain_id: tx.chain_id,
                        nonce: tx.nonce,
                        max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                        max_fee_per_gas: tx.max_fee_per_gas,
                        gas_limit: tx.gas_limit,
                        to: tx.to,
                        value: tx.value,
                        data: tx.data.clone(),
                        access_list: tx.access_list.clone(),
                        authorization_list: tx.authorization_list.clone(),
                        signature_y_parity: tx.signature_y_parity,
                        signature_r: tx.signature_r,
                        signature_s: tx.signature_s,
                    },
                }));
            }
            Transaction::FeeTokenTransaction(tx) => {
                let _ = tx.verified_digest.0.set(Box::new(VerifiedTxDigestInner {
                    hash,
                    snapshot: VerifiedTxSnapshot::FeeToken {
                        chain_id: tx.chain_id,
                        nonce: tx.nonce,
                        max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                        max_fee_per_gas: tx.max_fee_per_gas,
                        gas_limit: tx.gas_limit,
                        to: tx.to.clone(),
                        value: tx.value,
                        data: tx.data.clone(),
                        access_list: tx.access_list.clone(),
                        fee_token: tx.fee_token,
                        signature_y_parity: tx.signature_y_parity,
                        signature_r: tx.signature_r,
                        signature_s: tx.signature_s,
                    },
                }));
            }
            Transaction::PrivilegedL2Transaction(_) | Transaction::FrameTransaction(_) => {}
        }
    }

    /// Returns a verified canonical transaction hash for `GLOBAL_SIGNER_CACHE` indexing: reuses
    /// the sealed decoded digest when `crypto` opts into tx caching and all fields still match
    /// its snapshot, otherwise computes the hash from freshly encoded canonical bytes and seeds
    /// the crate-sealed verified digest when caching is allowed (so follow-up calls like
    /// `refresh_global_signer_cache` right after `sender()` are O(1) with zero re-encoding).
    fn verified_hash(&self, crypto: &dyn Crypto) -> H256 {
        let allows_cache = Self::crypto_allows_tx_cache(crypto);
        if allows_cache && let Some(hash) = self.verified_decoded_hash() {
            return hash;
        }
        let hash = self.compute_verified_hash(crypto);
        if allows_cache {
            self.seed_verified_digest(hash);
        }
        hash
    }

    pub fn hash(&self, crypto: &dyn Crypto) -> H256 {
        // Providers that opt out of native/host caching bypass the shared `inner_hash` cell on
        // every target (host and zkVM) so a custom `keccak256` implementation cannot inherit or
        // poison another provider's cached hash.
        if !Self::crypto_allows_tx_cache(crypto) {
            return self.compute_hash(crypto);
        }
        let inner_hash = match self {
            Transaction::LegacyTransaction(tx) => &tx.inner_hash,
            Transaction::EIP2930Transaction(tx) => &tx.inner_hash,
            Transaction::EIP1559Transaction(tx) => &tx.inner_hash,
            Transaction::EIP4844Transaction(tx) => &tx.inner_hash,
            Transaction::EIP7702Transaction(tx) => &tx.inner_hash,
            Transaction::PrivilegedL2Transaction(tx) => &tx.inner_hash,
            Transaction::FeeTokenTransaction(tx) => &tx.inner_hash,
            // A frame transaction caches no hash: its fields change in place, and a
            // hash cached before an edit would name another transaction.
            Transaction::FrameTransaction(_) => return self.compute_hash(crypto),
        };

        #[cfg(target_os = "zkvm")]
        {
            *inner_hash.get_or_init(|| self.compute_hash(crypto))
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            if let Some(&hash) = inner_hash.get() {
                return hash;
            }
            let hash = self.compute_hash(crypto);
            let _ = inner_hash.set(hash);
            hash
        }
    }

    /// The transaction hash, or why a frame transaction has none (see
    /// [`FrameTransaction::check_hashable`]). No valid transaction lacks it;
    /// [`Transaction::hash`] answers the hash of the encoding instead.
    pub fn try_hash(&self, crypto: &dyn Crypto) -> Result<H256, FrameHashError> {
        self.check_hashable()?;
        Ok(self.hash(crypto))
    }

    /// Whether the transaction has the hashes it is identified and tracked by: every
    /// type does but a frame transaction without tree hashes (see
    /// [`FrameTransaction::check_hashable`]). It checks without hashing.
    pub fn check_hashable(&self) -> Result<(), FrameHashError> {
        match self {
            Transaction::FrameTransaction(tx) => tx.check_hashable(),
            _ => Ok(()),
        }
    }

    /// The hash peers track the transaction by. For an EIP-8141 frame transaction
    /// it is the payload hash, the first 32 bytes of `hash_tree_root(ssz_transaction(tx))`
    /// (see [`FrameTransaction::try_payload_hash`]), which tells apart variants that
    /// share a transaction hash because they differ only in proofs of the same
    /// length. For every other type it is the transaction hash.
    ///
    /// A frame transaction without EIP-8141 hashes, which static validation rejects,
    /// gets the Keccak-256 hash of its typed encoding, which is also what
    /// [`Transaction::hash`] answers for it. It is no SHAKE256 tree-hash prefix, so it
    /// names no valid transaction. Nothing on the network path tracks it: a peer that
    /// sends one is disconnected before any of it is tracked (see
    /// [`P2PTransaction::try_payload_hash`]), and it is never pooled (see
    /// [`MempoolTransaction::new`]). [`Transaction::try_payload_hash`] reports
    /// why there is no payload hash.
    pub fn payload_hash(&self, crypto: &dyn Crypto) -> H256 {
        match self {
            Transaction::FrameTransaction(tx) => tx.payload_hash(crypto),
            _ => self.hash(crypto),
        }
    }

    /// The payload hash, or why a frame transaction has none (see
    /// [`Transaction::payload_hash`]).
    pub fn try_payload_hash(&self, crypto: &dyn Crypto) -> Result<H256, FrameHashError> {
        match self {
            Transaction::FrameTransaction(tx) => tx.try_payload_hash(),
            _ => Ok(self.hash(crypto)),
        }
    }

    /// Appends the value the EIP-2718 transaction trie holds for the transaction to
    /// `buf`: its typed encoding, or for an EIP-8141 frame transaction
    /// `FRAME_TX_TYPE || hash_tree_root(ssz_transaction(tx))`. Both are computed from
    /// the transaction's fields, never from a cached encoding. Fails, appending
    /// nothing, for a frame transaction without EIP-8141 hashes, which has no trie
    /// value.
    pub fn encode_trie_value_into(&self, buf: &mut Vec<u8>) -> Result<(), FrameHashError> {
        match self {
            Transaction::FrameTransaction(tx) => buf.extend_from_slice(&tx.trie_value()?),
            _ => self.encode_canonical(buf),
        }
        Ok(())
    }

    /// Decodes a canonical transaction from `raw` and, when `crypto` opts into transaction
    /// caching, seeds `inner_hash` from the exact decoded bytes and (on host builds with
    /// `uses_global_recovery_cache`) probes `GLOBAL_SIGNER_CACHE` to populate `sender_cache`
    /// without performing ECDSA recovery. Combining decode and seeding guarantees the cached hash
    /// and sender lookup are cryptographically bound to the decoded transaction.
    pub fn decode_canonical_seeded(
        raw: &[u8],
        crypto: &dyn Crypto,
    ) -> Result<Self, ethrex_rlp::error::RLPDecodeError> {
        let tx = Self::decode_canonical(raw)?;
        if !Self::crypto_allows_tx_cache(crypto) {
            return Ok(tx);
        }
        match &tx {
            Transaction::LegacyTransaction(inner) => {
                debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
                let tx_hash = *inner.inner_hash.get_or_init(|| H256(crypto.keccak256(raw)));
                if crypto.uses_global_recovery_cache()
                    && !tx.seed_sender_from_global_cache_inner(tx_hash)
                {
                    tx.seed_verified_digest(tx_hash);
                }
            }
            Transaction::EIP2930Transaction(inner) => {
                debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
                let tx_hash = *inner.inner_hash.get_or_init(|| H256(crypto.keccak256(raw)));
                if crypto.uses_global_recovery_cache()
                    && !tx.seed_sender_from_global_cache_inner(tx_hash)
                {
                    tx.seed_verified_digest(tx_hash);
                }
            }
            Transaction::EIP1559Transaction(inner) => {
                debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
                let tx_hash = *inner.inner_hash.get_or_init(|| H256(crypto.keccak256(raw)));
                if crypto.uses_global_recovery_cache()
                    && !tx.seed_sender_from_global_cache_inner(tx_hash)
                {
                    tx.seed_verified_digest(tx_hash);
                }
            }
            Transaction::EIP4844Transaction(inner) => {
                debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
                let tx_hash = *inner.inner_hash.get_or_init(|| H256(crypto.keccak256(raw)));
                if crypto.uses_global_recovery_cache()
                    && !tx.seed_sender_from_global_cache_inner(tx_hash)
                {
                    tx.seed_verified_digest(tx_hash);
                }
            }
            Transaction::EIP7702Transaction(inner) => {
                debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
                let tx_hash = *inner.inner_hash.get_or_init(|| H256(crypto.keccak256(raw)));
                if crypto.uses_global_recovery_cache()
                    && !tx.seed_sender_from_global_cache_inner(tx_hash)
                {
                    tx.seed_verified_digest(tx_hash);
                }
            }
            Transaction::FeeTokenTransaction(inner) => {
                let tx_hash = *inner
                    .inner_hash
                    .get_or_init(|| tx.compute_verified_hash(crypto));
                if crypto.uses_global_recovery_cache()
                    && !tx.seed_sender_from_global_cache_inner(tx_hash)
                {
                    tx.seed_verified_digest(tx_hash);
                }
            }
            // A frame transaction caches no hash (see `hash`).
            Transaction::FrameTransaction(_) | Transaction::PrivilegedL2Transaction(_) => {}
        }
        Ok(tx)
    }

    /// Seeds `inner_hash` and probes `GLOBAL_SIGNER_CACHE` / seeds `verified_digest` from a
    /// precomputed hash computed directly over this transaction's canonical `raw` bytes inside
    /// [`Self::decode_canonical_chunk_with_ordered_leaves`].
    #[inline]
    fn seed_standard_l1_from_hash(&self, tx_hash: H256, crypto: &dyn Crypto) {
        let seeded = match self {
            Transaction::LegacyTransaction(inner) => {
                let _ = inner.inner_hash.get_or_init(|| tx_hash);
                true
            }
            Transaction::EIP2930Transaction(inner) => {
                let _ = inner.inner_hash.get_or_init(|| tx_hash);
                true
            }
            Transaction::EIP1559Transaction(inner) => {
                let _ = inner.inner_hash.get_or_init(|| tx_hash);
                true
            }
            Transaction::EIP4844Transaction(inner) => {
                let _ = inner.inner_hash.get_or_init(|| tx_hash);
                true
            }
            Transaction::EIP7702Transaction(inner) => {
                let _ = inner.inner_hash.get_or_init(|| tx_hash);
                true
            }
            _ => false,
        };
        if seeded
            && crypto.uses_global_recovery_cache()
            && !self.seed_sender_from_global_cache_inner(tx_hash)
        {
            self.seed_verified_digest(tx_hash);
        }
    }

    /// Batch variant of [`Self::decode_canonical_seeded`] that decodes every raw canonical
    /// transaction slice in `raws`, packs their ordered-trie leaves into `leaf_buf`, and
    /// hashes BOTH the standard L1 transaction hashes AND the ordered-trie leaf hashes in a
    /// single Keccak-block-bucketed SIMD pass (`crypto.keccak256_batch`).
    ///
    /// Keeping decode and hash seeding together inside `ethrex-common` preserves the
    /// cryptographic binding between each transaction's cached hash / signer-cache lookup and
    /// its decoded canonical bytes. For every `Ok(_)` entry pushed to `out`, the corresponding
    /// `leaf_out` slot is populated with its ordered-trie leaf hash; slots for `Err(_)` entries
    /// are left untouched. A frame transaction without EIP-8141 hashes, which has no
    /// trie value, is pushed as an `Err(_)` like an undecodable transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_canonical_chunk_with_ordered_leaves(
        trie_indices: &[usize],
        raws: &[&[u8]],
        trie: &ethrex_trie::OrderedTrie,
        crypto: &dyn Crypto,
        leaf_buf: &mut Vec<u8>,
        out: &mut Vec<Result<Self, ethrex_rlp::error::RLPDecodeError>>,
        leaf_out: &mut [ethrex_trie::NodeHash],
    ) {
        assert_eq!(trie_indices.len(), raws.len());
        assert_eq!(trie_indices.len(), leaf_out.len());
        out.clear();
        out.reserve(raws.len());

        let allow_tx_cache = Self::crypto_allows_tx_cache(crypto);
        // The trie value of a transaction that is not a standard L1 one, whose leaf
        // is not its raw bytes.
        let mut value_buf = Vec::new();
        if !crypto.supports_keccak256_batch() || raws.is_empty() {
            for ((&trie_idx, &raw), leaf_slot) in trie_indices
                .iter()
                .zip(raws.iter())
                .zip(leaf_out.iter_mut())
            {
                match Self::decode_canonical_seeded(raw, crypto) {
                    Ok(tx) => {
                        let use_raw = matches!(
                            tx,
                            Transaction::LegacyTransaction(_)
                                | Transaction::EIP2930Transaction(_)
                                | Transaction::EIP1559Transaction(_)
                                | Transaction::EIP4844Transaction(_)
                                | Transaction::EIP7702Transaction(_)
                        );
                        let leaf = if use_raw {
                            Ok(trie.leaf_hash_into(trie_idx, raw, leaf_buf, crypto))
                        } else {
                            value_buf.clear();
                            tx.encode_trie_value_into(&mut value_buf).map(|()| {
                                trie.leaf_hash_into(trie_idx, &value_buf, leaf_buf, crypto)
                            })
                        };
                        match leaf {
                            Ok(leaf) => {
                                *leaf_slot = leaf;
                                out.push(Ok(tx));
                            }
                            Err(err) => out.push(Err(frame_trie_value_error(err))),
                        }
                    }
                    Err(err) => out.push(Err(err)),
                }
            }
            return;
        }

        // Up to 16 transactions per chunk => at most 32 hashes (16 tx hashes + 16 leaf hashes)
        // combined into shared Keccak-block-aligned buckets so every tx's `raw` and `leaf_rlp`
        // (nearly identical lengths) saturate full 8-way AVX-512 / 4-way AVX2 SIMD lanes.
        const MAX_TXS_PER_PASS: usize = 16;
        const MAX_HASHES_PER_PASS: usize = MAX_TXS_PER_PASS * 2;

        #[derive(Clone, Copy)]
        enum HashTarget {
            Tx(usize),
            Leaf(usize, usize, usize),
        }

        let mut offset = 0usize;
        while offset < raws.len() {
            let chunk_len = (raws.len() - offset).min(MAX_TXS_PER_PASS);
            let chunk_raws = &raws[offset..offset + chunk_len];
            let chunk_indices = &trie_indices[offset..offset + chunk_len];
            let chunk_leaves = &mut leaf_out[offset..offset + chunk_len];
            let base_out = out.len();

            leaf_buf.clear();
            let mut targets = [HashTarget::Tx(0); MAX_HASHES_PER_PASS];
            let mut target_count = 0usize;

            let mut b1 = [0usize; MAX_HASHES_PER_PASS];
            let mut b1_len = 0usize;
            let mut b2 = [0usize; MAX_HASHES_PER_PASS];
            let mut b2_len = 0usize;
            let mut b3 = [0usize; MAX_HASHES_PER_PASS];
            let mut b3_len = 0usize;

            let mut push_bucket = |slot: usize, len: usize| {
                if len <= 135 {
                    b1[b1_len] = slot;
                    b1_len += 1;
                } else if len <= 271 {
                    b2[b2_len] = slot;
                    b2_len += 1;
                } else {
                    b3[b3_len] = slot;
                    b3_len += 1;
                }
            };

            for (i, (&trie_idx, &raw)) in chunk_indices.iter().zip(chunk_raws.iter()).enumerate() {
                match Self::decode_canonical(raw) {
                    Ok(tx) => {
                        let is_standard_l1 = matches!(
                            tx,
                            Transaction::LegacyTransaction(_)
                                | Transaction::EIP2930Transaction(_)
                                | Transaction::EIP1559Transaction(_)
                                | Transaction::EIP4844Transaction(_)
                                | Transaction::EIP7702Transaction(_)
                        );
                        let leaf_start = leaf_buf.len();
                        if is_standard_l1 {
                            debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
                            trie.append_leaf_into(trie_idx, raw, leaf_buf);
                            if allow_tx_cache {
                                if raw.len() <= 1024 {
                                    let slot = target_count;
                                    targets[slot] = HashTarget::Tx(i);
                                    target_count += 1;
                                    push_bucket(slot, raw.len());
                                } else {
                                    let tx_hash = H256(crypto.keccak256(raw));
                                    tx.seed_standard_l1_from_hash(tx_hash, crypto);
                                }
                            }
                        } else {
                            // A frame transaction without EIP-8141 hashes has no
                            // trie value, so the payload holding it has no
                            // transactions root: it is reported like an undecodable
                            // transaction, before anything is seeded from it.
                            value_buf.clear();
                            if let Err(err) = tx.encode_trie_value_into(&mut value_buf) {
                                out.push(Err(frame_trie_value_error(err)));
                                continue;
                            }
                            trie.append_leaf_into(trie_idx, &value_buf, leaf_buf);
                            if allow_tx_cache {
                                match &tx {
                                    Transaction::FeeTokenTransaction(inner) => {
                                        let tx_hash = *inner
                                            .inner_hash
                                            .get_or_init(|| tx.compute_verified_hash(crypto));
                                        if crypto.uses_global_recovery_cache()
                                            && !tx.seed_sender_from_global_cache_inner(tx_hash)
                                        {
                                            tx.seed_verified_digest(tx_hash);
                                        }
                                    }
                                    Transaction::PrivilegedL2Transaction(_) => {}
                                    _ => {}
                                }
                            }
                        }
                        let leaf_end = leaf_buf.len();
                        let leaf_len = leaf_end - leaf_start;
                        if leaf_len < 32 {
                            chunk_leaves[i] = ethrex_trie::NodeHash::from_encoded(
                                &leaf_buf[leaf_start..leaf_end],
                                crypto,
                            );
                            leaf_buf.truncate(leaf_start);
                        } else if leaf_len <= 1024 {
                            let slot = target_count;
                            targets[slot] = HashTarget::Leaf(i, leaf_start, leaf_end);
                            target_count += 1;
                            push_bucket(slot, leaf_len);
                        } else {
                            chunk_leaves[i] = ethrex_trie::NodeHash::Hashed(H256(
                                crypto.keccak256(&leaf_buf[leaf_start..leaf_end]),
                            ));
                            // Reclaim outlier space immediately so > 1 KiB leaves do not
                            // accumulate across a 16-tx chunk in `leaf_buf`.
                            leaf_buf.truncate(leaf_start);
                        }
                        out.push(Ok(tx));
                    }
                    Err(err) => out.push(Err(err)),
                }
            }

            let mut slices: [&[u8]; MAX_HASHES_PER_PASS] = [&[]; MAX_HASHES_PER_PASS];
            let mut digests = [[0u8; 32]; MAX_HASHES_PER_PASS];
            for (bucket, blen) in [(&b1, b1_len), (&b2, b2_len), (&b3, b3_len)] {
                if blen == 0 {
                    continue;
                }
                for (j, &slot) in bucket[..blen].iter().enumerate() {
                    slices[j] = match targets[slot] {
                        HashTarget::Tx(idx) => chunk_raws[idx],
                        HashTarget::Leaf(_, start, end) => &leaf_buf[start..end],
                    };
                }
                if blen == 1 {
                    digests[0] = crypto.keccak256(slices[0]);
                } else {
                    crypto.keccak256_batch(&slices[..blen], &mut digests[..blen]);
                }
                for (j, &slot) in bucket[..blen].iter().enumerate() {
                    let digest = H256(digests[j]);
                    match targets[slot] {
                        HashTarget::Tx(idx) => {
                            if let Some(Ok(tx)) = out.get(base_out + idx) {
                                tx.seed_standard_l1_from_hash(digest, crypto);
                            }
                        }
                        HashTarget::Leaf(idx, _, _) => {
                            chunk_leaves[idx] = ethrex_trie::NodeHash::Hashed(digest);
                        }
                    }
                }
            }

            offset += chunk_len;
        }
    }

    /// Private helper: probes `GLOBAL_SIGNER_CACHE` for a verified `tx_hash` already bound to
    /// `self` and, on a hit, populates `sender_cache` without performing ECDSA recovery. Returns
    /// `true` iff `sender_cache` is populated on return.
    fn seed_sender_from_global_cache_inner(&self, tx_hash: H256) -> bool {
        #[cfg(target_os = "zkvm")]
        {
            let _ = tx_hash;
            false
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            let sender_cache = match self {
                Transaction::LegacyTransaction(tx) => &tx.sender_cache,
                Transaction::EIP2930Transaction(tx) => &tx.sender_cache,
                Transaction::EIP1559Transaction(tx) => &tx.sender_cache,
                Transaction::EIP4844Transaction(tx) => &tx.sender_cache,
                Transaction::EIP7702Transaction(tx) => &tx.sender_cache,
                Transaction::FeeTokenTransaction(tx) => &tx.sender_cache,
                Transaction::PrivilegedL2Transaction(_) | Transaction::FrameTransaction(_) => {
                    return true;
                }
            };
            if sender_cache.get().is_some() {
                return true;
            }
            let shard = signer_cache_shard(&tx_hash);
            let hit = {
                let mut cache = shard.lock().unwrap_or_else(|e| e.into_inner());
                cache.get(&tx_hash)
            };
            if let Some(addr) = hit {
                let _ = sender_cache.set(addr);
                true
            } else {
                false
            }
        }
    }

    /// Returns the transaction's already-cached sender without performing ECDSA recovery,
    /// or the explicit sender for frame and privileged L2 transactions.
    pub fn cached_sender(&self) -> Option<Address> {
        match self {
            Transaction::LegacyTransaction(tx) => tx.sender_cache.get().copied(),
            Transaction::EIP2930Transaction(tx) => tx.sender_cache.get().copied(),
            Transaction::EIP1559Transaction(tx) => tx.sender_cache.get().copied(),
            Transaction::EIP4844Transaction(tx) => tx.sender_cache.get().copied(),
            Transaction::EIP7702Transaction(tx) => tx.sender_cache.get().copied(),
            Transaction::FeeTokenTransaction(tx) => tx.sender_cache.get().copied(),
            Transaction::PrivilegedL2Transaction(tx) => Some(tx.from),
            Transaction::FrameTransaction(tx) => Some(tx.sender),
        }
    }

    /// Probes `GLOBAL_SIGNER_CACHE` using this transaction's freshly encoded canonical hash
    /// (never trusting caller-writable `inner_hash` / `cached_canonical` cells) and, on a hit,
    /// populates `sender_cache` without running ECDSA recovery. No-op when `crypto` does not opt
    /// into host recovery caching, for explicit-sender transactions, or when `sender_cache` is
    /// already populated.
    pub fn seed_sender_from_global_cache_verified(&self, crypto: &dyn Crypto) {
        #[cfg(target_os = "zkvm")]
        {
            let _ = crypto;
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            if !crypto.uses_global_recovery_cache()
                || matches!(
                    self,
                    Transaction::FrameTransaction(_) | Transaction::PrivilegedL2Transaction(_)
                )
                || self.cached_sender().is_some()
            {
                return;
            }
            let tx_hash = self.verified_hash(crypto);
            let _ = self.seed_sender_from_global_cache_inner(tx_hash);
        }
    }

    /// Promotes an existing verified entry for this transaction's freshly encoded canonical hash
    /// in `GLOBAL_SIGNER_CACHE` into the bounded protected tier so active mempool transactions
    /// resist LRU eviction under gossip churn. Never inserts from the caller-writable
    /// `sender_cache` and never trusts caller-writable `inner_hash` / `cached_canonical` cells.
    pub fn refresh_global_signer_cache(&self, crypto: &dyn Crypto) {
        if let Some(handle) = self.prepare_global_signer_cache_promotion(crypto) {
            handle.promote();
        }
    }

    /// Captures a lightweight verified promotion handle for this transaction's canonical hash so
    /// callers (such as mempool admission) can move the transaction into storage first and promote
    /// its existing verified `GLOBAL_SIGNER_CACHE` entry into the protected tier strictly after
    /// locked admission succeeds.
    pub fn prepare_global_signer_cache_promotion(
        &self,
        crypto: &dyn Crypto,
    ) -> Option<VerifiedSignerPromotion> {
        #[cfg(target_os = "zkvm")]
        {
            let _ = crypto;
            None
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            if !crypto.uses_global_recovery_cache()
                || matches!(
                    self,
                    Transaction::FrameTransaction(_) | Transaction::PrivilegedL2Transaction(_)
                )
            {
                return None;
            }
            Some(VerifiedSignerPromotion {
                tx_hash: self.verified_hash(crypto),
            })
        }
    }

    /// Produces an immutable [`VerifiedSignerRecord`] bound to this transaction's freshly encoded
    /// canonical bytes and verified ECDSA sender (using a `GLOBAL_SIGNER_CACHE` hit when present,
    /// or recovering via `compute_sender` on miss, never trusting caller-writable `sender_cache`,
    /// `inner_hash`, or `cached_canonical` cells), and promotes/inserts it into the bounded
    /// protected tier. Returns `None` on `zkvm`, for explicit-sender transactions, when `crypto`
    /// opts out of host caching, or when ECDSA recovery fails.
    pub fn verify_signer_record(&self, crypto: &dyn Crypto) -> Option<VerifiedSignerRecord> {
        #[cfg(target_os = "zkvm")]
        {
            let _ = crypto;
            None
        }
        #[cfg(not(target_os = "zkvm"))]
        {
            if !crypto.uses_global_recovery_cache()
                || matches!(
                    self,
                    Transaction::FrameTransaction(_) | Transaction::PrivilegedL2Transaction(_)
                )
            {
                return None;
            }
            let tx_hash = self.verified_hash(crypto);
            let shard = signer_cache_shard(&tx_hash);
            let hit = {
                let mut cache = shard.lock().unwrap_or_else(|e| e.into_inner());
                let found = cache.get(&tx_hash);
                if let Some(addr) = found {
                    cache.insert_protected(tx_hash, addr);
                }
                found
            };
            let sender = match hit {
                Some(addr) => addr,
                None => {
                    let recovered = self.compute_sender(crypto).ok()?;
                    let mut cache = shard.lock().unwrap_or_else(|e| e.into_inner());
                    cache.insert_protected(tx_hash, recovered);
                    recovered
                }
            };
            Some(VerifiedSignerRecord { tx_hash, sender })
        }
    }

    pub fn gas_tip_cap(&self) -> U256 {
        self.max_priority_fee().unwrap_or_else(|| self.gas_price())
    }

    /// The fee cap compared by the mempool's replacement rule. For an EIP-8141 frame
    /// transaction it is the `max_fee` budget, which its replacement must raise.
    pub fn gas_fee_cap(&self) -> U256 {
        if let Transaction::FrameTransaction(tx) = self {
            return tx.max_fee;
        }
        self.max_fee_per_gas().unwrap_or_else(|| self.gas_price())
    }

    /// Returns the effective tip per gas for this transaction.
    /// Returns `None` if the transaction's fee cap is below the base fee (i.e. the
    /// transaction cannot pay for its inclusion).
    ///
    /// For an EIP-8141 frame transaction the tip per gas is what the `max_fee`
    /// budget pays on each unit of `max_gas` once the base fee is covered. The blob
    /// base fee is not known here, so blob gas is left out of that requirement:
    /// the result orders transactions, and the exact fee budget is checked when the
    /// transaction executes.
    pub fn effective_gas_tip(&self, base_fee: Option<u64>) -> Option<U256> {
        if let Transaction::FrameTransaction(tx) = self {
            let base_fee = U256::from(base_fee.unwrap_or_default());
            let budget = tx.fee_budget(base_fee, U256::zero())?;
            return Some(budget.gas_price - base_fee);
        }
        let tip_cap = self.gas_tip_cap();
        let Some(base_fee) = base_fee else {
            return Some(tip_cap);
        };
        let base_fee = U256::from(base_fee);
        let fee_cap = self.gas_fee_cap();
        let tip = fee_cap.checked_sub(base_fee)?;
        Some(min(tip, tip_cap))
    }

    /// Returns whether the transaction is replay-protected.
    /// For more information check out [EIP-155](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-155.md)
    pub fn protected(&self) -> bool {
        match self {
            Transaction::LegacyTransaction(tx) if tx.v.bits() <= 8 => {
                let v = tx.v.low_u64();
                v != 27 && v != 28 && v != 1 && v != 0
            }
            _ => true,
        }
    }
}

fn derive_legacy_chain_id(v: U256) -> Option<u64> {
    // EIP-155 encodes the chain id as `v = chain_id * 2 + 35` (or 36), so any
    // replay-protected `v` is >= 35. Pre-EIP-155 txs use v=27/28, and malformed
    // signatures (e.g. v=0 from an unsigned IL transaction) are < 35 too; none
    // carry a chain id. Guard the subtraction to avoid an underflow panic.
    // The chain id is derived from the whole `v` and must fit in 64 bits. A
    // larger one leaves the transaction without a chain id, so its `v`, which
    // is neither 27 nor 28, fails signature recovery as an invalid `v`.
    let chain_id = v.checked_sub(U256::from(35))? >> 1;
    u64::try_from(chain_id).ok()
}

impl TxType {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x00 => Some(Self::Legacy),
            0x01 => Some(Self::EIP2930),
            0x02 => Some(Self::EIP1559),
            0x03 => Some(Self::EIP4844),
            0x04 => Some(Self::EIP7702),
            0x06 => Some(Self::Frame),
            0x7d => Some(Self::FeeToken),
            0x7e => Some(Self::Privileged),
            _ => None,
        }
    }

    /// The typed-envelope form of this transaction type, or `None` for [`TxType::Legacy`]
    /// (a bare RLP list, not a `0x{type} || payload` envelope). Exhaustive over `TxType`
    /// with no wildcard, so adding a new variant won't compile until it's classified here —
    /// keeping envelope decoding in step with the transaction-type set.
    pub fn as_envelope(self) -> Option<EnvelopeTxType> {
        match self {
            TxType::EIP2930 => Some(EnvelopeTxType::EIP2930),
            TxType::EIP1559 => Some(EnvelopeTxType::EIP1559),
            TxType::EIP4844 => Some(EnvelopeTxType::EIP4844),
            TxType::EIP7702 => Some(EnvelopeTxType::EIP7702),
            TxType::Frame => Some(EnvelopeTxType::Frame),
            TxType::FeeToken => Some(EnvelopeTxType::FeeToken),
            TxType::Privileged => Some(EnvelopeTxType::Privileged),
            TxType::Legacy => None,
        }
    }

    /// Transaction types that only exist on the L2 rollup and must never appear in
    /// an L1 block (`FeeToken` 0x7d, `Privileged` 0x7e). Privileged transactions in
    /// particular take their sender from an unsigned, caller-chosen `from` field.
    ///
    /// This match is intentionally exhaustive (no wildcard arm): adding a new
    /// `TxType` variant will not compile until it is explicitly classified here,
    /// so an L2-only type can never be silently accepted on L1 by omission.
    pub fn is_l2_only(self) -> bool {
        match self {
            Self::Legacy
            | Self::EIP2930
            | Self::EIP1559
            | Self::EIP4844
            | Self::EIP7702
            | Self::Frame => false,
            Self::FeeToken | Self::Privileged => true,
        }
    }
}

impl PrivilegedL2Transaction {
    /// Returns the formatted hash of the privileged transaction,
    /// or None if the transaction is not a privileged transaction.
    /// The hash is computed as keccak256(chain_id || from || to || transaction_id  || value || gas_limit || keccak256(calldata))
    pub fn get_privileged_hash(&self) -> Option<H256> {
        // Should this function be changed?
        let to = match self.to {
            TxKind::Call(to) => to,
            _ => return None,
        };

        let value = self.value.to_big_endian();

        // The nonce should be a U256,
        // in solidity the transactionId is a U256.
        let u256_nonce = U256::from(self.nonce);
        let nonce = u256_nonce.to_big_endian();

        Some(crate::utils::keccak(
            [
                U256::from(self.chain_id).to_big_endian().as_ref(),
                self.from.as_bytes(),
                to.as_bytes(),
                &nonce,
                &value,
                &U256::from(self.gas_limit).to_big_endian(),
                keccak(&self.data).as_bytes(),
            ]
            .concat(),
        ))
    }
}

#[derive(Clone, Debug, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct FeeTokenTransaction {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u64,
    pub max_fee_per_gas: u64,
    pub gas_limit: u64,
    pub to: TxKind,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::AccessListItemWrapper>)]
    pub access_list: AccessList,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub fee_token: Address,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_y_parity: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_r: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub signature_s: U256,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub sender_cache: OnceCell<Address>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
    #[rkyv(with=rkyv::with::Skip)]
    pub verified_digest: VerifiedTxDigest,
}

impl PartialEq for FeeTokenTransaction {
    fn eq(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id
            && self.nonce == other.nonce
            && self.max_priority_fee_per_gas == other.max_priority_fee_per_gas
            && self.max_fee_per_gas == other.max_fee_per_gas
            && self.gas_limit == other.gas_limit
            && self.to == other.to
            && self.value == other.value
            && self.data == other.data
            && self.access_list == other.access_list
            && self.fee_token == other.fee_token
            && self.signature_y_parity == other.signature_y_parity
            && self.signature_r == other.signature_r
            && self.signature_s == other.signature_s
    }
}

/// EIP-8141 Frame Transaction mode
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
#[repr(u8)]
pub enum FrameMode {
    #[default]
    Default = 0,
    Verify = 1,
    Sender = 2,
    /// `PROOF`: the frame asserts a claim `(verifier, key, msg)` and carries the
    /// proof its verifier checks. Proof frames lead the frame list, run their
    /// verifier in a pure context, and invalidate the transaction when the claim
    /// does not hold.
    Proof = 3,
}

impl FrameMode {
    /// Convert from the `mode` field. Returns None for undefined values (4-255).
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(FrameMode::Default),
            1 => Some(FrameMode::Verify),
            2 => Some(FrameMode::Sender),
            3 => Some(FrameMode::Proof),
            _ => None,
        }
    }
}

impl From<FrameMode> for u8 {
    fn from(mode: FrameMode) -> u8 {
        match mode {
            FrameMode::Default => 0,
            FrameMode::Verify => 1,
            FrameMode::Sender => 2,
            FrameMode::Proof => 3,
        }
    }
}

/// EIP-8141 Frame: a single execution step within a frame transaction.
///
/// `mode` is the execution mode (0=DEFAULT, 1=VERIFY, 2=SENDER, 3=PROOF;
/// 4-255 undefined).
/// `flags` bits: 0-1 = APPROVE scope restriction, 2 = atomic batch flag (valid
/// on DEFAULT and SENDER frames only), 3-7 reserved. The reserved bits are valid
/// with no mode, and a proof frame sets no flags.
#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct Frame {
    pub mode: u8,
    pub flags: u8,
    /// The frame's 20-byte target. Every frame names one: the transaction format
    /// has no null target.
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub target: Address,
    /// `limits.execution` -- the frame's execution-gas budget.
    pub gas_limit: u64,
    /// `limits.state` -- the frame's EIP-8037 state-gas budget. The two
    /// dimensions are independent: neither can be spent in pursuit of the other,
    /// and unused gas in one is not available to the other.
    pub state_gas_limit: u64,
    // Per EIP-8141 the frame is a 6-tuple [mode, flags, target, limits, value, data]
    // where `limits` is itself the 2-list [execution, state]. Only SENDER frames
    // may carry a non-zero value; see `validate_static_constraints`.
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub value: U256,
    #[rkyv(with=crate::rkyv_utils::BytesWrapper)]
    pub data: Bytes,
}

impl Frame {
    /// Extract the execution mode from the `mode` field.
    pub fn execution_mode(&self) -> FrameMode {
        FrameMode::from_u8(self.mode).unwrap_or_default()
    }

    /// Extract the APPROVE scope restriction from bits 0-1 of `flags`.
    pub fn scope_restriction(&self) -> u8 {
        self.flags & 0x03
    }

    /// Check if the atomic batch flag (bit 2 of `flags`) is set.
    pub fn is_atomic_batch(&self) -> bool {
        (self.flags >> 2) & 1 == 1
    }

    /// Whether this is a proof frame (`mode == PROOF`).
    pub fn is_proof(&self) -> bool {
        self.mode == FrameMode::Proof as u8
    }

    /// The claim and the proof a proof frame's data holds (EIP-8141 `claim_length`).
    /// Fails for data that does not open with a well-formed claim, which decoding
    /// and static validation reject.
    pub fn proof_parts(&self) -> Result<ProofParts<'_>, ProofClaimError> {
        ProofParts::parse(&self.data)
    }

    /// An expiry verifier frame is a VERIFY frame targeting EXPIRY_VERIFIER
    /// (EIP-8141).
    pub fn is_expiry_verifier(&self) -> bool {
        self.execution_mode() == FrameMode::Verify && self.target == frame_tx_expiry_verifier()
    }

    /// The bytes of a proof frame's `data` after its claim, when the frame names a
    /// protocol verifier as its target (EIP-8141 `frame_floor_gas`). Every other
    /// frame, and a proof frame whose claim is malformed, which static validation
    /// rejects, has none.
    fn protocol_proof_len(&self) -> usize {
        if !self.is_proof() || !is_protocol_verifier(&self.target) {
            return 0;
        }
        claim_length(&self.data)
            .ok()
            .and_then(|claim_len| self.data.len().checked_sub(claim_len))
            .unwrap_or(0)
    }

    /// EIP-8141 `frame_floor_gas`: `FLOOR_GAS_PER_BYTE` for the
    /// `FRAME_FLOOR_FIELD_BYTES` of the frame's other fields and for every byte of
    /// its `data` but the proof of a protocol verifier, which is priced at
    /// `PROOF_FLOOR_GAS_PER_BYTE`. The claim and every proof a contract verifier
    /// checks stay at the full rate. The fields count at the sizes of their SSZ
    /// types, so the floor does not depend on how their values encode.
    pub fn floor_gas(&self) -> u64 {
        let data_len = u64::try_from(self.data.len()).unwrap_or(u64::MAX);
        let proof_len = u64::try_from(self.protocol_proof_len())
            .unwrap_or(u64::MAX)
            .min(data_len);
        FRAME_FLOOR_FIELD_BYTES
            .saturating_add(data_len.saturating_sub(proof_len))
            .saturating_mul(FRAME_TX_FLOOR_GAS_PER_BYTE)
            .saturating_add(proof_len.saturating_mul(PROOF_FLOOR_GAS_PER_BYTE))
    }
}

impl RLPEncode for Frame {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&(self.mode as u64))
            .encode_field(&(self.flags as u64))
            .encode_field(&self.target)
            .encode_field(&(self.gas_limit, self.state_gas_limit))
            .encode_field(&self.value)
            .encode_field(&self.data)
            .finish();
    }

    /// The length of `encode`'s output from the fields' own lengths, so the list
    /// headers that sum frame lengths never encode a frame's data to measure it.
    fn length(&self) -> usize {
        let payload_len = (self.mode as u64).length()
            + (self.flags as u64).length()
            + self.target.length()
            + (self.gas_limit, self.state_gas_limit).length()
            + self.value.length()
            + self.data.length();
        ethrex_rlp::encode::list_length(payload_len)
    }
}

impl RLPDecode for Frame {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (mode_u64, decoder): (u64, _) = decoder.decode_field("mode")?;
        let mode = u8::try_from(mode_u64)
            .map_err(|_| RLPDecodeError::Custom(format!("Frame mode too large: {mode_u64}")))?;
        let (flags_u64, decoder): (u64, _) = decoder.decode_field("flags")?;
        let flags = u8::try_from(flags_u64)
            .map_err(|_| RLPDecodeError::Custom(format!("Frame flags too large: {flags_u64}")))?;
        // The target is a 20-byte string: an empty one, which names no target, does
        // not decode.
        let (target, decoder): (Address, _) = decoder.decode_field("target")?;
        let ((gas_limit, state_gas_limit), decoder): ((u64, u64), _) =
            decoder.decode_field("limits")?;
        let (value, decoder): (U256, _) = decoder.decode_field("value")?;
        let (data, decoder): (Bytes, _) = decoder.decode_field("data")?;
        // A proof frame's claim, and the length of its proof, are validated before
        // anything can hash the transaction, so no frame that cannot be hashed
        // ever decodes.
        if mode == FrameMode::Proof as u8 {
            ProofParts::parse(&data)
                .map_err(|err| RLPDecodeError::Custom(format!("Frame proof claim: {err}")))?;
        }
        let frame = Frame {
            mode,
            flags,
            target,
            gas_limit,
            state_gas_limit,
            value,
            data,
        };
        Ok((frame, decoder.finish()?))
    }
}

/// Why a proof frame's data does not open with a well-formed claim (EIP-8141
/// `claim_length`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofClaimError {
    /// The data is shorter than the two length bytes.
    MissingLengths,
    /// The key length `k` is outside 32 to 64.
    KeyLength(u8),
    /// The message length `m` is outside 32 to 64.
    MsgLength(u8),
    /// The data ends before the `2 + k + m` bytes of the claim.
    Truncated {
        claim_length: usize,
        data_length: usize,
    },
    /// Every byte of the key is zero.
    ZeroKey,
    /// The frame is not a proof frame, so it holds no claim.
    NotAProofFrame,
    /// The proof is `2**32` bytes or longer, so the signature hash cannot commit
    /// to its length in four bytes.
    ProofTooLong(usize),
}

impl Display for ProofClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofClaimError::MissingLengths => write!(f, "data holds no claim length bytes"),
            ProofClaimError::KeyLength(k) => {
                write!(f, "key length {k} is outside 32 to 64")
            }
            ProofClaimError::MsgLength(m) => {
                write!(f, "message length {m} is outside 32 to 64")
            }
            ProofClaimError::Truncated {
                claim_length,
                data_length,
            } => write!(
                f,
                "data of {data_length} bytes cannot hold a {claim_length}-byte claim"
            ),
            ProofClaimError::ZeroKey => write!(f, "key must not be zero"),
            ProofClaimError::NotAProofFrame => write!(f, "the frame is not a proof frame"),
            ProofClaimError::ProofTooLong(length) => {
                write!(f, "proof of {length} bytes is not below 2**32 bytes")
            }
        }
    }
}

/// A proof frame's data split at the end of its claim (EIP-8141 §Proof Frames):
/// `claim = k || m || key || msg`, then the proof. Every slice borrows the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofParts<'a> {
    /// The encoded claim, both length bytes included.
    pub claim: &'a [u8],
    /// The `k` key bytes.
    pub key: &'a [u8],
    /// The `m` message bytes, as encoded.
    pub msg: &'a [u8],
    /// The rest of the data, possibly empty.
    pub proof: &'a [u8],
}

impl<'a> ProofParts<'a> {
    /// EIP-8141 `claim_length`, keeping the parts it delimits: the two length
    /// bytes must be present, `k` and `m` must each be 32 to 64, the data must
    /// hold all `2 + k + m` claim bytes and the key must not be all zero. The
    /// proof must also be shorter than `2**32` bytes, the most the signature hash
    /// can commit to (see [`committed_proof_length`]), so every frame that parses
    /// can be hashed.
    pub fn parse(data: &'a [u8]) -> Result<Self, ProofClaimError> {
        let [k, m, ..] = *data else {
            return Err(ProofClaimError::MissingLengths);
        };
        let key_length = usize::from(k);
        let msg_length = usize::from(m);
        let field_lengths = PROOF_CLAIM_FIELD_MIN_LENGTH..=PROOF_CLAIM_FIELD_MAX_LENGTH;
        if !field_lengths.contains(&key_length) {
            return Err(ProofClaimError::KeyLength(k));
        }
        if !field_lengths.contains(&msg_length) {
            return Err(ProofClaimError::MsgLength(m));
        }
        let truncated = ProofClaimError::Truncated {
            claim_length: key_length.saturating_add(msg_length).saturating_add(2),
            data_length: data.len(),
        };
        let key_end = key_length.checked_add(2).ok_or(truncated)?;
        let claim_end = key_end.checked_add(msg_length).ok_or(truncated)?;
        let (Some(claim), Some(proof)) = (data.get(..claim_end), data.get(claim_end..)) else {
            return Err(truncated);
        };
        let (Some(key), Some(msg)) = (claim.get(2..key_end), claim.get(key_end..)) else {
            return Err(truncated);
        };
        if key.iter().all(|byte| *byte == 0) {
            return Err(ProofClaimError::ZeroKey);
        }
        committed_proof_length(proof.len())?;
        Ok(ProofParts {
            claim,
            key,
            msg,
            proof,
        })
    }

    /// EIP-8141 `resolve_claim`: the claim with the signature hash of `m` bytes
    /// in place of a message of exactly 32 or 40 zero bytes. Every other message,
    /// all-zero messages of other lengths included, is literal.
    pub fn resolve(&self, sig_hash: &SigHash40) -> std::borrow::Cow<'a, [u8]> {
        match sig_hash.of_length(self.msg.len()) {
            Some(hash) if self.msg.iter().all(|byte| *byte == 0) => {
                let header_and_key = self
                    .claim
                    .get(..self.claim.len().saturating_sub(self.msg.len()))
                    .unwrap_or_default();
                std::borrow::Cow::Owned([header_and_key, hash].concat())
            }
            _ => std::borrow::Cow::Borrowed(self.claim),
        }
    }
}

/// EIP-8141 `claim_length`: the length of the claim `data` opens with.
pub fn claim_length(data: &[u8]) -> Result<usize, ProofClaimError> {
    ProofParts::parse(data).map(|parts| parts.claim.len())
}

/// `uint32be(length)`: the four bytes that stand for a proof of `length` bytes
/// after the claim in the `data` of the frame's `BasicFrame`, which the signature
/// hash covers (EIP-8141 `ssz_transaction`). Fails for a length of `2**32` or more
/// rather than wrap it.
pub fn committed_proof_length(length: usize) -> Result<[u8; 4], ProofClaimError> {
    u32::try_from(length)
        .map(u32::to_be_bytes)
        .map_err(|_| ProofClaimError::ProofTooLong(length))
}

/// The decoding error a block payload reports for a frame transaction that has no
/// trie value (see [`Transaction::encode_trie_value_into`]): without one the payload
/// has no transactions root.
fn frame_trie_value_error(err: FrameHashError) -> RLPDecodeError {
    RLPDecodeError::Custom(format!("frame transaction has no tree hash: {err}"))
}

/// The 40-byte EIP-8141 signature hash, SHAKE256 with a 40-byte output over the
/// EIP-6493 signing preimage of the transaction's payload root (see
/// [`FrameTransaction::signing_preimage`]). The canonical 32-byte signature hash is
/// its first 32 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SigHash40(pub [u8; SIG_HASH_40_LENGTH]);

impl SigHash40 {
    /// All 40 bytes.
    pub fn as_bytes(&self) -> &[u8; SIG_HASH_40_LENGTH] {
        &self.0
    }

    /// The canonical 32-byte signature hash: the first 32 bytes, not a keccak.
    pub fn sig_hash(&self) -> H256 {
        let mut prefix = [0u8; 32];
        for (dst, src) in prefix.iter_mut().zip(self.0.iter()) {
            *dst = *src;
        }
        H256(prefix)
    }

    /// The signature hash a zero `msg` of `length` bytes stands for: the 32- or
    /// 40-byte one. No other length has one.
    pub fn of_length(&self, length: usize) -> Option<&[u8]> {
        match length {
            32 | SIG_HASH_40_LENGTH => self.0.get(..length),
            _ => None,
        }
    }
}

/// EIP-8141 Frame Transaction
/// A transaction whose validity and gas payment are defined abstractly via frames.
/// No ECDSA signature — sender is explicit. Authentication happens via APPROVE opcode.
///
/// Its fields are public and change in place, so it holds no cache of its hash or
/// encoding: both are computed from the fields on every call, and none computed before
/// an edit outlives it.
#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct FrameTransaction {
    /// EIP-8141 `chain_id`, a `uint256`.
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub chain_id: U256,
    /// Reserved list of nonce keys, which must be empty. A later fork may let a
    /// transaction take its replay protection from keyed nonce sequences instead
    /// of the account nonce; reserving the list keeps the encoding and the
    /// canonical signature hash unchanged when keys are allowed.
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::U256Wrapper>)]
    pub nonce_keys: Vec<U256>,
    pub nonce: u64,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub sender: Address,
    pub frames: Vec<Frame>,
    /// EIP-8141 `fees.max_fee`: one budget, in wei, for all of the transaction's
    /// execution, state and blob gas. Both fee fields are below 2**128: the decoder
    /// rejects a wider one, and the static constraints reject it in a transaction
    /// that was not decoded.
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub max_fee: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub max_priority_fee_per_gas: U256,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::H256Wrapper>)]
    pub blob_versioned_hashes: Vec<H256>,
}

/// EIP-8141 `FRAME_TX_INTRINSIC_COST`: EIP-2780's `TX_BASE_COST` of 12,000.
pub const FRAME_TX_INTRINSIC_COST: u64 = 12_000;
/// EIP-2780 `TX_VALUE_COST`: the intrinsic charge for a value-moving frame.
pub const TX_VALUE_COST: u64 = 6000;
/// Per-frame cost (EIP-8141): CALL context overhead (100) + G_log (375)
pub const FRAME_TX_PER_FRAME_COST: u64 = 475;
/// ENTRY_POINT address used as caller for DEFAULT/VERIFY/PROOF frames per EIP-8141.
pub const FRAME_TX_ENTRY_POINT_U64: u64 = 0xaa;
/// Maximum number of frames allowed per EIP-8141 frame transaction.
pub const FRAME_TX_MAX_FRAMES: usize = 64;
/// Maximum number of blobs a single frame transaction may carry (EIP-7594).
pub const FRAME_TX_MAX_BLOB_COUNT: usize = 6;
/// EIP-7976 `TOTAL_COST_FLOOR_PER_TOKEN`. Frame transactions exist only from
/// Hegota onward, which is after Amsterdam, so the raised EIP-7976 floor always
/// applies and needs no fork parameter.
const FRAME_TX_TOTAL_COST_FLOOR_PER_TOKEN: u64 = 16;
/// EIP-8141 `FLOOR_GAS_PER_BYTE`: the floor price of one non-zero calldata byte
/// (4 tokens), charged on `FRAME_FLOOR_FIELD_BYTES` per frame and every byte of
/// every frame's `data` but the proofs of protocol verifiers.
pub const FRAME_TX_FLOOR_GAS_PER_BYTE: u64 = FRAME_TX_TOTAL_COST_FLOOR_PER_TOKEN * 4;
/// The bytes the calldata floor counts for the fields of a frame other than its
/// `data` (EIP-8141 `frame_floor_gas`): the sizes of their types in a `BasicFrame`,
/// 1 each for `mode` and `flags`, 20 for `target`, 8 for each limit and 32 for
/// `value`.
pub const FRAME_FLOOR_FIELD_BYTES: u64 = 1 + 1 + 20 + 8 + 8 + 32;
/// EIP-8141 `PROOF_FLOOR_GAS_PER_BYTE`: the floor price of a byte of the proof of a
/// proof frame that targets a protocol verifier, which accepts only a valid
/// signature of one fixed length, so its bytes cannot carry arbitrary data.
pub const PROOF_FLOOR_GAS_PER_BYTE: u64 = 48;
/// EIP-7825 `TX_MAX_GAS_LIMIT`: the cap on a frame transaction's execution
/// dimension, its intrinsic cost plus the frames' execution budgets, and on its
/// calldata floor.
pub const FRAME_TX_MAX_GAS_LIMIT: u64 = 1 << 24;
/// EIP-8037 `TX_MAX_TOTAL_GAS_LIMIT`: the cap on a frame transaction's `max_gas`,
/// its execution dimension plus the frames' state budgets.
pub const FRAME_TX_MAX_TOTAL_GAS_LIMIT: u64 = crate::constants::TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM;
/// EIP-8141 `ATOMIC_BATCH_FLAG` (bit 2 of `flags`): the frame is in a batch with
/// the frame that follows it. Valid on DEFAULT and SENDER frames.
pub const ATOMIC_BATCH_FLAG: u8 = 0x04;
/// EIP-8141: the least number of bytes of a claim's `key` and of its `msg`.
pub const PROOF_CLAIM_FIELD_MIN_LENGTH: usize = 32;
/// EIP-8141: the most bytes of a claim's `key` and of its `msg`.
pub const PROOF_CLAIM_FIELD_MAX_LENGTH: usize = 64;
/// The shortest encoded claim, `2 + 32 + 32` bytes.
pub const PROOF_CLAIM_MIN_LENGTH: usize = 2 + 2 * PROOF_CLAIM_FIELD_MIN_LENGTH;
/// The longest encoded claim, `2 + 64 + 64` bytes.
pub const PROOF_CLAIM_MAX_LENGTH: usize = 2 + 2 * PROOF_CLAIM_FIELD_MAX_LENGTH;
/// Length of the wide EIP-8141 signature hash.
pub const SIG_HASH_40_LENGTH: usize = 40;
/// Length of the value the transaction trie holds for a frame transaction and the
/// receipt trie for its receipt: the type byte and a 40-byte SSZ root.
pub const FRAME_TX_TRIE_VALUE_LENGTH: usize = 1 + SSZ_BYTES_PER_CHUNK;
/// EIP-8141 `SECP256K1_VERIFIER`, a claim-only protocol verifier. The address is
/// a provisional devnet assignment.
pub const FRAME_TX_SECP256K1_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "00000000000000000000000000000000000081a1"
));
/// EIP-8141 `LEANSPHINCS_VERIFIER` (see [`FRAME_TX_SECP256K1_VERIFIER`]).
pub const FRAME_TX_LEANSPHINCS_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "00000000000000000000000000000000000081a3"
));
/// The protocol verifiers, in address order: `SECP256K1_VERIFIER` and
/// `LEANSPHINCS_VERIFIER`.
pub const FRAME_TX_PROTOCOL_VERIFIERS: [Address; 2] =
    [FRAME_TX_SECP256K1_VERIFIER, FRAME_TX_LEANSPHINCS_VERIFIER];
/// Gas the `SECP256K1_VERIFIER` protocol verifier costs on every input.
pub const SECP256K1_VERIFIER_GAS: u64 = 3000;
/// Gas the `LEANSPHINCS_VERIFIER` protocol verifier costs on every input.
pub const LEANSPHINCS_VERIFIER_GAS: u64 = 23_500;
/// EIP-8141 §Mempool `MAX_VERIFY_GAS`: the most execution gas the frames of a
/// validation prefix the public mempool admits may declare between them, its proof
/// and expiry verifier frames included and intrinsic gas excluded. It bounds the
/// work of verifying the proofs and simulating the prefix.
pub const FRAME_TX_MAX_VERIFY_GAS: u64 = 100_000;
/// EIP-8141 §Mempool `MAX_VERIFY_STATE_GAS`: the most state gas the frames of a
/// validation prefix the public mempool admits may declare between them, its proof
/// and expiry verifier frames included. It bounds the state a public-mempool
/// transaction can create while establishing its payer, such as the sender account
/// an `APPROVE` creates.
pub const FRAME_TX_MAX_VERIFY_STATE_GAS: u64 = 500_000;
/// EIP-8141 APPROVE scope values (bits 0-1 of `Frame.flags`).
pub const APPROVE_PAYMENT: u8 = 0x1;
pub const APPROVE_EXECUTION: u8 = 0x2;
pub const APPROVE_EXECUTION_AND_PAYMENT: u8 = 0x3;

/// Returns the ENTRY_POINT `Address` (0x…00aa) used as caller for
/// DEFAULT/VERIFY/PROOF frames per EIP-8141.
pub fn frame_tx_entry_point() -> Address {
    Address::from_low_u64_be(FRAME_TX_ENTRY_POINT_U64)
}

/// Whether `address` is one of the EIP-8141 protocol verifiers.
pub fn is_protocol_verifier(address: &Address) -> bool {
    FRAME_TX_PROTOCOL_VERIFIERS.contains(address)
}

/// EIP-8141 `EXPIRY_VERIFIER`: an ordinary contract that its keyless deployment
/// transaction creates at this address. The protocol installs nothing at activation;
/// until the contract is deployed an expiry verifier frame runs the default code.
pub const FRAME_TX_EXPIRY_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "81413f0cF12e9b6a49B1D0439E081c577D57FfFf"
));
/// Required `data` length for an expiry verifier frame (8-byte BE deadline).
pub const FRAME_TX_EXPIRY_DATA_LENGTH: usize = 8;
/// The canonical runtime code of the expiry verifier contract at `EXPIRY_VERIFIER`
/// (EIP-8141 §Expiry Verifier Frame): it reverts unless the call data is an 8-byte
/// big-endian deadline at or after the block timestamp.
pub const FRAME_TX_EXPIRY_VERIFIER_CODE: [u8; 26] =
    hex_literal::hex!("60083614600a575f5ffd5b5f3560c01c4211601657005b5f5ffd");

/// EIP-8141 `SET_DELEGATE_SELECTOR`: a `SENDER` frame at the sender, running the
/// default code, whose data starts with this byte runs the set-delegate operation.
pub const SET_DELEGATE_SELECTOR: u8 = 0x00;
/// EIP-8141 `SET_DELEGATE_DATA_LENGTH`: a set-delegate frame's data is exactly
/// the selector followed by the delegate's 20-byte address, not ABI-encoded.
pub const SET_DELEGATE_DATA_LENGTH: usize = 21;

/// EIP-8141 `DEFAULT_ACCOUNT`: the reserved address that stands for the default
/// code. It holds no code; an account whose code is the ECDSA-disabled delegation
/// indicator `0xef0101 || DEFAULT_ACCOUNT` is delegated to the default code, a
/// keyed account. A provisional devnet assignment.
pub const DEFAULT_ACCOUNT: Address = ethereum_types::H160(hex_literal::hex!(
    "0000000000000000000000000000000000008141"
));
/// EIP-8141 `SET_KEY_SELECTOR`: a `SENDER` frame at the sender, running the
/// default code, whose data starts with this byte runs the set-key operation.
pub const SET_KEY_SELECTOR: u8 = 0x01;
/// The shortest set-key frame data: the selector, a 20-byte verifier and a
/// 32-byte key.
pub const SET_KEY_DATA_MIN_LENGTH: usize = 1 + 20 + PROOF_CLAIM_FIELD_MIN_LENGTH;
/// The longest set-key frame data: the selector, a 20-byte verifier and a
/// 64-byte key.
pub const SET_KEY_DATA_MAX_LENGTH: usize = 1 + 20 + PROOF_CLAIM_FIELD_MAX_LENGTH;
/// EIP-8141 `VOUCH_SELECTOR`: a `SENDER` frame at the sender, running the default
/// code, whose data starts with this byte runs the vouch operation.
pub const VOUCH_SELECTOR: u8 = 0x02;
/// EIP-8141 `VOUCH_DATA_LENGTH`: a vouch frame's data is exactly the selector, a
/// 32-byte vouch storage key and a 32-byte value.
pub const VOUCH_DATA_LENGTH: usize = 65;
/// EIP-8141 `KEY_SLOT`: the first of the storage slots a keyed account holds its
/// key in, the ERC-7201 location of the namespace `eip8141.key`.
pub const KEY_SLOT: H256 = ethereum_types::H256(hex_literal::hex!(
    "4cf110af0614b7abfdf5bfd60516d2af6541bc1d8bea938b4179b8d8c495c500"
));
/// The longest key a keyed account stores in two words: `verifier (20 bytes) ||
/// k (1 byte) || key` fits 64 bytes up to a 43-byte key.
pub const KEY_TWO_WORD_MAX_LENGTH: usize = 64 - 21;

/// Whether `code` is `0xef0101 || DEFAULT_ACCOUNT`: the account is delegated to
/// the default code, a keyed account, whose ECDSA key is off and whose key the
/// default code reads from its storage. An EIP-7702 delegation `0xef0100 ||
/// DEFAULT_ACCOUNT` is not: it is an ordinary delegation to an address without
/// code.
pub fn is_keyed_account_code(code: &[u8]) -> bool {
    super::is_ecdsa_disabled_delegation(code) && code.get(3..) == Some(DEFAULT_ACCOUNT.as_bytes())
}

/// The storage slot `KEY_SLOT + index`, the `index`-th word of a stored key.
pub fn key_slot(index: u64) -> H256 {
    let slot = U256::from_big_endian(KEY_SLOT.as_bytes()).saturating_add(U256::from(index));
    H256(slot.to_big_endian())
}

/// The storage words a keyed account holds `verifier || len(key) || key` in, right
/// padded with zeros: two for a key of up to 43 bytes, three otherwise. `None`
/// for a key outside 32 to 64 bytes.
pub fn key_storage_words(verifier: Address, key: &[u8]) -> Option<Vec<H256>> {
    let field_lengths = PROOF_CLAIM_FIELD_MIN_LENGTH..=PROOF_CLAIM_FIELD_MAX_LENGTH;
    if !field_lengths.contains(&key.len()) {
        return None;
    }
    let key_length = u8::try_from(key.len()).ok()?;
    let mut bytes = verifier.as_bytes().to_vec();
    bytes.push(key_length);
    bytes.extend_from_slice(key);
    let words = if key.len() > KEY_TWO_WORD_MAX_LENGTH {
        3
    } else {
        2
    };
    bytes.resize(words * 32, 0);
    Some(bytes.chunks(32).map(H256::from_slice).collect())
}

/// Returns the EXPIRY_VERIFIER `Address` per EIP-8141.
pub fn frame_tx_expiry_verifier() -> Address {
    FRAME_TX_EXPIRY_VERIFIER
}

/// EIP-8141's fee budget of a frame transaction at an including block's base fees
/// (see [`FrameTransaction::fee_budget`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFeeBudget {
    /// `max_cost`: the escrow collected from the payer on payment approval, the
    /// worst-case base-fee charge plus the largest tip the `max_fee` budget allows.
    /// Never above `max_fee`.
    pub max_cost: U256,
    /// What `GASPRICE` returns: the base fee plus `max_priority_fee // max_gas`. The
    /// payer pays at least this per unit of gas used, blob gas aside.
    pub gas_price: U256,
}

/// EIP-8141 settlement of a frame transaction (see [`FrameFeeBudget::settle`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFeeSettlement {
    /// `base_fee_paid`: the gas used at the base fee plus the blob gas at the blob
    /// base fee, burned.
    pub base_fee_paid: U256,
    /// `priority_fee_paid`: credited to the coinbase.
    pub priority_fee_paid: U256,
    /// `payer_refund`: the rest of the escrow, returned to the payer.
    pub payer_refund: U256,
}

impl FrameFeeBudget {
    /// Split the escrow after execution: the gas used at the base fee and the blob
    /// gas at the blob base fee are burned, the coinbase receives the priority fee
    /// per gas on the gas used, capped by what the escrow holds after the burn, and
    /// the payer gets back the rest. `gas_used <= max_gas`, so the burn never
    /// exceeds `max_cost` and the refund is never negative.
    pub fn settle(
        &self,
        tx: &FrameTransaction,
        gas_used: u64,
        base_fee_per_gas: U256,
        blob_base_fee: U256,
    ) -> FrameFeeSettlement {
        let base_fee_paid = U256::from(gas_used)
            .saturating_mul(base_fee_per_gas)
            .saturating_add(U256::from(tx.blob_gas()).saturating_mul(blob_base_fee));
        let escrow_left = self.max_cost.saturating_sub(base_fee_paid);
        let priority_fee_paid = tx
            .max_priority_fee_per_gas
            .saturating_mul(U256::from(gas_used))
            .min(escrow_left);
        FrameFeeSettlement {
            base_fee_paid,
            priority_fee_paid,
            payer_refund: escrow_left - priority_fee_paid,
        }
    }
}

impl FrameTransaction {
    /// The root of the transaction's SSZ `FrameTransactionPayload` (EIP-8141
    /// §Merkleization): every field, each proof frame holding its claim and the
    /// length of its proof but not the proof. Fails, rather than hash anything
    /// else, when a proof frame's data does not open with a well-formed claim or a
    /// fee field is `2**128` or more.
    pub fn payload_root(&self) -> Result<SszRoot, FrameHashError> {
        frame_ssz::frame_tx_payload_root(self)
    }

    /// The EIP-6493 signing preimage of the transaction:
    /// `0x81 || payload_root || DOMAIN_FRAME_TX`, the domain right-padded to 40
    /// bytes.
    pub fn signing_preimage(&self) -> Result<[u8; SIGNING_PREIMAGE_LENGTH], FrameHashError> {
        Ok(frame_ssz::signing_preimage(&self.payload_root()?))
    }

    /// EIP-8141 `compute_sig_hash_40`: SHAKE256 with a 40-byte output over the
    /// signing preimage. The claim of a proof frame, the length of its proof and
    /// every other field of every frame are covered; the proof's bytes are not.
    pub fn compute_sig_hash_40(&self) -> Result<SigHash40, FrameHashError> {
        Ok(SigHash40(ethrex_crypto::shake::shake256::<
            SIG_HASH_40_LENGTH,
        >(&self.signing_preimage()?)))
    }

    /// EIP-8141 `compute_sig_hash`: the first 32 bytes of the 40-byte signature
    /// hash.
    pub fn compute_sig_hash(&self) -> Result<H256, FrameHashError> {
        Ok(self.compute_sig_hash_40()?.sig_hash())
    }

    /// EIP-8141 `compute_tx_hash`: the identifying hash of a frame transaction is
    /// its 32-byte canonical signature hash, so transactions that differ only in
    /// proofs of the same length share it. JSON-RPC, receipts and logs use it; the
    /// network tracks a transaction by its [`Self::try_payload_hash`] instead.
    pub fn compute_tx_hash(&self) -> Result<H256, FrameHashError> {
        self.compute_sig_hash()
    }

    /// `hash_tree_root(ssz_transaction(tx))` (EIP-8141 §Merkleization): the root of
    /// the payload and of the proofs, which commits to every proof byte. The
    /// transaction trie holds it after the type byte.
    pub fn tx_ssz_root(&self) -> Result<SszRoot, FrameHashError> {
        frame_ssz::frame_tx_root(self)
    }

    /// The value the transaction trie holds for the transaction:
    /// `FRAME_TX_TYPE || tx_ssz_root`, 41 bytes, in place of its typed encoding.
    pub fn trie_value(&self) -> Result<[u8; FRAME_TX_TRIE_VALUE_LENGTH], FrameHashError> {
        let root = self.tx_ssz_root()?;
        let mut value = [0u8; FRAME_TX_TRIE_VALUE_LENGTH];
        for (dst, src) in value
            .iter_mut()
            .zip(std::iter::once(&(TxType::Frame as u8)).chain(root.iter()))
        {
            *dst = *src;
        }
        Ok(value)
    }

    /// EIP-8141 payload hash: the first 32 bytes of [`Self::tx_ssz_root`], which
    /// identifies the transaction with its proofs. Two transactions that differ
    /// only in a proof of the same length have the same transaction hash and
    /// different payload hashes, so peers announce, request, relay and track a
    /// frame transaction by this hash. It is computed from the transaction itself,
    /// never from a pooled wrapper or blob sidecar.
    pub fn try_payload_hash(&self) -> Result<H256, FrameHashError> {
        let root = self.tx_ssz_root()?;
        let mut hash = [0u8; 32];
        for (dst, src) in hash.iter_mut().zip(root.iter()) {
            *dst = *src;
        }
        Ok(H256(hash))
    }

    /// The hash peers track the transaction by, its payload hash (see
    /// [`Self::try_payload_hash`]), or, for a transaction without EIP-8141 hashes,
    /// which static validation rejects, the Keccak-256 hash of its typed encoding,
    /// which names no transaction (see [`Transaction::payload_hash`]).
    pub fn payload_hash(&self, crypto: &dyn Crypto) -> H256 {
        self.try_payload_hash().unwrap_or_else(|_| {
            let mut typed = vec![TxType::Frame as u8];
            self.encode(&mut typed);
            H256(crypto.keccak256(&typed))
        })
    }

    /// Whether the transaction has EIP-8141 tree hashes: every proof frame opens
    /// with a well-formed claim and has a proof shorter than `2**32` bytes, and
    /// both fee fields are below `2**128`, the bound of their SSZ `uint128`. It
    /// checks without hashing. Decoding and static validation both reject a malformed
    /// claim and a wider fee, so only a transaction built or edited in memory lacks the
    /// hashes, and the check keeps it from being hashed, pooled or relayed.
    pub fn check_hashable(&self) -> Result<(), FrameHashError> {
        self.check_claims()?;
        let fee_bound = U256::from(u128::MAX);
        if self.max_fee > fee_bound {
            return Err(FrameHashError::MaxFeeTooLarge);
        }
        if self.max_priority_fee_per_gas > fee_bound {
            return Err(FrameHashError::MaxPriorityFeeTooLarge);
        }
        Ok(())
    }

    /// Whether every proof frame opens with a well-formed claim and has a proof
    /// shorter than `2**32` bytes. Decoding rejects a transaction where one does
    /// not.
    pub fn check_claims(&self) -> Result<(), ProofClaimError> {
        for frame in self.frames.iter().filter(|frame| frame.is_proof()) {
            frame.proof_parts()?;
        }
        Ok(())
    }

    /// Replace the proof of the proof frame at `frame_index`, keeping its claim.
    /// A proof of the same length keeps the signature hash and the transaction
    /// hash and changes the payload hash; one of another length changes all
    /// three. Fails, changing nothing, unless that frame is a proof frame with a
    /// well-formed claim and the new proof is shorter than `2**32` bytes.
    pub fn replace_proof(
        &mut self,
        frame_index: usize,
        proof: &[u8],
    ) -> Result<(), ProofClaimError> {
        let frame = self
            .frames
            .get_mut(frame_index)
            .filter(|frame| frame.is_proof())
            .ok_or(ProofClaimError::NotAProofFrame)?;
        committed_proof_length(proof.len())?;
        let data = [frame.proof_parts()?.claim, proof].concat();
        frame.data = Bytes::from(data);
        Ok(())
    }

    /// Number of proof frames. Static validation makes them the first frames.
    pub fn proof_frame_count(&self) -> usize {
        self.frames.iter().take_while(|f| f.is_proof()).count()
    }

    /// Σ(`limits.execution`) over the proof frames: what verifying the
    /// transaction's claims is charged, and what it counts toward
    /// `MAX_VERIFY_GAS`.
    pub fn proof_frames_gas(&self) -> u64 {
        self.frames
            .iter()
            .filter(|f| f.is_proof())
            .fold(0u64, |acc, f| acc.saturating_add(f.gas_limit))
    }

    /// EIP-8141 `HASCLAIM` after the query's own resolution: whether some proof
    /// frame whose target, left-padded to 32 bytes, equals `verifier`
    /// proves `resolved_claim`, its own claim resolved against `sig_hash` byte for
    /// byte. The verifier is compared as a whole word, so one with any of its
    /// upper 12 bytes set matches nothing. The result depends only on the set of
    /// claims, not on their order, count or proofs.
    pub fn proves_claim(
        &self,
        sig_hash: &SigHash40,
        verifier: H256,
        resolved_claim: &[u8],
    ) -> bool {
        self.frames.iter().filter(|f| f.is_proof()).any(|frame| {
            H256::from(frame.target) == verifier
                && frame
                    .proof_parts()
                    .is_ok_and(|parts| *parts.resolve(sig_hash) == *resolved_claim)
        })
    }

    /// EIP-8141 `proves_key`: whether a proof frame whose target is `verifier`
    /// proves `key` over the signature hash, that is, the claim
    /// `[len(key), m] || key || sig_hash_40[:m]` for `m` of 32 or 40. The verifier
    /// decides which of the two lengths it accepts.
    pub fn proves_key(&self, sig_hash: &SigHash40, verifier: Address, key: &[u8]) -> bool {
        let Ok(key_length) = u8::try_from(key.len()) else {
            return false;
        };
        let claims: Vec<Vec<u8>> = [32u8, SIG_HASH_40_LENGTH as u8]
            .into_iter()
            .filter_map(|m| {
                let hash = sig_hash.of_length(usize::from(m))?;
                Some([&[key_length, m][..], key, hash].concat())
            })
            .collect();
        self.frames
            .iter()
            .filter(|f| f.is_proof() && f.target == verifier)
            .any(|frame| {
                frame.proof_parts().is_ok_and(|parts| {
                    let resolved = parts.resolve(sig_hash);
                    claims.iter().any(|claim| *claim == *resolved)
                })
            })
    }

    /// Iterate the data priced by its content: each frame's `data`, except that a
    /// proof frame contributes only its claim. Its proof is priced by length alone
    /// (see [`Self::proof_bytes`]). The RLP framing and the remaining scalar
    /// fields are not included. A proof frame without a well-formed claim, which
    /// static validation rejects, is priced as plain data.
    fn data_fields(&self) -> impl Iterator<Item = &[u8]> {
        self.frames.iter().map(|f| {
            if f.is_proof() {
                f.proof_parts().map_or(f.data.as_ref(), |parts| parts.claim)
            } else {
                f.data.as_ref()
            }
        })
    }

    /// Total length of the proofs of the proof frames. EIP-8141's canonical
    /// signature hash commits only to their length, so the intrinsic cost prices
    /// them as if all non-zero: the payer's charge then depends only on what the
    /// signature hash covers.
    fn proof_bytes(&self) -> u64 {
        self.frames
            .iter()
            .filter(|f| f.is_proof())
            .fold(0u64, |acc, f| {
                let proof_length = f.proof_parts().map_or(0, |parts| parts.proof.len());
                acc.saturating_add(proof_length as u64)
            })
    }

    /// EIP-7623 calldata cost over the frame data: 4 gas per zero byte, 16 per
    /// non-zero byte, and 16 per byte of a proof whatever its value.
    pub fn data_cost(&self) -> u64 {
        self.data_fields()
            .flatten()
            .fold(0u64, |acc, byte| {
                acc.saturating_add(if *byte == 0 { 4 } else { 16 })
            })
            .saturating_add(self.proof_bytes().saturating_mul(16))
    }

    /// The length of every frame's RLP encoding as the transaction payload carries
    /// it, proof bytes included. Blob versioned hashes are not frame bytes, so they
    /// are not counted.
    pub fn content_bytes(&self) -> u64 {
        self.frames
            .iter()
            .fold(0u64, |acc, frame| acc.saturating_add(frame.length() as u64))
    }

    /// The data-independent part of `frame_tx_intrinsic_gas`: the intrinsic cost,
    /// the per-frame cost and value transfers. The calldata floor shares only the
    /// intrinsic cost, since the per-frame and value transfer costs price work,
    /// not bytes.
    pub fn mandatory_gas(&self) -> u64 {
        FRAME_TX_INTRINSIC_COST
            .saturating_add((self.frames.len() as u64).saturating_mul(FRAME_TX_PER_FRAME_COST))
            .saturating_add(self.value_transfer_gas())
    }

    /// EIP-2780's `TX_VALUE_COST` per frame that moves value to a target other than
    /// `tx.sender`. A frame paying the sender moves nothing between accounts, so it
    /// is not a transfer to charge for.
    pub fn value_transfer_gas(&self) -> u64 {
        self.frames.iter().fold(0u64, |acc, frame| {
            let moves_value = !frame.value.is_zero() && frame.target != self.sender;
            if moves_value {
                acc.saturating_add(TX_VALUE_COST)
            } else {
                acc
            }
        })
    }

    /// EIP-8141 `frame_tx_intrinsic_gas`: mandatory costs plus the data cost.
    pub fn intrinsic_gas(&self) -> u64 {
        self.mandatory_gas().saturating_add(self.data_cost())
    }

    /// EIP-8141 `standard_gas_limit`: the intrinsic gas plus the frames' total gas
    /// budget across **both** dimensions.
    pub fn standard_gas_limit(&self) -> u64 {
        self.intrinsic_gas().saturating_add(self.total_frame_gas())
    }

    /// Σ(`limits.execution` + `limits.state`) over every frame.
    pub fn total_frame_gas(&self) -> u64 {
        self.frames.iter().fold(0u64, |acc, f| {
            acc.saturating_add(f.gas_limit)
                .saturating_add(f.state_gas_limit)
        })
    }

    /// Σ(`limits.execution`) over every frame -- the execution half only, which is
    /// what the EIP-7825 transaction cap is measured against.
    pub fn total_frame_execution_gas(&self) -> u64 {
        self.frames
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.gas_limit))
    }

    /// EIP-8141 `calldata_floor_gas`: the intrinsic cost plus every frame's
    /// [`Frame::floor_gas`], the least the transaction pays for its execution
    /// dimension whatever execution consumes.
    pub fn calldata_floor_total(&self) -> u64 {
        self.frames
            .iter()
            .fold(FRAME_TX_INTRINSIC_COST, |acc, frame| {
                acc.saturating_add(frame.floor_gas())
            })
    }

    /// EIP-8141 execution reservation: `max(frame_tx_intrinsic_gas +
    /// Σ limits.execution, calldata_floor_gas)`, the execution gas the transaction
    /// reserves from the block and the quantity the EIP-7825 cap bounds.
    pub fn execution_reservation(&self) -> u64 {
        self.intrinsic_gas()
            .saturating_add(self.total_frame_execution_gas())
            .max(self.calldata_floor_total())
    }

    /// EIP-8141 `max_gas = max(standard_gas_limit, calldata_floor_gas +
    /// Σ limits.state)`: the quantity `max_cost` is charged over.
    pub fn max_gas(&self) -> u64 {
        let floor_side = self
            .calldata_floor_total()
            .saturating_add(self.total_frame_state_gas());
        self.standard_gas_limit().max(floor_side)
    }

    /// EIP-8141 `blob_gas`: `GAS_PER_BLOB` per blob versioned hash.
    pub fn blob_gas(&self) -> u64 {
        (self.blob_versioned_hashes.len() as u64)
            .saturating_mul(u64::from(crate::constants::GAS_PER_BLOB))
    }

    /// `max_fee / max_gas`: the most the budget can pay per unit of gas, at a zero
    /// blob base fee. It stands in where a per-gas fee cap is expected, such as the
    /// gas price shapes RPC reports; consensus never uses it.
    pub fn max_fee_per_gas_share(&self) -> U256 {
        // `max_gas` is never zero: it includes the fixed intrinsic cost.
        self.max_fee / U256::from(self.max_gas())
    }

    /// EIP-8141 fee budget at an including block's base fees. `None` when
    /// `max_fee` is below `required_max_fee`, the worst-case base-fee charge
    /// (`max_gas` at the base fee plus the blob gas at the blob base fee): the
    /// transaction is then invalid in that block. The arithmetic is exact, so a
    /// requirement past 2**256 is one no `max_fee` can meet.
    pub fn fee_budget(
        &self,
        base_fee_per_gas: U256,
        blob_base_fee: U256,
    ) -> Option<FrameFeeBudget> {
        let max_gas = U256::from(self.max_gas());
        let required_max_fee = max_gas
            .checked_mul(base_fee_per_gas)?
            .checked_add(U256::from(self.blob_gas()).checked_mul(blob_base_fee)?)?;
        let budget_left = self.max_fee.checked_sub(required_max_fee)?;
        // `max_priority_fee_per_gas * max_gas` may exceed 2**256; whatever it is,
        // the budget left caps it, so saturating cannot change the minimum.
        let max_priority_fee = self
            .max_priority_fee_per_gas
            .saturating_mul(max_gas)
            .min(budget_left);
        Some(FrameFeeBudget {
            max_cost: required_max_fee + max_priority_fee,
            // `max_gas` is never zero: it includes the fixed intrinsic cost.
            gas_price: base_fee_per_gas + max_priority_fee / max_gas,
        })
    }

    /// Σ(`limits.state`) over every frame.
    pub fn total_frame_state_gas(&self) -> u64 {
        self.frames
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.state_gas_limit))
    }

    /// The expiry deadline (8-byte big-endian) of this transaction's expiry
    /// verifier frame, if one exists with well-formed data.
    pub fn expiry_deadline(&self) -> Option<u64> {
        self.frames
            .iter()
            .find(|f| f.is_expiry_verifier())
            .and_then(|f| {
                let bytes: [u8; FRAME_TX_EXPIRY_DATA_LENGTH] = f.data.as_ref().try_into().ok()?;
                Some(u64::from_be_bytes(bytes))
            })
    }

    /// Validate the static constraints of EIP-8141, the checks that need no
    /// state: the reserved nonce keys, the nonce and fee bounds, the blob hashes,
    /// the frame count, each frame's mode, flags and value, the proof and expiry
    /// verifier frames ([`Self::validate_frame_structure`]), and then the two
    /// transaction gas caps ([`Self::validate_gas_cap`]). Returns an error string
    /// if the transaction is invalid.
    pub fn validate_static_constraints(&self) -> Result<(), String> {
        self.validate_frame_structure()?;
        self.validate_gas_cap()
    }

    /// The transaction gas caps of EIP-8141 §Constraints. `max_execution_gas`, the
    /// intrinsic cost plus the frames' execution budgets or the calldata floor if
    /// that is higher, is at most EIP-7825's `TX_MAX_GAS_LIMIT`; `max_gas`, that
    /// plus the frames' state budgets, is at most EIP-8037's
    /// `TX_MAX_TOTAL_GAS_LIMIT`. Both are summed in 128 bits, so no budget, however
    /// large, can wrap a sum back under its cap.
    pub fn validate_gas_cap(&self) -> Result<(), String> {
        let total = |budget: fn(&Frame) -> u64| {
            self.frames.iter().fold(0u128, |acc, frame| {
                acc.saturating_add(u128::from(budget(frame)))
            })
        };
        let max_execution_gas = u128::from(self.intrinsic_gas())
            .saturating_add(total(|frame| frame.gas_limit))
            .max(u128::from(self.calldata_floor_total()));
        if max_execution_gas > u128::from(FRAME_TX_MAX_GAS_LIMIT) {
            return Err(format!(
                "execution gas {max_execution_gas} exceeds TX_MAX_GAS_LIMIT ({FRAME_TX_MAX_GAS_LIMIT})"
            ));
        }
        let max_gas = max_execution_gas.saturating_add(total(|frame| frame.state_gas_limit));
        if max_gas > u128::from(FRAME_TX_MAX_TOTAL_GAS_LIMIT) {
            return Err(format!(
                "total gas {max_gas} exceeds TX_MAX_TOTAL_GAS_LIMIT ({FRAME_TX_MAX_TOTAL_GAS_LIMIT})"
            ));
        }
        Ok(())
    }

    /// Every static constraint but the gas caps, in the order the execution specs
    /// check them.
    pub fn validate_frame_structure(&self) -> Result<(), String> {
        if !self.nonce_keys.is_empty() {
            return Err("nonce_keys must be empty".to_string());
        }
        if self.nonce == u64::MAX {
            return Err("nonce must be below 2**64 - 1".to_string());
        }
        // Both fee fields are below 2**128. The decoder rejects a wider one, so this
        // is for a transaction built in memory.
        let fee_bound = U256::from(u128::MAX);
        if self.max_fee > fee_bound {
            return Err("max_fee must be below 2**128".to_string());
        }
        if self.max_priority_fee_per_gas > fee_bound {
            return Err("max_priority_fee_per_gas must be below 2**128".to_string());
        }
        if self.blob_versioned_hashes.len() > FRAME_TX_MAX_BLOB_COUNT {
            return Err(format!(
                "Blob count must be at most {FRAME_TX_MAX_BLOB_COUNT} (got {})",
                self.blob_versioned_hashes.len()
            ));
        }
        // Per EIP-8141, every versioned hash must carry the EIP-4844 KZG version
        // byte. Blob gas is paid from the `max_fee` budget, so there is no blob fee
        // field to constrain.
        for (i, hash) in self.blob_versioned_hashes.iter().enumerate() {
            if hash.0.first() != Some(&VERSIONED_HASH_VERSION_KZG) {
                return Err(format!("Blob versioned hash {i}: wrong version byte"));
            }
        }
        if self.frames.is_empty() || self.frames.len() > FRAME_TX_MAX_FRAMES {
            return Err(format!(
                "Frame count must be between 1 and {FRAME_TX_MAX_FRAMES}"
            ));
        }
        let mut expiry_frame_count: usize = 0;
        for (i, frame) in self.frames.iter().enumerate() {
            if FrameMode::from_u8(frame.mode).is_none() {
                return Err(format!(
                    "Frame {i}: undefined execution mode {}",
                    frame.mode
                ));
            }
            // A proof frame sets no flags; every other frame may set the approval
            // scope and the atomic batch flag. Bits 3-7 are reserved, valid with no
            // mode.
            let valid_flags = if frame.is_proof() {
                0
            } else {
                APPROVE_EXECUTION_AND_PAYMENT | ATOMIC_BATCH_FLAG
            };
            if frame.flags & !valid_flags != 0 {
                return Err(format!(
                    "Frame {i}: invalid flags for its mode (flags={:#04x})",
                    frame.flags
                ));
            }
            // Only SENDER frames may carry a non-zero value.
            if frame.mode != FrameMode::Sender as u8 && !frame.value.is_zero() {
                return Err(format!(
                    "Frame {i}: non-zero value only allowed in SENDER mode (mode={}, value={})",
                    frame.mode, frame.value
                ));
            }
            if frame.is_proof() {
                // Proof frames lead the frame list, so every claim is verified
                // before any other frame executes.
                let leads = i
                    .checked_sub(1)
                    .and_then(|prev| self.frames.get(prev))
                    .is_none_or(Frame::is_proof);
                if !leads {
                    return Err(format!(
                        "Frame {i}: proof frames must precede every other frame"
                    ));
                }
                if frame.state_gas_limit != 0 {
                    return Err(format!(
                        "Frame {i}: proof frame must have state_gas_limit == 0 (got {})",
                        frame.state_gas_limit
                    ));
                }
                // EIP-8141 `claim_length`, checked before anything hashes the claim.
                if let Err(err) = frame.proof_parts() {
                    return Err(format!("Frame {i}: proof frame claim: {err}"));
                }
            }
            // Approval of execution is only allowed when the frame's target is
            // `tx.sender`.
            if frame.flags & APPROVE_EXECUTION != 0 && frame.target != self.sender {
                return Err(format!(
                    "Frame {i}: APPROVE_EXECUTION requires the target to be tx.sender"
                ));
            }
            // The atomic batch flag is only valid on a non-VERIFY frame, requires a
            // subsequent frame to batch with, and that frame must be non-VERIFY
            // too: batches never contain VERIFY frames.
            if frame.is_atomic_batch() {
                if frame.mode == FrameMode::Verify as u8 {
                    return Err(format!("Frame {i}: atomic batch flag on a VERIFY frame"));
                }
                match self.frames.get(i.saturating_add(1)) {
                    None => return Err(format!("Frame {i}: atomic batch flag on last frame")),
                    Some(next) if next.mode == FrameMode::Verify as u8 => {
                        return Err(format!(
                            "Frame {i}: atomic batch flag followed by a VERIFY frame"
                        ));
                    }
                    Some(_) => {}
                }
            }
            // Approval scope is disallowed on every frame of an atomic batch,
            // including its terminating frame -- a frame belongs to a batch when it
            // or its predecessor carries the flag. This keeps the approval context
            // constant across a batch, so unrolling one can never withdraw an
            // execution approval later SENDER frames rely on, nor make whether the
            // transaction sets a payer depend on a batch outcome.
            let predecessor_batches = i
                .checked_sub(1)
                .and_then(|prev| self.frames.get(prev))
                .is_some_and(|prev| prev.is_atomic_batch());
            if (frame.is_atomic_batch() || predecessor_batches)
                && frame.flags & APPROVE_EXECUTION_AND_PAYMENT != 0
            {
                return Err(format!(
                    "Frame {i}: approval scope on an atomic-batch frame (flags={:#04x})",
                    frame.flags
                ));
            }
            // Expiry verifier frames: VERIFY frames targeting EXPIRY_VERIFIER must
            // have no flags, no value, no state budget and exactly
            // EXPIRY_DATA_LENGTH bytes of data; at most one per transaction.
            if frame.is_expiry_verifier() {
                expiry_frame_count = expiry_frame_count.saturating_add(1);
                if expiry_frame_count > 1 {
                    return Err(format!("Frame {i}: more than one expiry verifier frame"));
                }
                if frame.flags != 0 {
                    return Err(format!(
                        "Frame {i}: expiry verifier frame must have flags == 0"
                    ));
                }
                if frame.state_gas_limit != 0 {
                    return Err(format!(
                        "Frame {i}: expiry verifier frame must have state_gas_limit == 0 (got {})",
                        frame.state_gas_limit
                    ));
                }
                if frame.data.len() != FRAME_TX_EXPIRY_DATA_LENGTH {
                    return Err(format!(
                        "Frame {i}: expiry verifier frame data must be {FRAME_TX_EXPIRY_DATA_LENGTH} bytes"
                    ));
                }
            }
        }
        Ok(())
    }

    /// The validation prefix the public mempool admits (EIP-8141 §Mempool,
    /// Structural Rules): zero or more proof frames, each targeting a protocol
    /// verifier explicitly, then optionally one expiry verifier frame, then one
    /// `VERIFY` frame with `flags == APPROVE_EXECUTION_AND_PAYMENT` whose target is
    /// `tx.sender`. No `VERIFY` frame may
    /// follow it, and the prefix, its proof and expiry frames included, declares at
    /// most `MAX_VERIFY_GAS` of execution gas and `MAX_VERIFY_STATE_GAS` of state
    /// gas between its frames. The sender's `VERIFY` frame is the only one that can
    /// set the payer, so the sender pays for every transaction the pool admits.
    ///
    /// These are mempool policy, never block validity: a transaction outside them
    /// may still be valid in a block. Static validity is checked separately, so a
    /// proof frame here already leads the frame list.
    pub fn validation_prefix(&self) -> Result<ValidationPrefix, FrameValidationError> {
        let mut index = 0;
        // Proof frames, each at a protocol verifier.
        while let Some(frame) = self.frames.get(index).filter(|frame| frame.is_proof()) {
            if !is_protocol_verifier(&frame.target) {
                return Err(FrameValidationError::ProofFrameNotProtocolVerifier {
                    frame_index: index,
                });
            }
            index = index.saturating_add(1);
        }
        // An optional expiry verifier frame.
        let expiry_index = self
            .frames
            .get(index)
            .filter(|frame| frame.is_expiry_verifier())
            .map(|_| index);
        if expiry_index.is_some() {
            index = index.saturating_add(1);
        }
        // The sender's VERIFY frame, approving execution and payment at once.
        let frame = self
            .frames
            .get(index)
            .ok_or(FrameValidationError::MissingSenderVerify)?;
        if frame.execution_mode() != FrameMode::Verify {
            return Err(FrameValidationError::UnexpectedPrefixFrame { frame_index: index });
        }
        if frame.flags != APPROVE_EXECUTION_AND_PAYMENT {
            return Err(FrameValidationError::VerifyFlagsNotExecutionAndPayment {
                frame_index: index,
                flags: frame.flags,
            });
        }
        if frame.target != self.sender {
            return Err(FrameValidationError::VerifyTargetNotSender { frame_index: index });
        }
        let verify_index = index;
        // No VERIFY frame after the prefix: a failing one would invalidate the
        // transaction on state the prefix simulation never looks at.
        if let Some((frame_index, _)) = self
            .frames
            .iter()
            .enumerate()
            .skip(verify_index.saturating_add(1))
            .find(|(_, frame)| frame.execution_mode() == FrameMode::Verify)
        {
            return Err(FrameValidationError::VerifyFrameAfterPrefix { frame_index });
        }
        // The declared budgets of every prefix frame, proof and expiry frames
        // included; intrinsic gas does not count.
        let prefix = self.frames.get(..=verify_index).unwrap_or_default();
        let verify_gas = prefix
            .iter()
            .fold(0u64, |acc, frame| acc.saturating_add(frame.gas_limit));
        if verify_gas > FRAME_TX_MAX_VERIFY_GAS {
            return Err(FrameValidationError::VerifyGasBudgetExceeded {
                actual: verify_gas,
                limit: FRAME_TX_MAX_VERIFY_GAS,
            });
        }
        let verify_state_gas = prefix
            .iter()
            .fold(0u64, |acc, frame| acc.saturating_add(frame.state_gas_limit));
        if verify_state_gas > FRAME_TX_MAX_VERIFY_STATE_GAS {
            return Err(FrameValidationError::VerifyStateBudgetExceeded {
                actual: verify_state_gas,
                limit: FRAME_TX_MAX_VERIFY_STATE_GAS,
            });
        }
        Ok(ValidationPrefix {
            verify_index,
            expiry_index,
        })
    }
}

/// The validation prefix of a frame transaction the public mempool admits (see
/// [`FrameTransaction::validation_prefix`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationPrefix {
    /// Index of the sender's `VERIFY` frame, the last frame of the prefix.
    pub verify_index: usize,
    /// Index of the expiry verifier frame, if the prefix has one.
    pub expiry_index: Option<usize>,
}

/// Why a frame transaction's validation prefix is outside the public mempool's
/// structural rules (see [`FrameTransaction::validation_prefix`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameValidationError {
    #[error("frame {frame_index}: proof frame does not target a protocol verifier")]
    ProofFrameNotProtocolVerifier { frame_index: usize },
    #[error("no VERIFY frame of the sender ends the validation prefix")]
    MissingSenderVerify,
    #[error("frame {frame_index}: expected the sender's VERIFY frame")]
    UnexpectedPrefixFrame { frame_index: usize },
    #[error(
        "frame {frame_index}: sender's VERIFY frame has flags {flags:#04x}, expected APPROVE_EXECUTION_AND_PAYMENT"
    )]
    VerifyFlagsNotExecutionAndPayment { frame_index: usize, flags: u8 },
    #[error("frame {frame_index}: VERIFY frame target is not tx.sender")]
    VerifyTargetNotSender { frame_index: usize },
    #[error("frame {frame_index}: VERIFY frame follows the validation prefix")]
    VerifyFrameAfterPrefix { frame_index: usize },
    #[error("prefix gas budget exceeded: {actual} > {limit} (MAX_VERIFY_GAS)")]
    VerifyGasBudgetExceeded { actual: u64, limit: u64 },
    #[error("prefix state gas budget exceeded: {actual} > {limit} (MAX_VERIFY_STATE_GAS)")]
    VerifyStateBudgetExceeded { actual: u64, limit: u64 },
}

impl RLPEncode for FrameTransaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce_keys)
            .encode_field(&self.nonce)
            .encode_field(&self.sender)
            .encode_field(&self.frames)
            .encode_field(&(self.max_fee, self.max_priority_fee_per_gas))
            .encode_field(&self.blob_versioned_hashes)
            .finish();
    }
}

impl RLPDecode for FrameTransaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(FrameTransaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        // `nonce_keys` is a reserved RLP list of integers below 2**256, which static
        // validation requires to be empty.
        let (nonce_keys, decoder) = decoder.decode_field("nonce_keys")?;
        // `nonce < 2**64`: a wider value is a malformed payload, rejected while
        // decoding like any other frame-transaction field too wide for its type.
        let (nonce, decoder) = decoder.decode_field("nonce")?;
        let (sender, decoder) = decoder.decode_field("sender")?;
        let (frames, decoder) = decoder.decode_field("frames")?;
        // Decode the nested `fees` list, `[max_fee, max_priority_fee_per_gas]`,
        // field by field rather than as one tuple. Each fee is below 2**128, so one
        // wider than 128 bits is rejected here, during decoding, and the field name is
        // the only thing that says *which* fee was rejected -- decoding the pair as a
        // unit reports `fees ...`, which cannot distinguish the two.
        let (fees_encoded, decoder) = decoder.get_encoded_item()?;
        let fees_decoder = Decoder::new(&fees_encoded)?;
        let (max_fee, fees_decoder) = decode_frame_fee(fees_decoder, "max_fee")?;
        let (max_priority_fee_per_gas, fees_decoder) =
            decode_frame_fee(fees_decoder, "max_priority_fee_per_gas")?;
        fees_decoder.finish()?;
        let (blob_versioned_hashes, decoder) = decoder.decode_field("blob_versioned_hashes")?;
        let tx = FrameTransaction {
            chain_id,
            nonce_keys,
            nonce,
            sender,
            frames,
            max_fee: U256::from(max_fee),
            max_priority_fee_per_gas: U256::from(max_priority_fee_per_gas),
            blob_versioned_hashes,
        };
        Ok((tx, decoder.finish()?))
    }
}

/// Decodes a fee of a frame transaction as a `u128` field, except that the error of an integer
/// of 2**128 or more says so. The decoder of integers reports it as `InvalidLength`, which is
/// also its error for an item that is missing or cut short, and only the first is a fee that
/// overflows: the others are malformed transactions.
fn decode_frame_fee<'a>(
    decoder: Decoder<'a>,
    field: &str,
) -> Result<(u128, Decoder<'a>), RLPDecodeError> {
    let field_error = |reason: &str| {
        RLPDecodeError::Custom(format!(
            "Error decoding field '{field}' of type u128: {reason}"
        ))
    };
    let (item, decoder) = decoder
        .get_encoded_item_ref()
        .map_err(|err| field_error(&err.to_string()))?;
    let fee = u128::decode(item).map_err(|err| match err {
        // The item is there in full, so the length at fault is the integer's. A list and a
        // leading zero have errors of their own.
        RLPDecodeError::InvalidLength => field_error("exceeds 128 bits"),
        err => field_error(&err.to_string()),
    })?;
    Ok((fee, decoder))
}

impl PayloadRLPEncode for FrameTransaction {
    fn encode_payload(&self, buf: &mut dyn bytes::BufMut) {
        buf.put_u8(TxType::Frame as u8);
        self.encode(buf);
    }
}

/// Canonical Transaction Encoding
/// Based on [EIP-2718]
/// Transactions can be encoded in the following formats:
/// A) `TransactionType || Transaction` (Where Transaction type is an 8-bit number between 0 and 0x7f, and Transaction is an rlp encoded transaction of type TransactionType)
/// B) `LegacyTransaction` (An rlp encoded LegacyTransaction)
mod canonic_encoding {
    use super::*;

    impl Transaction {
        /// Decodes a single transaction in canonical format
        /// Based on [EIP-2718]
        /// Transactions can be encoded in the following formats:
        /// A) `TransactionType || Transaction` (Where Transaction type is an 8-bit number between 0 and 0x7f, and Transaction is an rlp encoded transaction of type TransactionType)
        /// B) `LegacyTransaction` (An rlp encoded LegacyTransaction)
        pub fn decode_canonical(bytes: &[u8]) -> Result<Self, RLPDecodeError> {
            // Look at the first byte to check if it corresponds to a TransactionType
            match bytes.first() {
                // First byte is a valid TransactionType
                Some(tx_type) if *tx_type < 0x7f => {
                    // Decode tx based on type. `from_type_byte` is the single gate for valid
                    // envelope types: it rejects 0x00 (legacy is the bare-list branch below) and
                    // any unassigned type byte.
                    let tx_bytes = &bytes[1..];
                    match EnvelopeTxType::from_type_byte(*tx_type)? {
                        EnvelopeTxType::EIP2930 => EIP2930Transaction::decode(tx_bytes)
                            .map(Transaction::EIP2930Transaction),
                        EnvelopeTxType::EIP1559 => EIP1559Transaction::decode(tx_bytes)
                            .map(Transaction::EIP1559Transaction),
                        EnvelopeTxType::EIP4844 => EIP4844Transaction::decode(tx_bytes)
                            .map(Transaction::EIP4844Transaction),
                        EnvelopeTxType::EIP7702 => EIP7702Transaction::decode(tx_bytes)
                            .map(Transaction::EIP7702Transaction),
                        EnvelopeTxType::Frame => {
                            FrameTransaction::decode(tx_bytes).map(Transaction::FrameTransaction)
                        }
                        EnvelopeTxType::FeeToken => FeeTokenTransaction::decode(tx_bytes)
                            .map(Transaction::FeeTokenTransaction),
                        EnvelopeTxType::Privileged => PrivilegedL2Transaction::decode(tx_bytes)
                            .map(Transaction::PrivilegedL2Transaction),
                    }
                }
                // LegacyTransaction
                _ => LegacyTransaction::decode(bytes).map(Transaction::LegacyTransaction),
            }
        }

        /// Encodes a transaction in canonical format
        /// Based on [EIP-2718]
        /// Transactions can be encoded in the following formats:
        /// A) `TransactionType || Transaction` (Where Transaction type is an 8-bit number between 0 and 0x7f, and Transaction is an rlp encoded transaction of type TransactionType)
        /// B) `LegacyTransaction` (An rlp encoded LegacyTransaction)
        pub fn encode_canonical(&self, buf: &mut dyn bytes::BufMut) {
            match self {
                // Legacy transactions don't have a prefix
                Transaction::LegacyTransaction(_) => {}
                _ => buf.put_u8(self.tx_type() as u8),
            }
            match self {
                Transaction::LegacyTransaction(t) => t.encode(buf),
                Transaction::EIP2930Transaction(t) => t.encode(buf),
                Transaction::EIP1559Transaction(t) => t.encode(buf),
                Transaction::EIP4844Transaction(t) => t.encode(buf),
                Transaction::EIP7702Transaction(t) => t.encode(buf),
                Transaction::FeeTokenTransaction(t) => t.encode(buf),
                Transaction::PrivilegedL2Transaction(t) => t.encode(buf),
                Transaction::FrameTransaction(t) => t.encode(buf),
            };
        }

        /// Invokes `f` with the canonical (EIP-2718) encoded bytes of this transaction,
        /// borrowing the cached buffer without cloning for typed transactions.
        pub fn with_canonical_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
            if let Some(cell) = self.cached_canonical_cell() {
                let bytes = cell.get_or_init(|| {
                    let mut buf = Vec::new();
                    self.encode_canonical(&mut buf);
                    buf
                });
                return f(bytes.as_slice());
            }
            let mut buf = Vec::new();
            self.encode_canonical(&mut buf);
            f(buf.as_slice())
        }

        /// Encodes a transaction in canonical format into a newly created buffer
        /// Based on [EIP-2718]
        /// Transactions can be encoded in the following formats:
        /// A) `TransactionType || Transaction` (Where Transaction type is an 8-bit number between 0 and 0x7f, and Transaction is an rlp encoded transaction of type TransactionType)
        /// B) `LegacyTransaction` (An rlp encoded LegacyTransaction)
        pub fn encode_canonical_to_vec(&self) -> Vec<u8> {
            if let Some(cell) = self.cached_canonical_cell() {
                return cell
                    .get_or_init(|| {
                        let mut buf = Vec::new();
                        self.encode_canonical(&mut buf);
                        buf
                    })
                    .clone();
            }
            let mut buf = Vec::new();
            self.encode_canonical(&mut buf);
            buf
        }

        /// Canonical-encoded length without allocating a buffer. Counts the
        /// 1-byte type prefix for typed txs (EIP-2718) plus the inner RLP
        /// payload length. Use this when only the size is needed (e.g.
        /// admission-time size caps) to avoid `encode_canonical_to_vec().len()`.
        pub fn encode_canonical_len(&self) -> usize {
            let prefix_len = match self {
                Transaction::LegacyTransaction(_) => 0,
                _ => 1,
            };
            let inner_len = match self {
                Transaction::LegacyTransaction(t) => t.length(),
                Transaction::EIP2930Transaction(t) => t.length(),
                Transaction::EIP1559Transaction(t) => t.length(),
                Transaction::EIP4844Transaction(t) => t.length(),
                Transaction::EIP7702Transaction(t) => t.length(),
                Transaction::FeeTokenTransaction(t) => t.length(),
                Transaction::PrivilegedL2Transaction(t) => t.length(),
                Transaction::FrameTransaction(t) => t.length(),
            };
            prefix_len + inner_len
        }
    }

    impl P2PTransaction {
        pub fn tx_type(&self) -> TxType {
            match self {
                P2PTransaction::LegacyTransaction(_) => TxType::Legacy,
                P2PTransaction::EIP2930Transaction(_) => TxType::EIP2930,
                P2PTransaction::EIP1559Transaction(_) => TxType::EIP1559,
                P2PTransaction::EIP4844TransactionWithBlobs(_) => TxType::EIP4844,
                P2PTransaction::EIP7702Transaction(_) => TxType::EIP7702,
                P2PTransaction::FeeTokenTransaction(_) => TxType::FeeToken,
                P2PTransaction::FrameTransaction(_)
                | P2PTransaction::FrameTransactionWithBlobs(_) => TxType::Frame,
            }
        }

        pub fn encode_canonical(&self, buf: &mut dyn bytes::BufMut) {
            match self {
                // Legacy transactions don't have a prefix
                P2PTransaction::LegacyTransaction(_) => {}
                _ => buf.put_u8(self.tx_type() as u8),
            }
            match self {
                P2PTransaction::LegacyTransaction(t) => t.encode(buf),
                P2PTransaction::EIP2930Transaction(t) => t.encode(buf),
                P2PTransaction::EIP1559Transaction(t) => t.encode(buf),
                P2PTransaction::EIP4844TransactionWithBlobs(t) => t.encode(buf),
                P2PTransaction::EIP7702Transaction(t) => t.encode(buf),
                P2PTransaction::FeeTokenTransaction(t) => t.encode(buf),
                P2PTransaction::FrameTransaction(t) => t.encode(buf),
                P2PTransaction::FrameTransactionWithBlobs(t) => t.encode(buf),
            };
        }

        pub fn encode_canonical_to_vec(&self) -> Vec<u8> {
            let mut buf = Vec::new();
            self.encode_canonical(&mut buf);
            buf
        }

        /// Canonical encoded length without allocating (mirrors
        /// [`P2PTransaction::encode_canonical`]); equals
        /// `encode_canonical_to_vec().len()`. For the blob variant this includes
        /// the full sidecar, since `EIP4844TransactionWithBlobs` encodes it.
        pub fn encode_canonical_len(&self) -> usize {
            let prefix_len = match self {
                P2PTransaction::LegacyTransaction(_) => 0,
                _ => 1,
            };
            let inner_len = match self {
                P2PTransaction::LegacyTransaction(t) => t.length(),
                P2PTransaction::EIP2930Transaction(t) => t.length(),
                P2PTransaction::EIP1559Transaction(t) => t.length(),
                P2PTransaction::EIP4844TransactionWithBlobs(t) => t.length(),
                P2PTransaction::EIP7702Transaction(t) => t.length(),
                P2PTransaction::FeeTokenTransaction(t) => t.length(),
                P2PTransaction::FrameTransaction(t) => t.length(),
                P2PTransaction::FrameTransactionWithBlobs(t) => t.length(),
            };
            prefix_len + inner_len
        }

        /// The hash peers announce, request, deliver and track this transaction by
        /// (see [`Transaction::payload_hash`]): the payload hash of a frame
        /// transaction and the transaction hash of every other type. Fails for a
        /// frame transaction without tree hashes, which has no payload hash and which
        /// static validation refuses, so a peer never tracks one by a stand-in.
        pub fn try_payload_hash(&self) -> Result<H256, FrameHashError> {
            Ok(match self {
                P2PTransaction::LegacyTransaction(t) => {
                    Transaction::LegacyTransaction(t.clone()).compute_hash(&NativeCrypto)
                }
                P2PTransaction::EIP2930Transaction(t) => {
                    Transaction::EIP2930Transaction(t.clone()).compute_hash(&NativeCrypto)
                }
                P2PTransaction::EIP1559Transaction(t) => {
                    Transaction::EIP1559Transaction(t.clone()).compute_hash(&NativeCrypto)
                }
                P2PTransaction::EIP4844TransactionWithBlobs(t) => {
                    Transaction::EIP4844Transaction(t.tx.clone()).compute_hash(&NativeCrypto)
                }
                P2PTransaction::EIP7702Transaction(t) => {
                    Transaction::EIP7702Transaction(t.clone()).compute_hash(&NativeCrypto)
                }
                P2PTransaction::FeeTokenTransaction(t) => {
                    Transaction::FeeTokenTransaction(t.clone()).compute_hash(&NativeCrypto)
                }
                // EIP-8141 §Networking: a frame transaction is tracked by its
                // payload hash, computed from the transaction itself, never from
                // its blob sidecar wrapper (see `Transaction::payload_hash`).
                P2PTransaction::FrameTransaction(t) => t.try_payload_hash()?,
                P2PTransaction::FrameTransactionWithBlobs(t) => t.tx.try_payload_hash()?,
            })
        }

        /// Whether the transaction has the hashes peers track it by: every type does but
        /// a frame transaction without tree hashes (see
        /// [`FrameTransaction::check_hashable`]). It checks without hashing.
        pub fn check_hashable(&self) -> Result<(), FrameHashError> {
            match self {
                P2PTransaction::FrameTransaction(t) => t.check_hashable(),
                P2PTransaction::FrameTransactionWithBlobs(t) => t.tx.check_hashable(),
                _ => Ok(()),
            }
        }
    }
}

// Serialization
// This is used for RPC messaging and passing data into a RISC-V zkVM

mod serde_impl {
    use ethereum_types::H160;
    use serde::Deserialize;
    use serde::{Deserializer, de::Error};
    use serde_json::Value;
    use std::{collections::HashMap, str::FromStr};

    #[cfg(feature = "c-kzg")]
    use crate::types::BYTES_PER_BLOB;
    use crate::types::{AccessListItem, AuthorizationTuple, BlobsBundleError};

    use super::*;

    impl Serialize for TxKind {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            match self {
                TxKind::Call(address) => serializer.serialize_str(&format!("{address:#x}")),
                TxKind::Create => serializer.serialize_none(),
            }
        }
    }

    impl<'de> Deserialize<'de> for TxKind {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let str_option = Option::<String>::deserialize(deserializer)?;
            match str_option {
                Some(str) if !str.is_empty() => Ok(TxKind::Call(
                    Address::from_str(str.trim_start_matches("0x")).map_err(|_| {
                        serde::de::Error::custom(format!("Failed to deserialize hex value {str}"))
                    })?,
                )),
                _ => Ok(TxKind::Create),
            }
        }
    }

    impl Serialize for TxType {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            serializer.serialize_str(&format!("{:#x}", *self as u8))
        }
    }

    impl<'de> Deserialize<'de> for TxType {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let str = String::deserialize(deserializer)?;
            let tx_num = u8::from_str_radix(str.trim_start_matches("0x"), 16).map_err(|_| {
                serde::de::Error::custom(format!("Failed to deserialize hex value {str}"))
            })?;
            TxType::from_u8(tx_num).ok_or_else(|| {
                serde::de::Error::custom(format!("Invalid transaction type {tx_num}"))
            })
        }
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    #[serde(rename_all = "camelCase")]
    pub struct AccessListEntry {
        pub address: Address,
        pub storage_keys: Vec<H256>,
    }

    impl From<&AccessListItem> for AccessListEntry {
        fn from(value: &AccessListItem) -> AccessListEntry {
            AccessListEntry {
                address: value.0,
                storage_keys: value.1.clone(),
            }
        }
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    #[serde(rename_all = "camelCase")]
    pub struct AuthorizationTupleEntry {
        pub chain_id: U256,
        pub address: Address,
        #[serde(default, with = "crate::serde_utils::u64::hex_str")]
        pub nonce: u64,
        pub y_parity: U256,
        pub r: U256,
        pub s: U256,
    }

    impl From<&AuthorizationTuple> for AuthorizationTupleEntry {
        fn from(value: &AuthorizationTuple) -> AuthorizationTupleEntry {
            AuthorizationTupleEntry {
                chain_id: value.chain_id,
                address: value.address,
                nonce: value.nonce,
                y_parity: value.y_parity,
                r: value.r_signature,
                s: value.s_signature,
            }
        }
    }

    impl From<AuthorizationTupleEntry> for AuthorizationTuple {
        fn from(entry: AuthorizationTupleEntry) -> AuthorizationTuple {
            AuthorizationTuple {
                chain_id: entry.chain_id,
                address: entry.address,
                nonce: entry.nonce,
                y_parity: entry.y_parity,
                r_signature: entry.r,
                s_signature: entry.s,
            }
        }
    }

    /// JSON shape of an EIP-8141 frame, named as in the execution-apis frame
    /// transaction schema.
    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    #[serde(rename_all = "camelCase")]
    pub struct FrameEntry {
        #[serde(with = "crate::serde_utils::u8::hex_str")]
        pub mode: u8,
        #[serde(with = "crate::serde_utils::u8::hex_str")]
        pub flags: u8,
        /// The frame's 20-byte target, which every frame names.
        pub target: Address,
        #[serde(with = "crate::serde_utils::u64::hex_str")]
        pub execution_gas: u64,
        #[serde(with = "crate::serde_utils::u64::hex_str")]
        pub state_gas: u64,
        #[serde(
            serialize_with = "serialize_u256_hex",
            deserialize_with = "crate::serde_utils::u256::deser_hex_str"
        )]
        pub value: U256,
        #[serde(with = "crate::serde_utils::bytes")]
        pub data: Bytes,
    }

    fn serialize_u256_hex<S: serde::Serializer>(value: &U256, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{value:#x}"))
    }

    impl From<&Frame> for FrameEntry {
        fn from(value: &Frame) -> FrameEntry {
            FrameEntry {
                mode: value.mode,
                flags: value.flags,
                target: value.target,
                execution_gas: value.gas_limit,
                state_gas: value.state_gas_limit,
                value: value.value,
                data: value.data.clone(),
            }
        }
    }

    impl From<FrameEntry> for Frame {
        fn from(entry: FrameEntry) -> Frame {
            Frame {
                mode: entry.mode,
                flags: entry.flags,
                target: entry.target,
                gas_limit: entry.execution_gas,
                state_gas_limit: entry.state_gas,
                value: entry.value,
                data: entry.data,
            }
        }
    }

    impl Serialize for LegacyTransaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("LegacyTransaction", 11)?;
            struct_serializer.serialize_field("type", &TxType::Legacy)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field("gasPrice", &format!("{:#x}", self.gas_price))?;
            struct_serializer.serialize_field(
                "chainId",
                &format!("{:#x}", derive_legacy_chain_id(self.v).unwrap_or_default()),
            )?;
            struct_serializer.serialize_field("v", &self.v)?;
            struct_serializer.serialize_field("r", &self.r)?;
            struct_serializer.serialize_field("s", &self.s)?;
            struct_serializer.end()
        }
    }

    impl Serialize for EIP2930Transaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("Eip2930Transaction", 12)?;
            struct_serializer.serialize_field("type", &TxType::EIP2930)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas_limit))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field("gasPrice", &format!("{:#x}", self.gas_price))?;
            struct_serializer.serialize_field(
                "accessList",
                &self
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity))?;
            struct_serializer.serialize_field("v", &format!("{:#x}", self.signature_y_parity))?; // added to match Hive tests
            struct_serializer.serialize_field("r", &self.signature_r)?;
            struct_serializer.serialize_field("s", &self.signature_s)?;
            struct_serializer.end()
        }
    }

    impl Serialize for EIP1559Transaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.serialize_with_gas_price(U256::from(self.max_fee_per_gas), serializer)
        }
    }

    impl EIP1559Transaction {
        /// Serializes the transaction with `gas_price` as its `gasPrice`: its fee cap while
        /// it is in no block, which is what its [`Serialize`] gives, and what it pays per gas
        /// in the block that includes it.
        pub fn serialize_with_gas_price<S>(
            &self,
            gas_price: U256,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("Eip1559Transaction", 15)?;
            struct_serializer.serialize_field("type", &TxType::EIP1559)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas_limit))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field(
                "maxPriorityFeePerGas",
                &format!("{:#x}", self.max_priority_fee_per_gas),
            )?;
            struct_serializer
                .serialize_field("maxFeePerGas", &format!("{:#x}", self.max_fee_per_gas))?;
            struct_serializer.serialize_field("gasPrice", &format!("{gas_price:#x}"))?;
            struct_serializer.serialize_field(
                "accessList",
                &self
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity))?;
            struct_serializer.serialize_field("v", &format!("{:#x}", self.signature_y_parity))?; // added to match Hive tests
            struct_serializer.serialize_field("r", &self.signature_r)?;
            struct_serializer.serialize_field("s", &self.signature_s)?;
            struct_serializer.end()
        }
    }

    impl Serialize for EIP4844Transaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.serialize_with_gas_price(U256::from(self.max_fee_per_gas), serializer)
        }
    }

    impl EIP4844Transaction {
        /// Serializes the transaction with `gas_price` as its `gasPrice` (see
        /// [`EIP1559Transaction::serialize_with_gas_price`]).
        pub fn serialize_with_gas_price<S>(
            &self,
            gas_price: U256,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("Eip4844Transaction", 17)?;
            struct_serializer.serialize_field("type", &TxType::EIP4844)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field(
                "maxPriorityFeePerGas",
                &format!("{:#x}", self.max_priority_fee_per_gas),
            )?;
            struct_serializer
                .serialize_field("maxFeePerGas", &format!("{:#x}", self.max_fee_per_gas))?;
            struct_serializer.serialize_field("gasPrice", &format!("{gas_price:#x}"))?;
            struct_serializer.serialize_field(
                "maxFeePerBlobGas",
                &format!("{:#x}", self.max_fee_per_blob_gas),
            )?;
            struct_serializer.serialize_field(
                "accessList",
                &self
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer
                .serialize_field("blobVersionedHashes", &self.blob_versioned_hashes)?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity))?;
            struct_serializer.serialize_field("v", &format!("{:#x}", self.signature_y_parity))?; // added to match Hive tests
            struct_serializer.serialize_field("r", &self.signature_r)?;
            struct_serializer.serialize_field("s", &self.signature_s)?;
            struct_serializer.end()
        }
    }

    impl Serialize for EIP7702Transaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.serialize_with_gas_price(U256::from(self.max_fee_per_gas), serializer)
        }
    }

    impl EIP7702Transaction {
        /// Serializes the transaction with `gas_price` as its `gasPrice` (see
        /// [`EIP1559Transaction::serialize_with_gas_price`]).
        pub fn serialize_with_gas_price<S>(
            &self,
            gas_price: U256,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("Eip7702Transaction", 16)?;
            struct_serializer.serialize_field("type", &TxType::EIP7702)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas_limit))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field(
                "maxPriorityFeePerGas",
                &format!("{:#x}", self.max_priority_fee_per_gas),
            )?;
            struct_serializer
                .serialize_field("maxFeePerGas", &format!("{:#x}", self.max_fee_per_gas))?;
            struct_serializer.serialize_field("gasPrice", &format!("{gas_price:#x}"))?;
            struct_serializer.serialize_field(
                "accessList",
                &self
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer.serialize_field(
                "authorizationList",
                &self
                    .authorization_list
                    .iter()
                    .map(AuthorizationTupleEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity))?;
            struct_serializer.serialize_field("v", &format!("{:#x}", self.signature_y_parity))?; // added to match Hive tests
            struct_serializer.serialize_field("r", &self.signature_r)?;
            struct_serializer.serialize_field("s", &self.signature_s)?;
            struct_serializer.end()
        }
    }

    impl Serialize for PrivilegedL2Transaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("Eip1559Transaction", 14)?;
            struct_serializer.serialize_field("type", &TxType::Privileged)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas_limit))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field(
                "maxPriorityFeePerGas",
                &format!("{:#x}", self.max_priority_fee_per_gas),
            )?;
            struct_serializer
                .serialize_field("maxFeePerGas", &format!("{:#x}", self.max_fee_per_gas))?;
            struct_serializer
                .serialize_field("gasPrice", &format!("{:#x}", self.max_fee_per_gas))?;
            struct_serializer.serialize_field(
                "accessList",
                &self
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer.serialize_field("sender", &self.from)?;
            struct_serializer.end()
        }
    }

    impl Serialize for FeeTokenTransaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.serialize_with_gas_price(U256::from(self.max_fee_per_gas), serializer)
        }
    }

    impl FeeTokenTransaction {
        /// Serializes the transaction with `gas_price` as its `gasPrice` (see
        /// [`EIP1559Transaction::serialize_with_gas_price`]).
        pub fn serialize_with_gas_price<S>(
            &self,
            gas_price: U256,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut struct_serializer = serializer.serialize_struct("FeeTokenTransaction", 16)?;
            struct_serializer.serialize_field("type", &TxType::FeeToken)?;
            struct_serializer.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            struct_serializer.serialize_field("to", &self.to)?;
            struct_serializer.serialize_field("gas", &format!("{:#x}", self.gas_limit))?;
            struct_serializer.serialize_field("value", &self.value)?;
            struct_serializer.serialize_field("input", &format!("0x{:x}", self.data))?;
            struct_serializer.serialize_field(
                "maxPriorityFeePerGas",
                &format!("{:#x}", self.max_priority_fee_per_gas),
            )?;
            struct_serializer
                .serialize_field("maxFeePerGas", &format!("{:#x}", self.max_fee_per_gas))?;
            struct_serializer.serialize_field("gasPrice", &format!("{gas_price:#x}"))?;
            struct_serializer.serialize_field(
                "accessList",
                &self
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect::<Vec<_>>(),
            )?;
            struct_serializer.serialize_field("feeToken", &format!("{:#x}", self.fee_token))?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity))?;
            struct_serializer.serialize_field("v", &format!("{:#x}", self.signature_y_parity))?;
            struct_serializer.serialize_field("r", &self.signature_r)?;
            struct_serializer.serialize_field("s", &self.signature_s)?;
            struct_serializer.end()
        }
    }

    impl Serialize for FrameTransaction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.serialize_with_gas_price(self.max_fee_per_gas_share(), serializer)
        }
    }

    impl FrameTransaction {
        /// Serializes the transaction with `gas_price` as its `gasPrice`: the most its
        /// budget pays per gas while it is in no block, which is what its [`Serialize`]
        /// gives, and what `GASPRICE` returns in the block that includes it.
        pub fn serialize_with_gas_price<S>(
            &self,
            gas_price: U256,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let fields = 12 + usize::from(!self.nonce_keys.is_empty());
            let mut s = serializer.serialize_struct("FrameTransaction", fields)?;
            s.serialize_field("type", &TxType::Frame)?;
            s.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            s.serialize_field("nonce", &format!("{:#x}", self.nonce))?;
            // The fields every transaction object has. A frame transaction has no
            // recipient, value or input of its own: each frame names its target, value
            // and data. The sender is not serialized here: the RPC transaction object
            // carries it as `from`, as for every other transaction type.
            s.serialize_field("gas", &format!("{:#x}", self.max_gas()))?;
            s.serialize_field("to", &None::<Address>)?;
            s.serialize_field("value", &U256::zero())?;
            s.serialize_field("input", "0x")?;
            s.serialize_field("gasPrice", &format!("{gas_price:#x}"))?;
            // The reserved nonce key list, which must be empty for now.
            if !self.nonce_keys.is_empty() {
                s.serialize_field(
                    "nonceKeys",
                    &self
                        .nonce_keys
                        .iter()
                        .map(|key| format!("{key:#x}"))
                        .collect::<Vec<_>>(),
                )?;
            }
            s.serialize_field(
                "frames",
                &self.frames.iter().map(FrameEntry::from).collect::<Vec<_>>(),
            )?;
            // EIP-8141 `fees`: one `max_fee` budget for all execution, state and
            // blob gas, and the priority fee per gas.
            s.serialize_field("maxFee", &format!("{:#x}", self.max_fee))?;
            s.serialize_field(
                "maxPriorityFeePerGas",
                &format!("{:#x}", self.max_priority_fee_per_gas),
            )?;
            s.serialize_field("blobVersionedHashes", &self.blob_versioned_hashes)?;
            s.end()
        }
    }

    impl<'de> Deserialize<'de> for Transaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;
            let tx_type =
                serde_json::from_value::<TxType>(map.remove("type").unwrap_or(Value::default()))
                    .unwrap_or_else(|_| {
                        if map.contains_key("tx_type") {
                            return TxType::Privileged;
                        }
                        TxType::EIP1559
                    });

            let iter = map.into_iter();
            match tx_type {
                TxType::Legacy => {
                    LegacyTransaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::LegacyTransaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize Legacy {e}"))
                        })
                }
                TxType::EIP2930 => {
                    EIP2930Transaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::EIP2930Transaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize EIP2930 {e}"))
                        })
                }
                TxType::EIP1559 => {
                    EIP1559Transaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::EIP1559Transaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize EIP1559 {e}"))
                        })
                }
                TxType::EIP4844 => {
                    EIP4844Transaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::EIP4844Transaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize EIP4844 {e}"))
                        })
                }
                TxType::EIP7702 => {
                    EIP7702Transaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::EIP7702Transaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize EIP7702 {e}"))
                        })
                }
                TxType::Privileged => PrivilegedL2Transaction::deserialize(
                    serde::de::value::MapDeserializer::new(iter),
                )
                .map(Transaction::PrivilegedL2Transaction)
                .map_err(|e| {
                    serde::de::Error::custom(format!("Couldn't Deserialize Privileged: {e}"))
                }),
                TxType::FeeToken => {
                    FeeTokenTransaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::FeeTokenTransaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize FeeToken {e}"))
                        })
                }
                TxType::Frame => {
                    FrameTransaction::deserialize(serde::de::value::MapDeserializer::new(iter))
                        .map(Transaction::FrameTransaction)
                        .map_err(|e| {
                            serde::de::Error::custom(format!("Couldn't Deserialize Frame {e}"))
                        })
                }
            }
        }
    }

    fn deserialize_input_field(
        map: &mut std::collections::HashMap<String, Value>,
    ) -> Result<Bytes, serde_json::Error> {
        let data_str: String = serde_json::from_value(
            map.remove("input")
                .ok_or_else(|| serde::de::Error::missing_field("input"))?,
        )
        .map_err(serde::de::Error::custom)?;
        if let Some(stripped) = data_str.strip_prefix("0x") {
            match hex::decode(stripped) {
                Ok(decoded_bytes) => Ok(Bytes::from(decoded_bytes)),
                Err(_) => Err(serde::de::Error::custom(
                    "Invalid hex format in 'input' field",
                ))?,
            }
        } else {
            Err(serde::de::Error::custom(
                "'input' field must start with '0x'",
            ))?
        }
    }

    fn deserialize_field<'de, T, D>(
        map: &mut HashMap<String, serde_json::Value>,
        key: &str,
    ) -> Result<T, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: serde::de::DeserializeOwned,
    {
        map.remove(key)
            .ok_or_else(|| D::Error::custom(format!("Missing field: {key}")))
            .and_then(|value| {
                serde_json::from_value(value).map_err(|err| D::Error::custom(err.to_string()))
            })
    }

    fn deserialize_u64_field<'de, D>(
        map: &mut HashMap<String, serde_json::Value>,
        key: &str,
    ) -> Result<u64, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = deserialize_field::<U256, D>(map, key)?;
        u64::try_from(value).map_err(|_| D::Error::custom(format!("{key} value overflows u64")))
    }

    fn deserialize_field_or_default<'de, T, D>(
        map: &mut HashMap<String, serde_json::Value>,
        key: &str,
    ) -> Result<T, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: serde::de::DeserializeOwned + Default,
    {
        if map.contains_key(key) {
            deserialize_field::<T, D>(map, key)
        } else {
            Ok(T::default())
        }
    }

    /// A fee of a frame transaction, below 2**128 as its RLP decoder requires.
    fn deserialize_frame_fee<'de, D>(
        map: &mut HashMap<String, serde_json::Value>,
        key: &str,
    ) -> Result<U256, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let fee = deserialize_field::<U256, D>(map, key)?;
        if fee > U256::from(u128::MAX) {
            return Err(D::Error::custom(format!("{key} value exceeds 128 bits")));
        }
        Ok(fee)
    }

    impl<'de> Deserialize<'de> for LegacyTransaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;

            Ok(LegacyTransaction {
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                gas_price: deserialize_field::<U256, D>(&mut map, "gasPrice")?,
                gas: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<TxKind, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                v: deserialize_field::<U256, D>(&mut map, "v")?,
                r: deserialize_field::<U256, D>(&mut map, "r")?,
                s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
        }
    }

    impl<'de> Deserialize<'de> for EIP2930Transaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;

            Ok(EIP2930Transaction {
                chain_id: deserialize_u64_field::<D>(&mut map, "chainId")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                gas_price: deserialize_field::<U256, D>(&mut map, "gasPrice")?,
                gas_limit: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<TxKind, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                access_list: deserialize_field::<Vec<AccessListEntry>, D>(&mut map, "accessList")?
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                signature_y_parity: U256::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?,
                signature_r: deserialize_field::<U256, D>(&mut map, "r")?,
                signature_s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
        }
    }

    impl<'de> Deserialize<'de> for EIP1559Transaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;
            Ok(EIP1559Transaction {
                chain_id: deserialize_u64_field::<D>(&mut map, "chainId")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                max_priority_fee_per_gas: deserialize_u64_field::<D>(
                    &mut map,
                    "maxPriorityFeePerGas",
                )?,
                max_fee_per_gas: deserialize_u64_field::<D>(&mut map, "maxFeePerGas")?,
                gas_limit: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<TxKind, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                access_list: deserialize_field::<Vec<AccessListEntry>, D>(&mut map, "accessList")?
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                signature_y_parity: U256::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?,
                signature_r: deserialize_field::<U256, D>(&mut map, "r")?,
                signature_s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
        }
    }

    impl<'de> Deserialize<'de> for EIP4844Transaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;

            Ok(EIP4844Transaction {
                chain_id: deserialize_u64_field::<D>(&mut map, "chainId")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                max_priority_fee_per_gas: deserialize_u64_field::<D>(
                    &mut map,
                    "maxPriorityFeePerGas",
                )?,
                max_fee_per_gas: deserialize_u64_field::<D>(&mut map, "maxFeePerGas")?,
                gas: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<Address, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                access_list: deserialize_field::<Vec<AccessListEntry>, D>(&mut map, "accessList")?
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                max_fee_per_blob_gas: deserialize_field::<U256, D>(&mut map, "maxFeePerBlobGas")?,
                blob_versioned_hashes: deserialize_field::<Vec<H256>, D>(
                    &mut map,
                    "blobVersionedHashes",
                )?,
                signature_y_parity: U256::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?,
                signature_r: deserialize_field::<U256, D>(&mut map, "r")?,
                signature_s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
        }
    }

    impl<'de> Deserialize<'de> for EIP7702Transaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;

            Ok(EIP7702Transaction {
                chain_id: deserialize_u64_field::<D>(&mut map, "chainId")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                max_priority_fee_per_gas: deserialize_u64_field::<D>(
                    &mut map,
                    "maxPriorityFeePerGas",
                )?,
                max_fee_per_gas: deserialize_u64_field::<D>(&mut map, "maxFeePerGas")?,
                gas_limit: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<Address, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                access_list: deserialize_field::<Vec<AccessListEntry>, D>(&mut map, "accessList")?
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                authorization_list: deserialize_field::<Vec<AuthorizationTupleEntry>, D>(
                    &mut map,
                    "authorizationList",
                )?
                .into_iter()
                .map(AuthorizationTuple::from)
                .collect::<Vec<_>>(),
                signature_y_parity: U256::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?,
                signature_r: deserialize_field::<U256, D>(&mut map, "r")?,
                signature_s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
        }
    }

    impl<'de> Deserialize<'de> for PrivilegedL2Transaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;

            Ok(PrivilegedL2Transaction {
                chain_id: deserialize_u64_field::<D>(&mut map, "chainId")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                max_priority_fee_per_gas: deserialize_u64_field::<D>(
                    &mut map,
                    "maxPriorityFeePerGas",
                )?,
                max_fee_per_gas: deserialize_u64_field::<D>(&mut map, "maxFeePerGas")?,
                gas_limit: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<TxKind, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                access_list: deserialize_field::<Vec<AccessListEntry>, D>(&mut map, "accessList")?
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                from: deserialize_field::<Address, D>(&mut map, "sender")?,
                ..Default::default()
            })
        }
    }

    impl<'de> Deserialize<'de> for FeeTokenTransaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;

            Ok(FeeTokenTransaction {
                chain_id: deserialize_u64_field::<D>(&mut map, "chainId")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                max_priority_fee_per_gas: deserialize_u64_field::<D>(
                    &mut map,
                    "maxPriorityFeePerGas",
                )?,
                max_fee_per_gas: deserialize_u64_field::<D>(&mut map, "maxFeePerGas")?,
                gas_limit: deserialize_u64_field::<D>(&mut map, "gas")?,
                to: deserialize_field::<TxKind, D>(&mut map, "to")?,
                value: deserialize_field::<U256, D>(&mut map, "value")?,
                data: deserialize_input_field(&mut map).map_err(serde::de::Error::custom)?,
                access_list: deserialize_field::<Vec<AccessListEntry>, D>(&mut map, "accessList")?
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                fee_token: deserialize_field::<Address, D>(&mut map, "feeToken")?,
                signature_y_parity: U256::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?,
                signature_r: deserialize_field::<U256, D>(&mut map, "r")?,
                signature_s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
        }
    }

    /// Reads the fields the transaction is made of, with the bounds its RLP decoder puts
    /// on them. The rest of its JSON (`gas`, `gasPrice`, `to`, `value` and `input`)
    /// follows from those, so it is not read.
    impl<'de> Deserialize<'de> for FrameTransaction {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let mut map = <HashMap<String, serde_json::Value>>::deserialize(deserializer)?;
            // The RPC transaction object names the sender `from`.
            let from = deserialize_field_or_default::<Option<Address>, D>(&mut map, "from")?;
            let sender = deserialize_field_or_default::<Option<Address>, D>(&mut map, "sender")?;
            let sender = match (from, sender) {
                (Some(from), Some(sender)) if from != sender => {
                    return Err(D::Error::custom("from and sender are different addresses"));
                }
                (Some(sender), _) | (None, Some(sender)) => sender,
                (None, None) => return Err(D::Error::custom("Missing field: from")),
            };
            let tx = FrameTransaction {
                chain_id: deserialize_field::<U256, D>(&mut map, "chainId")?,
                nonce_keys: deserialize_field_or_default::<Vec<U256>, D>(&mut map, "nonceKeys")?,
                nonce: deserialize_u64_field::<D>(&mut map, "nonce")?,
                sender,
                frames: deserialize_field::<Vec<FrameEntry>, D>(&mut map, "frames")?
                    .into_iter()
                    .map(Frame::from)
                    .collect(),
                max_fee: deserialize_frame_fee::<D>(&mut map, "maxFee")?,
                max_priority_fee_per_gas: deserialize_frame_fee::<D>(
                    &mut map,
                    "maxPriorityFeePerGas",
                )?,
                blob_versioned_hashes: deserialize_field_or_default::<Vec<H256>, D>(
                    &mut map,
                    "blobVersionedHashes",
                )?,
            };
            // As when decoding RLP, a transaction that cannot be hashed is never read.
            tx.check_claims()
                .map_err(|err| D::Error::custom(format!("Frame proof claim: {err}")))?;
            Ok(tx)
        }
    }

    #[derive(Debug, thiserror::Error)]
    pub enum GenericTransactionError {
        #[error("Invalid transaction type: {0}")]
        InvalidTxType(TxType),
        #[error("Blob bundle error: {0}")]
        BlobBundleError(#[from] BlobsBundleError),
        #[error("Missing field: {0}")]
        MissingField(String),
        #[error("Invalid field: {0}")]
        InvalidField(String),
    }

    /// Unsigned Transaction struct generic to all types which may not contain all required transaction fields
    /// Used to perform gas estimations and access list creation
    #[derive(Deserialize, Debug, PartialEq, Clone, Default)]
    #[serde(rename_all = "camelCase")]
    pub struct GenericTransaction {
        #[serde(default, deserialize_with = "deserialize_generic_tx_type")]
        pub r#type: TxType,
        #[serde(default, with = "crate::serde_utils::u64::hex_str_opt")]
        pub nonce: Option<u64>,
        pub to: TxKind,
        #[serde(default)]
        pub from: Address,
        #[serde(default, with = "crate::serde_utils::u64::hex_str_opt")]
        pub gas: Option<u64>,
        #[serde(default)]
        pub value: U256,
        #[serde(default)]
        pub gas_price: U256,
        #[serde(default, with = "crate::serde_utils::u64::hex_str_opt")]
        pub max_priority_fee_per_gas: Option<u64>,
        #[serde(default, with = "crate::serde_utils::u64::hex_str_opt")]
        pub max_fee_per_gas: Option<u64>,
        pub max_fee_per_blob_gas: Option<U256>,
        #[serde(default)]
        pub access_list: Vec<AccessListEntry>,
        #[serde(default)]
        pub fee_token: Option<Address>,
        #[serde(default)]
        pub authorization_list: Option<Vec<AuthorizationTupleEntry>>,
        #[serde(default)]
        pub blob_versioned_hashes: Vec<H256>,
        pub wrapper_version: Option<u8>,
        #[serde(default, with = "crate::serde_utils::bytes::vec")]
        pub blobs: Vec<Bytes>,
        #[serde(default, with = "crate::serde_utils::u64::hex_str_opt")]
        pub chain_id: Option<u64>,
        /// The frames of an EIP-8141 frame transaction.
        #[serde(default)]
        pub frames: Option<Vec<FrameEntry>>,
        /// The fee budget of an EIP-8141 frame transaction, which has no fee cap per gas.
        #[serde(default)]
        pub max_fee: Option<U256>,
        /// The reserved nonce keys of an EIP-8141 frame transaction.
        #[serde(default)]
        pub nonce_keys: Vec<U256>,
        // rename is needed here so we dont attempt to deserialize the `input` field rather than the remainder of the fields
        #[serde(
            flatten,
            rename = "input_or_data",
            deserialize_with = "deserialize_input",
            serialize_with = "crate::serde_utils::bytes::serialize"
        )]
        pub input: Bytes,
    }

    impl GenericTransaction {
        /// Whether this is an EIP-8141 frame transaction: its type says so, or it has a field
        /// that only frame transactions have.
        pub fn is_frame(&self) -> bool {
            self.r#type == TxType::Frame
                || self.frames.is_some()
                || self.max_fee.is_some()
                || !self.nonce_keys.is_empty()
        }

        /// The frame transaction this describes, with the given values for the chain id, nonce
        /// and fee budget it leaves out. Its sender is `from`.
        ///
        /// Fails rather than dropping anything it cannot carry: without frames, with a field
        /// that a frame transaction does not have, with a budget of 2**128 or more, with a
        /// malformed proof claim, and when `gas`, the most it may use, is below its `max_gas`,
        /// which only the budgets of its frames can lower. Running it checks the rest of
        /// [`FrameTransaction::validate_static_constraints`].
        pub fn to_frame_transaction(
            &self,
            default_chain_id: u64,
            default_nonce: u64,
            default_max_fee: U256,
        ) -> Result<FrameTransaction, GenericTransactionError> {
            let invalid = |reason: String| Err(GenericTransactionError::InvalidField(reason));
            let foreign_fields = [
                ("to", matches!(self.to, TxKind::Call(_))),
                ("value", !self.value.is_zero()),
                ("input", !self.input.is_empty()),
                ("gasPrice", !self.gas_price.is_zero()),
                ("maxFeePerGas", self.max_fee_per_gas.is_some()),
                ("maxFeePerBlobGas", self.max_fee_per_blob_gas.is_some()),
                ("accessList", !self.access_list.is_empty()),
                ("authorizationList", self.authorization_list.is_some()),
                ("feeToken", self.fee_token.is_some()),
                ("blobs", !self.blobs.is_empty()),
            ];
            if let Some((field, _)) = foreign_fields.iter().find(|(_, is_set)| *is_set) {
                return invalid(format!("a frame transaction has no {field}"));
            }
            let frames = match self.frames.as_deref() {
                None => return Err(GenericTransactionError::MissingField("frames".to_owned())),
                Some([]) => return invalid("frames is empty".to_owned()),
                Some(frames) => frames.iter().cloned().map(Frame::from).collect(),
            };
            let max_fee = self.max_fee.unwrap_or(default_max_fee);
            if max_fee > U256::from(u128::MAX) {
                return invalid("maxFee must be below 2**128".to_owned());
            }
            let tx = FrameTransaction {
                chain_id: U256::from(self.chain_id.unwrap_or(default_chain_id)),
                nonce_keys: self.nonce_keys.clone(),
                nonce: self.nonce.unwrap_or(default_nonce),
                sender: self.from,
                frames,
                max_fee,
                max_priority_fee_per_gas: self.max_priority_fee_per_gas.unwrap_or_default().into(),
                blob_versioned_hashes: self.blob_versioned_hashes.clone(),
            };
            if let Err(err) = tx.check_claims() {
                return invalid(format!("frame proof claim: {err}"));
            }
            let max_gas = tx.max_gas();
            if let Some(gas) = self.gas.filter(|gas| *gas < max_gas) {
                return invalid(format!(
                    "the frames take up to {max_gas} gas, above the limit of {gas}"
                ));
            }
            Ok(tx)
        }
    }

    /// Calls ignore `type`, so any byte is accepted and a value that is not a known type falls back to the default.
    /// See https://github.com/ethereum/execution-apis/pull/939
    fn deserialize_generic_tx_type<'de, D>(deserializer: D) -> Result<TxType, D::Error>
    where
        D: Deserializer<'de>,
    {
        let str = String::deserialize(deserializer)?;
        let tx_num = u8::from_str_radix(str.trim_start_matches("0x"), 16)
            .map_err(|_| D::Error::custom(format!("Failed to deserialize hex value {str}")))?;
        Ok(TxType::from_u8(tx_num).unwrap_or_default())
    }

    /// Custom deserialization function to parse either `data` or `input` fields, or both as long as they have the same value.
    /// Neither may be repeated: like every other field of a transaction, a second one is an error and never replaces the first.
    pub fn deserialize_input<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        /// The `data` and `input` fields of an object, whatever its others.
        struct InputFields;

        impl<'de> serde::de::Visitor<'de> for InputFields {
            type Value = (Option<Value>, Option<Value>);

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("the fields of a transaction")
            }

            fn visit_map<A>(self, mut fields: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let (mut data, mut input) = (None, None);
                while let Some(name) = fields.next_key::<String>()? {
                    let (field, name) = match name.as_str() {
                        "data" => (&mut data, "data"),
                        "input" => (&mut input, "input"),
                        _ => {
                            fields.next_value::<serde::de::IgnoredAny>()?;
                            continue;
                        }
                    };
                    if field.is_some() {
                        return Err(serde::de::Error::duplicate_field(name));
                    }
                    *field = Some(fields.next_value()?);
                }
                Ok((data, input))
            }
        }

        // The input field can be named either input or data
        // In case we have both fields both should be named the same
        let (data, input) = deserializer.deserialize_map(InputFields)?;
        let value = match (data, input) {
            // This replaces `default` attribute for this custom implementation
            (None, None) => return Ok(Bytes::new()),
            (None, Some(val)) => val,
            (Some(val), None) => val,
            (Some(val_a), Some(val_b)) => {
                if val_a == val_b {
                    val_a
                } else {
                    return Err(D::Error::custom(
                        "Transaction has both `data` and `input` fields with different values",
                    ));
                }
            }
        };
        let value = String::deserialize(value).map_err(D::Error::custom)?;
        let bytes = hex::decode(value.trim_start_matches("0x"))
            .map_err(|e| D::Error::custom(e.to_string()))?;
        Ok(Bytes::from(bytes))
    }

    impl From<EIP1559Transaction> for GenericTransaction {
        fn from(value: EIP1559Transaction) -> Self {
            Self {
                r#type: TxType::EIP1559,
                nonce: Some(value.nonce),
                to: value.to,
                gas: Some(value.gas_limit),
                value: value.value,
                input: value.data.clone(),
                gas_price: U256::from(value.max_fee_per_gas),
                max_priority_fee_per_gas: Some(value.max_priority_fee_per_gas),
                max_fee_per_gas: Some(value.max_fee_per_gas),
                max_fee_per_blob_gas: None,
                access_list: value
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect(),
                fee_token: None,
                authorization_list: None,
                blob_versioned_hashes: vec![],
                blobs: vec![],
                wrapper_version: None,
                chain_id: Some(value.chain_id),
                from: Address::default(),
                ..Default::default()
            }
        }
    }

    impl TryFrom<GenericTransaction> for EIP1559Transaction {
        type Error = GenericTransactionError;

        fn try_from(value: GenericTransaction) -> Result<Self, Self::Error> {
            if value.r#type != TxType::EIP1559 {
                return Err(GenericTransactionError::InvalidTxType(value.r#type));
            }

            Ok(Self {
                nonce: value.nonce.unwrap_or_default(),
                to: value.to,
                gas_limit: value.gas.unwrap_or_default(),
                value: value.value,
                data: value.input.clone(),
                max_priority_fee_per_gas: value.max_priority_fee_per_gas.unwrap_or_default(),
                max_fee_per_gas: value.max_fee_per_gas.unwrap_or(
                    u64::try_from(value.gas_price).map_err(|_| {
                        GenericTransactionError::InvalidField("gas_price overflows u64".to_owned())
                    })?,
                ),
                access_list: value
                    .access_list
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                chain_id: value.chain_id.unwrap_or_default(),
                ..Default::default()
            })
        }
    }

    impl From<EIP4844Transaction> for GenericTransaction {
        fn from(value: EIP4844Transaction) -> Self {
            Self {
                r#type: TxType::EIP4844,
                nonce: Some(value.nonce),
                to: TxKind::Call(value.to),
                gas: Some(value.gas),
                value: value.value,
                input: value.data.clone(),
                gas_price: U256::from(value.max_fee_per_gas),
                max_priority_fee_per_gas: Some(value.max_priority_fee_per_gas),
                max_fee_per_gas: Some(value.max_fee_per_gas),
                max_fee_per_blob_gas: Some(value.max_fee_per_blob_gas),
                access_list: value
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect(),
                fee_token: None,
                authorization_list: None,
                blob_versioned_hashes: value.blob_versioned_hashes,
                blobs: vec![],
                wrapper_version: None,
                chain_id: Some(value.chain_id),
                from: Address::default(),
                ..Default::default()
            }
        }
    }

    #[cfg(feature = "c-kzg")]
    impl TryFrom<GenericTransaction> for WrappedEIP4844Transaction {
        type Error = GenericTransactionError;

        fn try_from(value: GenericTransaction) -> Result<Self, Self::Error> {
            let blobs = value
                .blobs
                .iter()
                .map(|bytes| {
                    let slice = bytes.as_ref();
                    let mut blob = [0u8; BYTES_PER_BLOB];
                    blob.copy_from_slice(slice);
                    blob
                })
                .collect();

            let wrapper_version = value.wrapper_version;
            Ok(Self {
                tx: value.try_into()?,
                wrapper_version,
                blobs_bundle: BlobsBundle::create_from_blobs(&blobs, wrapper_version)?,
            })
        }
    }

    impl TryFrom<GenericTransaction> for EIP4844Transaction {
        type Error = GenericTransactionError;

        fn try_from(value: GenericTransaction) -> Result<Self, Self::Error> {
            if value.r#type != TxType::EIP4844 {
                return Err(GenericTransactionError::InvalidTxType(value.r#type));
            }
            Ok(Self {
                nonce: value.nonce.unwrap_or_default(),
                to: match value.to {
                    TxKind::Call(to) => to,
                    _ => H160::default(),
                },
                gas: value.gas.unwrap_or_default(),
                value: value.value,
                data: value.input.clone(),
                max_priority_fee_per_gas: value.max_priority_fee_per_gas.unwrap_or_default(),
                max_fee_per_gas: value.max_fee_per_gas.unwrap_or(
                    u64::try_from(value.gas_price).map_err(|_| {
                        GenericTransactionError::InvalidField("gas_price overflows u64".to_owned())
                    })?,
                ),
                max_fee_per_blob_gas: value.max_fee_per_blob_gas.unwrap_or_default(),
                access_list: value
                    .access_list
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                blob_versioned_hashes: value.blob_versioned_hashes,
                chain_id: value.chain_id.unwrap_or_default(),
                ..Default::default()
            })
        }
    }

    impl From<EIP7702Transaction> for GenericTransaction {
        fn from(value: EIP7702Transaction) -> Self {
            Self {
                r#type: TxType::EIP7702,
                nonce: Some(value.nonce),
                to: TxKind::Call(value.to),
                gas: Some(value.gas_limit),
                value: value.value,
                input: value.data.clone(),
                gas_price: U256::from(value.max_fee_per_gas),
                max_priority_fee_per_gas: Some(value.max_priority_fee_per_gas),
                max_fee_per_gas: Some(value.max_fee_per_gas),
                max_fee_per_blob_gas: None,
                access_list: value
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect(),
                fee_token: None,
                authorization_list: Some(
                    value
                        .authorization_list
                        .iter()
                        .map(AuthorizationTupleEntry::from)
                        .collect(),
                ),
                blob_versioned_hashes: vec![],
                blobs: vec![],
                wrapper_version: None,
                chain_id: Some(value.chain_id),
                from: Address::default(),
                ..Default::default()
            }
        }
    }

    impl TryFrom<GenericTransaction> for EIP7702Transaction {
        type Error = GenericTransactionError;

        fn try_from(value: GenericTransaction) -> Result<Self, Self::Error> {
            if value.r#type != TxType::EIP7702 {
                return Err(GenericTransactionError::InvalidTxType(value.r#type));
            }
            let TxKind::Call(to) = value.to else {
                return Err(GenericTransactionError::MissingField("to".to_owned()));
            };
            Ok(Self {
                chain_id: value.chain_id.unwrap_or_default(),
                nonce: value.nonce.unwrap_or_default(),
                max_priority_fee_per_gas: value.max_priority_fee_per_gas.unwrap_or_default(),
                max_fee_per_gas: value.max_fee_per_gas.unwrap_or(
                    u64::try_from(value.gas_price).map_err(|_| {
                        GenericTransactionError::InvalidField("gas_price overflows u64".to_owned())
                    })?,
                ),
                gas_limit: value.gas.unwrap_or_default(),
                to,
                value: value.value,
                data: value.input,
                access_list: value
                    .access_list
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                authorization_list: value
                    .authorization_list
                    .unwrap_or_default()
                    .into_iter()
                    .map(AuthorizationTuple::from)
                    .collect(),
                ..Default::default()
            })
        }
    }

    impl From<PrivilegedL2Transaction> for GenericTransaction {
        fn from(value: PrivilegedL2Transaction) -> Self {
            Self {
                r#type: TxType::Privileged,
                nonce: Some(value.nonce),
                to: value.to,
                gas: Some(value.gas_limit),
                value: value.value,
                input: value.data.clone(),
                gas_price: U256::from(value.max_fee_per_gas),
                max_priority_fee_per_gas: Some(value.max_priority_fee_per_gas),
                max_fee_per_gas: Some(value.max_fee_per_gas),
                max_fee_per_blob_gas: None,
                access_list: value
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect(),
                fee_token: None,
                authorization_list: None,
                blob_versioned_hashes: vec![],
                blobs: vec![],
                wrapper_version: None,
                chain_id: Some(value.chain_id),
                from: value.from,
                ..Default::default()
            }
        }
    }

    impl TryFrom<GenericTransaction> for PrivilegedL2Transaction {
        type Error = GenericTransactionError;

        fn try_from(value: GenericTransaction) -> Result<Self, Self::Error> {
            if value.r#type != TxType::Privileged {
                return Err(GenericTransactionError::InvalidTxType(value.r#type));
            }
            Ok(Self {
                nonce: value.nonce.unwrap_or_default(),
                to: value.to,
                gas_limit: value.gas.unwrap_or_default(),
                value: value.value,
                data: value.input.clone(),
                max_priority_fee_per_gas: value.max_priority_fee_per_gas.unwrap_or_default(),
                max_fee_per_gas: value.max_fee_per_gas.unwrap_or(
                    u64::try_from(value.gas_price).map_err(|_| {
                        GenericTransactionError::InvalidField("gas_price overflows u64".to_owned())
                    })?,
                ),
                access_list: value
                    .access_list
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                chain_id: value.chain_id.unwrap_or_default(),
                from: value.from,
                ..Default::default()
            })
        }
    }

    impl From<FeeTokenTransaction> for GenericTransaction {
        fn from(value: FeeTokenTransaction) -> Self {
            Self {
                r#type: TxType::FeeToken,
                nonce: Some(value.nonce),
                to: value.to,
                gas: Some(value.gas_limit),
                value: value.value,
                input: value.data.clone(),
                gas_price: U256::from(value.max_fee_per_gas),
                max_priority_fee_per_gas: Some(value.max_priority_fee_per_gas),
                max_fee_per_gas: Some(value.max_fee_per_gas),
                max_fee_per_blob_gas: None,
                access_list: value
                    .access_list
                    .iter()
                    .map(AccessListEntry::from)
                    .collect(),
                fee_token: Some(value.fee_token),
                authorization_list: None,
                blob_versioned_hashes: vec![],
                blobs: vec![],
                chain_id: Some(value.chain_id),
                from: Address::default(),
                wrapper_version: None,
                ..Default::default()
            }
        }
    }

    impl TryFrom<GenericTransaction> for FeeTokenTransaction {
        type Error = GenericTransactionError;

        fn try_from(value: GenericTransaction) -> Result<Self, Self::Error> {
            if value.r#type != TxType::FeeToken {
                return Err(GenericTransactionError::InvalidTxType(value.r#type));
            }

            Ok(Self {
                nonce: value.nonce.unwrap_or_default(),
                to: value.to,
                gas_limit: value.gas.unwrap_or_default(),
                value: value.value,
                data: value.input.clone(),
                max_priority_fee_per_gas: value.max_priority_fee_per_gas.unwrap_or_default(),
                max_fee_per_gas: value.max_fee_per_gas.unwrap_or(
                    u64::try_from(value.gas_price).map_err(|_| {
                        GenericTransactionError::InvalidField("gas_price overflows u64".to_owned())
                    })?,
                ),
                access_list: value
                    .access_list
                    .into_iter()
                    .map(|v| (v.address, v.storage_keys))
                    .collect::<Vec<_>>(),
                fee_token: value
                    .fee_token
                    .ok_or(GenericTransactionError::MissingField(
                        "fee token".to_owned(),
                    ))?,
                chain_id: value.chain_id.unwrap_or_default(),
                ..Default::default()
            })
        }
    }

    impl From<LegacyTransaction> for GenericTransaction {
        fn from(value: LegacyTransaction) -> Self {
            Self {
                r#type: TxType::Legacy,
                nonce: Some(value.nonce),
                to: value.to,
                from: Address::default(),
                gas: Some(value.gas),
                value: value.value,
                gas_price: value.gas_price,
                max_priority_fee_per_gas: None,
                max_fee_per_gas: None,
                max_fee_per_blob_gas: None,
                access_list: vec![],
                fee_token: None,
                authorization_list: None,
                blob_versioned_hashes: vec![],
                blobs: vec![],
                wrapper_version: None,
                chain_id: None,
                input: value.data,
                ..Default::default()
            }
        }
    }

    impl From<EIP2930Transaction> for GenericTransaction {
        fn from(value: EIP2930Transaction) -> Self {
            Self {
                r#type: TxType::EIP2930,
                nonce: Some(value.nonce),
                to: value.to,
                from: Address::default(),
                gas: Some(value.gas_limit),
                value: value.value,
                gas_price: value.gas_price,
                max_priority_fee_per_gas: None,
                max_fee_per_gas: None,
                max_fee_per_blob_gas: None,
                access_list: value
                    .access_list
                    .into_iter()
                    .map(|(address, storage_keys)| AccessListEntry {
                        address,
                        storage_keys,
                    })
                    .collect(),
                fee_token: None,
                authorization_list: None,
                blob_versioned_hashes: vec![],
                blobs: vec![],
                wrapper_version: None,
                chain_id: Some(value.chain_id),
                input: value.data,
                ..Default::default()
            }
        }
    }

    impl From<Transaction> for GenericTransaction {
        fn from(value: Transaction) -> Self {
            match value {
                Transaction::LegacyTransaction(tx) => tx.into(),
                Transaction::EIP2930Transaction(tx) => tx.into(),
                Transaction::EIP1559Transaction(tx) => tx.into(),
                Transaction::EIP4844Transaction(tx) => tx.into(),
                Transaction::EIP7702Transaction(tx) => tx.into(),
                Transaction::PrivilegedL2Transaction(tx) => tx.into(),
                Transaction::FeeTokenTransaction(tx) => tx.into(),
                Transaction::FrameTransaction(tx) => tx.into(),
            }
        }
    }

    impl From<FrameTransaction> for GenericTransaction {
        fn from(value: FrameTransaction) -> Self {
            Self {
                r#type: TxType::Frame,
                nonce: Some(value.nonce),
                // Only its frames have a target, a value and data.
                to: TxKind::Create,
                from: value.sender,
                gas: Some(value.max_gas()),
                // `GenericTransaction` keeps this as `u64`, and `U256::as_u64` panics rather
                // than truncating, so saturate: this conversion feeds RPC and simulation
                // shapes, and a fee this large is unaffordable at any balance, so the clamp
                // cannot change an outcome.
                max_priority_fee_per_gas: Some(
                    u64::try_from(value.max_priority_fee_per_gas).unwrap_or(u64::MAX),
                ),
                blob_versioned_hashes: value.blob_versioned_hashes,
                // `GenericTransaction` keeps a 64-bit chain id; a frame transaction's
                // `uint256` one of 2**64 or more is left out, as no chain has it.
                chain_id: u64::try_from(value.chain_id).ok(),
                frames: Some(value.frames.iter().map(FrameEntry::from).collect()),
                // One budget for all its gas, blob gas included, in place of a price or a cap
                // per gas.
                max_fee: Some(value.max_fee),
                nonce_keys: value.nonce_keys,
                ..Default::default()
            }
        }
    }
}

mod mempool {
    use super::*;
    use std::{
        cmp::Ordering,
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MempoolTransaction {
        // Unix timestamp (in microseconds) created once the transaction reached the MemPool
        timestamp: u128,
        sender: Address,
        /// The hash peers track the transaction by (see [`Transaction::payload_hash`]),
        /// computed once from `inner`, which never changes, so every index keyed by
        /// it is written and cleared with the same value.
        payload_hash: H256,
        inner: Arc<Transaction>,
    }

    impl MempoolTransaction {
        /// A pooled `tx` sent by `sender`. Fails for a frame transaction without tree
        /// hashes, which has no payload hash for the pool to track it by.
        pub fn new(tx: Transaction, sender: Address) -> Result<Self, FrameHashError> {
            let payload_hash = tx.try_payload_hash(&NativeCrypto)?;
            Ok(Self::with_payload_hash(tx, sender, payload_hash))
        }

        /// [`Self::new`] for a `tx` whose payload hash the caller already computed, so
        /// that it is not computed again. `payload_hash` must be what
        /// [`Transaction::try_payload_hash`] answers for `tx`: the pool tracks, announces
        /// and serves the transaction by it without checking it.
        pub fn with_payload_hash(tx: Transaction, sender: Address, payload_hash: H256) -> Self {
            Self {
                timestamp: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    // Zero for a clock set before the epoch.
                    .unwrap_or_default()
                    .as_micros(),
                sender,
                payload_hash,
                inner: Arc::new(tx),
            }
        }

        pub fn time(&self) -> u128 {
            self.timestamp
        }

        pub fn sender(&self) -> Address {
            self.sender
        }

        /// The payload hash of the transaction: what peers announce, request and
        /// relay it by. It differs from the transaction hash only for an EIP-8141
        /// frame transaction.
        pub fn payload_hash(&self) -> H256 {
            self.payload_hash
        }

        pub fn transaction(&self) -> &Transaction {
            &self.inner
        }
    }

    impl RLPEncode for MempoolTransaction {
        fn encode(&self, buf: &mut dyn bytes::BufMut) {
            Encoder::new(buf)
                .encode_field(&self.timestamp)
                .encode_field(&self.sender)
                .encode_field(&*self.inner)
                .finish();
        }
    }

    impl RLPDecode for MempoolTransaction {
        fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
            let decoder = Decoder::new(rlp)?;
            let (timestamp, decoder) = decoder.decode_field("timestamp")?;
            let (sender, decoder) = decoder.decode_field("sender")?;
            let (inner, decoder): (Transaction, _) = decoder.decode_field("inner")?;
            Ok((
                Self {
                    timestamp,
                    sender,
                    payload_hash: inner.payload_hash(&NativeCrypto),
                    inner: Arc::new(inner),
                },
                decoder.finish()?,
            ))
        }
    }

    impl std::ops::Deref for MempoolTransaction {
        type Target = Transaction;

        fn deref(&self) -> &Self::Target {
            &self.inner
        }
    }

    // Orders transactions by lowest nonce, if the nonce is equal, orders by highest timestamp
    impl Ord for MempoolTransaction {
        fn cmp(&self, other: &Self) -> Ordering {
            match (self.tx_type(), other.tx_type()) {
                (TxType::Privileged, TxType::Privileged) => {
                    return self.nonce().cmp(&other.nonce());
                }
                (TxType::Privileged, _) => return Ordering::Less,
                (_, TxType::Privileged) => return Ordering::Greater,
                _ => (),
            };
            match self.nonce().cmp(&other.nonce()) {
                Ordering::Equal => other.time().cmp(&self.time()),
                ordering => ordering,
            }
        }
    }

    impl PartialOrd for MempoolTransaction {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::types::{
        AuthorizationTuple, BlockBody, Receipt, compute_receipts_root, compute_transactions_root,
    };
    use ethereum_types::H160;
    use hex_literal::hex;
    use serde_impl::{AccessListEntry, GenericTransaction};
    use std::str::FromStr;

    #[test]
    fn is_blob_carrying_covers_frame_txs_with_blob_hashes() {
        // An EIP-8141 frame tx carries `blob_versioned_hashes` of its own, so
        // blob-ness cannot be decided by matching on `EIP4844Transaction` alone:
        // a blob-bearing frame tx would otherwise be treated as a plain tx by the
        // mempool's replacement rules and sidecar handling.
        let plain_frame = Transaction::FrameTransaction(FrameTransaction::default());
        assert!(!plain_frame.is_blob_carrying());

        let blob_frame = Transaction::FrameTransaction(FrameTransaction {
            blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
            ..Default::default()
        });
        assert!(blob_frame.is_blob_carrying());

        let blob_tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
            ..Default::default()
        });
        assert!(blob_tx.is_blob_carrying());

        let plain = Transaction::EIP1559Transaction(EIP1559Transaction::default());
        assert!(!plain.is_blob_carrying());
    }

    #[test]
    fn nonce_over_u64_max_maps_to_nonce_is_max() {
        // RLP list [ 0x010000000000000000 ] — nonce = 2**64 (9 significant bytes),
        // one past u64::MAX. EEST expects TransactionException.NONCE_IS_MAX here.
        let rlp = hex!("ca89010000000000000000");
        let decoder = Decoder::new(&rlp).unwrap();
        let err = decode_nonce_field(decoder).unwrap_err();
        assert!(
            err.to_string().contains("Nonce is max"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn nonce_at_u64_max_decodes() {
        // RLP list [ 0xffffffffffffffff ] — nonce = u64::MAX (8 bytes), still valid.
        let rlp = hex!("c988ffffffffffffffff");
        let decoder = Decoder::new(&rlp).unwrap();
        let (nonce, _) = decode_nonce_field(decoder).unwrap();
        assert_eq!(nonce, u64::MAX);
    }

    #[test]
    fn legacy_chain_id_handles_out_of_range_v_without_underflow() {
        // A legacy transaction decodes `v` as an arbitrary U256, so a malformed tx can
        // carry any value. `derive_legacy_chain_id` must return None for the pre-EIP-155
        // values (27/28) and any v < 35 rather than underflowing `v - 35`, which panics
        // in debug and wraps to a bogus chain id in release. This is reachable on the
        // block-import path (every tx's chain id is now checked pre-execution).
        let legacy_chain_id = |v: u64| {
            Transaction::LegacyTransaction(LegacyTransaction {
                v: U256::from(v),
                ..Default::default()
            })
            .chain_id()
        };
        for v in [0u64, 1, 26, 27, 28, 34] {
            assert_eq!(legacy_chain_id(v), None, "v={v} must yield no chain id");
        }
        // EIP-155 values (v = chain_id * 2 + 35/36) still derive correctly.
        assert_eq!(legacy_chain_id(35), Some(U256::zero()));
        assert_eq!(legacy_chain_id(36), Some(U256::zero()));
        assert_eq!(legacy_chain_id(37), Some(U256::one()));
    }

    /// EIP-155 at the 64-bit boundary. Signed for chain id 2^64 - 1, a legacy
    /// transaction's `v` no longer fits in 64 bits but its chain id does: the
    /// transaction reports that chain id and recovers its signer, so a chain that
    /// is not 2^64 - 1 rejects it for its chain id. One chain id further, the chain
    /// id does not fit: the transaction has none and its `v` is invalid.
    #[test]
    fn legacy_chain_id_at_the_64_bit_boundary() {
        let secret = secp256k1::SecretKey::from_byte_array(&[0x11; 32]).unwrap();
        let signed_for = |chain_id: U256| {
            let mut tx = LegacyTransaction {
                nonce: 7,
                gas_price: U256::from(1_000_000_000u64),
                gas: 21_000,
                to: TxKind::Call(Address::repeat_byte(0xde)),
                value: U256::one(),
                v: U256::from(35) + chain_id * 2,
                ..Default::default()
            };
            let (payload, _) = Transaction::LegacyTransaction(tx.clone())
                .signing_payload()
                .unwrap()
                .unwrap();
            let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
            let (recovery_id, signature) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&msg, &secret)
                .serialize_compact();
            tx.r = U256::from_big_endian(&signature[..32]);
            tx.s = U256::from_big_endian(&signature[32..]);
            tx.v += U256::from(i32::from(recovery_id));
            Transaction::LegacyTransaction(tx)
        };
        let signer = signed_for(U256::one()).sender(&NativeCrypto).unwrap();

        let largest = signed_for(U256::from(u64::MAX));
        let Transaction::LegacyTransaction(legacy) = &largest else {
            unreachable!("signed_for builds legacy transactions");
        };
        assert!(legacy.v > U256::from(u64::MAX), "the case under test");
        assert_eq!(largest.chain_id(), Some(U256::from(u64::MAX)));
        assert_eq!(largest.sender(&NativeCrypto).unwrap(), signer);

        let too_large = Transaction::LegacyTransaction(LegacyTransaction {
            v: U256::from(35) + (U256::from(u64::MAX) + 1) * 2,
            ..Default::default()
        });
        assert_eq!(too_large.chain_id(), None);
        assert!(too_large.sender(&NativeCrypto).is_err());
    }

    #[test]
    fn test_compute_transactions_root() {
        let mut body = BlockBody::empty();
        let tx = LegacyTransaction {
            nonce: 0,
            gas_price: U256::from(0x0a),
            gas: 0x05f5e100,
            to: TxKind::Call(hex!("1000000000000000000000000000000000000000").into()),
            value: 0.into(),
            data: Default::default(),
            v: U256::from(0x1b),
            r: U256::from_big_endian(&hex!(
                "7e09e26678ed4fac08a249ebe8ed680bf9051a5e14ad223e4b2b9d26e0208f37"
            )),
            s: U256::from_big_endian(&hex!(
                "5f6e3f188e3e6eab7d7d3b6568f5eac7d687b08d307d3154ccd8c87b4630509b"
            )),
            ..Default::default()
        };
        body.transactions.push(Transaction::LegacyTransaction(tx));
        let expected_root =
            hex!("8151d548273f6683169524b66ca9fe338b9ce42bc3540046c828fd939ae23bcb");
        let result =
            compute_transactions_root(&body.transactions, &ethrex_crypto::NativeCrypto).unwrap();

        assert_eq!(result, expected_root.into());
    }
    #[test]
    fn test_compute_hash() {
        // taken from Hive
        let tx_eip2930 = EIP2930Transaction {
            chain_id: 3503995874084926u64,
            nonce: 7,
            gas_price: U256::from(0x2dbf1f9a_u64),
            gas_limit: 0x186A0,
            to: TxKind::Call(hex!("7dcd17433742f4c0ca53122ab541d0ba67fc27df").into()),
            value: 2.into(),
            data: Bytes::from(&b"\xdbS\x06$\x8e\x03\x13\xe7emit"[..]),
            access_list: vec![(
                hex!("7dcd17433742f4c0ca53122ab541d0ba67fc27df").into(),
                vec![
                    hex!("0000000000000000000000000000000000000000000000000000000000000000").into(),
                    hex!("a3d07a7d68fbd49ec2f8e6befdd86c885f86c272819f6f345f365dec35ae6707").into(),
                ],
            )],
            signature_y_parity: 0u8.into(),
            signature_r: U256::from_dec_str(
                "75813812796588349127366022588733264074091236448495248199152066031778895768879",
            )
            .unwrap(),
            signature_s: U256::from_dec_str(
                "25476208226281085290728123165613764315157904411823916642262684106502155457829",
            )
            .unwrap(),
            ..Default::default()
        };
        let tx = Transaction::EIP2930Transaction(tx_eip2930);

        let expected_hash =
            hex!("a0762610d794acddd2dca15fb7c437ada3611c886f3bea675d53d8da8a6c41b2");
        let hash = tx.compute_hash(&NativeCrypto);
        assert_eq!(hash, expected_hash.into());
    }

    #[test]
    fn test_compute_receipts_root() {
        // example taken from
        // https://github.com/ethereum/go-ethereum/blob/f8aa62353666a6368fb3f1a378bd0a82d1542052/cmd/evm/testdata/1/exp.json#L18
        let tx_type = TxType::Legacy;
        let succeeded = true;
        let cumulative_gas_used = 0x5208;
        let logs = vec![];
        let receipt = Receipt::new(tx_type, succeeded, cumulative_gas_used, logs);

        let result = compute_receipts_root(&[receipt], &ethrex_crypto::NativeCrypto).unwrap();
        let expected_root =
            hex!("056b23fbba480696b65fe5a59b8f2148a1299103c4f57df839233af2cf4ca2d2");
        assert_eq!(result, expected_root.into());
    }

    #[test]
    fn legacy_tx_rlp_decode() {
        let encoded_tx = "f86d80843baa0c4082f618946177843db3138ae69679a54b95cf345ed759450d870aa87bee538000808360306ba0151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65da064c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4";
        let encoded_tx_bytes = hex::decode(encoded_tx).unwrap();
        let tx = LegacyTransaction::decode(&encoded_tx_bytes).unwrap();
        let expected_tx = LegacyTransaction {
            nonce: 0,
            gas_price: U256::from(1001000000u64),
            gas: 63000,
            to: TxKind::Call(Address::from_slice(
                &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
            )),
            value: 3000000000000000_u64.into(),
            data: Bytes::new(),
            r: U256::from_str_radix(
                "151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65d",
                16,
            )
            .unwrap(),
            s: U256::from_str_radix(
                "64c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4",
                16,
            )
            .unwrap(),
            v: 6303851.into(),
            ..Default::default()
        };
        assert_eq!(tx, expected_tx);
    }

    #[test]
    fn eip1559_tx_rlp_decode() {
        let encoded_tx = "f86c8330182480114e82f618946177843db3138ae69679a54b95cf345ed759450d870aa87bee53800080c080a0151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65da064c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4";
        let encoded_tx_bytes = hex::decode(encoded_tx).unwrap();
        let tx = EIP1559Transaction::decode(&encoded_tx_bytes).unwrap();
        let expected_tx = EIP1559Transaction {
            nonce: 0,
            max_fee_per_gas: 78,
            max_priority_fee_per_gas: 17,
            to: TxKind::Call(Address::from_slice(
                &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
            )),
            value: 3000000000000000_u64.into(),
            data: Bytes::new(),
            signature_r: U256::from_str_radix(
                "151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65d",
                16,
            )
            .unwrap(),
            signature_s: U256::from_str_radix(
                "64c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4",
                16,
            )
            .unwrap(),
            signature_y_parity: 0u8.into(),
            chain_id: 3151908,
            gas_limit: 63000,
            access_list: vec![],
            ..Default::default()
        };
        assert_eq!(tx, expected_tx);
    }

    #[test]
    fn deserialize_tx_kind() {
        let tx_kind_create = r#""""#;
        let tx_kind_call = r#""0x6177843db3138ae69679A54b95cf345ED759450d""#;
        let deserialized_tx_kind_create = TxKind::Create;
        let deserialized_tx_kind_call = TxKind::Call(Address::from_slice(
            &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
        ));
        assert_eq!(
            deserialized_tx_kind_create,
            serde_json::from_str(tx_kind_create).unwrap()
        );
        assert_eq!(
            deserialized_tx_kind_call,
            serde_json::from_str(tx_kind_call).unwrap()
        )
    }

    #[test]
    fn deserialize_tx_type() {
        let tx_type_eip2930 = r#""0x01""#;
        let tx_type_eip1559 = r#""0x02""#;
        let deserialized_tx_type_eip2930 = TxType::EIP2930;
        let deserialized_tx_type_eip1559 = TxType::EIP1559;
        assert_eq!(
            deserialized_tx_type_eip2930,
            serde_json::from_str(tx_type_eip2930).unwrap()
        );
        assert_eq!(
            deserialized_tx_type_eip1559,
            serde_json::from_str(tx_type_eip1559).unwrap()
        )
    }

    #[test]
    fn deserialize_generic_transaction() {
        let generic_transaction = r#"{
            "type":"0x01",
            "nonce":"0x02",
            "to":"",
            "from":"0x6177843db3138ae69679A54b95cf345ED759450d",
            "gas":"0x5208",
            "value":"0x01",
            "input":"0x010203040506",
            "gasPrice":"0x07",
            "accessList": [
                {
                    "address": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
                    "storageKeys": [
                        "0x000000000000000000000000000000000000000000000000000000000000000c",
                        "0x000000000000000000000000000000000000000000000000000000000000200b"
                    ]
                }
            ]
        }"#;
        let deserialized_generic_transaction = GenericTransaction {
            r#type: TxType::EIP2930,
            nonce: Some(2),
            to: TxKind::Create,
            from: Address::from_slice(
                &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
            ),
            gas: Some(0x5208),
            value: U256::from(1),
            input: Bytes::from(hex::decode("010203040506").unwrap()),
            gas_price: U256::from(7),
            max_priority_fee_per_gas: Default::default(),
            max_fee_per_gas: Default::default(),
            max_fee_per_blob_gas: Default::default(),
            access_list: vec![AccessListEntry {
                address: Address::from_slice(
                    &hex::decode("000f3df6d732807ef1319fb7b8bb8522d0beac02").unwrap(),
                ),
                storage_keys: vec![H256::from_low_u64_be(12), H256::from_low_u64_be(8203)],
            }],
            fee_token: None,
            blob_versioned_hashes: Default::default(),
            blobs: Default::default(),
            wrapper_version: None,
            chain_id: Default::default(),
            authorization_list: None,
            ..Default::default()
        };
        assert_eq!(
            deserialized_generic_transaction,
            serde_json::from_str(generic_transaction).unwrap()
        )
    }

    /// A frame transaction of a proof frame, a self-verifying frame and a frame that sends
    /// value, with a blob.
    fn frame_transaction() -> FrameTransaction {
        FrameTransaction {
            chain_id: U256::from(9),
            nonce: 4,
            sender: Address::repeat_byte(0x11),
            frames: vec![
                Frame {
                    mode: 3,
                    target: Address::repeat_byte(0x33),
                    gas_limit: 7_000,
                    data: [&[32, 32][..], &[1; 64], &[2; 10]].concat().into(),
                    ..Default::default()
                },
                Frame {
                    mode: 1,
                    flags: 3,
                    target: Address::repeat_byte(0x11),
                    gas_limit: 50_000,
                    ..Default::default()
                },
                Frame {
                    mode: 2,
                    target: Address::repeat_byte(0x22),
                    gas_limit: 80_000,
                    state_gas_limit: 25_000,
                    value: U256::from(5),
                    data: Bytes::from_static(&[1, 2]),
                    ..Default::default()
                },
            ],
            max_fee: U256::from(u128::MAX),
            max_priority_fee_per_gas: U256::from(3),
            blob_versioned_hashes: vec![H256::repeat_byte(1)],
            ..Default::default()
        }
    }

    /// The call object of a frame transaction SHALL name no recipient, carry its frames,
    /// budget and nonce keys, and describe that same transaction, whatever the defaults.
    #[test]
    fn the_call_object_of_a_frame_transaction_describes_it() {
        let plain = frame_transaction();
        let with_nonce_keys = FrameTransaction {
            nonce_keys: vec![U256::one(), U256::MAX],
            ..frame_transaction()
        };
        for tx in [plain, with_nonce_keys] {
            let generic = GenericTransaction::from(Transaction::FrameTransaction(tx.clone()));
            assert_eq!(generic.to, TxKind::Create);
            assert_eq!(generic.from, tx.sender);
            assert_eq!(generic.max_fee, Some(tx.max_fee));
            assert_eq!(generic.nonce_keys, tx.nonce_keys);
            let frames: Vec<Frame> = generic
                .frames
                .iter()
                .flatten()
                .cloned()
                .map(Frame::from)
                .collect();
            assert_eq!(frames, tx.frames);
            assert!(generic.is_frame());
            let read = generic
                .to_frame_transaction(1, 1, U256::one())
                .expect("the same transaction");
            assert_eq!(read, tx);
        }
    }

    /// What a frame call object leaves out SHALL take the defaults, and `gas` SHALL bound what
    /// its frames may use. It reads as the frame transaction JSON does.
    #[test]
    fn a_frame_call_object_takes_the_defaults_and_is_bounded_by_its_gas() {
        let read = |json: serde_json::Value| -> GenericTransaction {
            serde_json::from_value(json).unwrap()
        };
        let object = serde_json::json!({
            "from": Address::repeat_byte(0x11),
            "frames": [{
                "mode": "0x2", "flags": "0x0", "target": Address::repeat_byte(0x22),
                "executionGas": "0x155d5", "stateGas": "0x7", "value": "0x1", "data": "0xab",
            }],
        });
        let tx = read(object.clone())
            .to_frame_transaction(9, 4, U256::from(6))
            .unwrap();
        let expected = FrameTransaction {
            chain_id: U256::from(9),
            nonce: 4,
            sender: Address::repeat_byte(0x11),
            frames: vec![Frame {
                mode: 2,
                target: Address::repeat_byte(0x22),
                gas_limit: 0x155d5,
                state_gas_limit: 7,
                value: U256::one(),
                data: Bytes::from_static(&[0xab]),
                ..Default::default()
            }],
            max_fee: U256::from(6),
            ..Default::default()
        };
        assert_eq!(tx, expected);

        let with_gas = |gas: u64| {
            let mut object = object.clone();
            object["gas"] = format!("{gas:#x}").into();
            read(object).to_frame_transaction(9, 4, U256::from(6))
        };
        let max_gas = expected.max_gas();
        assert_eq!(with_gas(max_gas).unwrap(), expected);
        assert_eq!(with_gas(u64::MAX).unwrap(), expected);
        let error = with_gas(max_gas - 1).unwrap_err().to_string();
        assert!(error.contains("above the limit"), "{error}");

        // Budgets past 64 bits in all are above every limit but the last.
        let mut object = object;
        object["frames"][0]["executionGas"] = "0xffffffffffffffff".into();
        object["gas"] = "0xfffffffffffffffe".into();
        let error = read(object).to_frame_transaction(9, 4, U256::zero());
        assert!(error.is_err());
    }

    /// A call object is one of a frame transaction only by its type or by a field that no
    /// other type has, and SHALL read as before without them.
    #[test]
    fn only_frame_fields_make_a_frame_call_object() {
        let read = |json: &str| serde_json::from_str::<GenericTransaction>(json).unwrap();
        for json in [
            r#"{"type":"0x6"}"#,
            r#"{"frames":[]}"#,
            r#"{"maxFee":"0x0"}"#,
            r#"{"nonceKeys":["0x0"]}"#,
        ] {
            assert!(read(json).is_frame(), "{json}");
        }
        for json in [
            r#"{}"#,
            r#"{"nonceKeys":[]}"#,
            r#"{"frames":null,"maxFee":null}"#,
            r#"{"type":"0x3","blobVersionedHashes":[],"maxFeePerGas":"0x1"}"#,
        ] {
            let call = read(json);
            assert!(!call.is_frame(), "{json}");
            assert_eq!((call.frames, call.max_fee), (None, None));
        }
    }

    #[test]
    fn deserialize_generic_transaction_with_unknown_type() {
        let generic_transaction: GenericTransaction = serde_json::from_str(
            r#"{"type":"0x7f","to":"0x6177843db3138ae69679A54b95cf345ED759450d"}"#,
        )
        .unwrap();
        assert_eq!(generic_transaction.r#type, TxType::default());
        assert!(
            serde_json::from_str::<GenericTransaction>(
                r#"{"type":"0x100","to":"0x6177843db3138ae69679A54b95cf345ED759450d"}"#
            )
            .is_err()
        );
    }

    /// Neither `data` nor `input` may be named twice, whether the two agree or not: the
    /// second is an error, as another field's is, and never replaces the first.
    #[test]
    fn deserialize_generic_transaction_refuses_a_repeated_data_or_input_field() {
        let parse = |fields: &str| {
            serde_json::from_str::<GenericTransaction>(&format!(
                r#"{{"to":"0x6177843db3138ae69679A54b95cf345ED759450d","unknown":[1],{fields}}}"#
            ))
            .map(|tx| tx.input)
        };
        for name in ["data", "input"] {
            for second in ["0x01", "0x02"] {
                let error = parse(&format!(r#""{name}":"0x01","{name}":"{second}""#))
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains(&format!("duplicate field `{name}`")),
                    "{error}"
                );
            }
            assert_eq!(
                parse(&format!(r#""{name}":"0x01""#)).unwrap().as_ref(),
                [0x01]
            );
            // A value that is no hex string is an error under either name.
            for value in ["null", "1", r#""zz""#] {
                assert!(parse(&format!(r#""{name}":{value}"#)).is_err(), "{value}");
            }
        }
        assert!(parse(r#""data":"0x01","input":"0x02""#).is_err());
        assert!(parse(r#""value":"0x1""#).unwrap().is_empty());
    }

    #[test]
    fn deserialize_generic_transaction_with_data_and_input_fields() {
        let generic_transaction = r#"{
            "type":"0x01",
            "nonce":"0x02",
            "to":"",
            "from":"0x6177843db3138ae69679A54b95cf345ED759450d",
            "gas":"0x5208",
            "value":"0x01",
            "input":"0x010203040506",
            "data":"0x010203040506",
            "gasPrice":"0x07",
            "accessList": [
                {
                    "address": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
                    "storageKeys": [
                        "0x000000000000000000000000000000000000000000000000000000000000000c",
                        "0x000000000000000000000000000000000000000000000000000000000000200b"
                    ]
                }
            ]
        }"#;
        let deserialized_generic_transaction = GenericTransaction {
            r#type: TxType::EIP2930,
            nonce: Some(2),
            to: TxKind::Create,
            from: Address::from_slice(
                &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
            ),
            gas: Some(0x5208),
            value: U256::from(1),
            input: Bytes::from(hex::decode("010203040506").unwrap()),
            gas_price: U256::from(7),
            max_priority_fee_per_gas: Default::default(),
            max_fee_per_gas: Default::default(),
            max_fee_per_blob_gas: Default::default(),
            access_list: vec![AccessListEntry {
                address: Address::from_slice(
                    &hex::decode("000f3df6d732807ef1319fb7b8bb8522d0beac02").unwrap(),
                ),
                storage_keys: vec![H256::from_low_u64_be(12), H256::from_low_u64_be(8203)],
            }],
            fee_token: None,
            blob_versioned_hashes: Default::default(),
            blobs: Default::default(),
            wrapper_version: None,
            chain_id: Default::default(),
            authorization_list: None,
            ..Default::default()
        };
        assert_eq!(
            deserialized_generic_transaction,
            serde_json::from_str(generic_transaction).unwrap()
        )
    }

    #[test]
    fn deserialize_eip4844_transaction() {
        let eip4844_transaction = r#"{
            "chainId":"0x01",
            "nonce":"0x02",
            "maxPriorityFeePerGas":"0x01",
            "maxFeePerGas":"0x01",
            "gas":"0x5208",
            "to":"0x6177843db3138ae69679A54b95cf345ED759450d",
            "value":"0x01",
            "input":"0x3033",
            "accessList": [
                {
                    "address": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
                    "storageKeys": [
                        "0x000000000000000000000000000000000000000000000000000000000000000c",
                        "0x000000000000000000000000000000000000000000000000000000000000200b"
                    ]
                }
            ],
            "maxFeePerBlobGas":"0x03",
            "blobVersionedHashes": [
                    "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "0x0000000000000000000000000000000000000000000000000000000000000002"
            ],
            "yParity":"0x0",
            "r": "0x01",
            "s": "0x02"
        }"#;
        let deserialized_eip4844_transaction = EIP4844Transaction {
            chain_id: 0x01,
            nonce: 0x02,
            to: Address::from_slice(
                &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
            ),
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 1,
            max_fee_per_blob_gas: U256::from(0x03),
            gas: 0x5208,
            value: U256::from(0x01),
            // 03 in hex is 0x3033, that's why the 'input' has that number.
            data: Bytes::from_static(b"03"),
            access_list: vec![(
                Address::from_slice(
                    &hex::decode("000f3df6d732807ef1319fb7b8bb8522d0beac02").unwrap(),
                ),
                vec![H256::from_low_u64_be(12), H256::from_low_u64_be(8203)],
            )],
            blob_versioned_hashes: vec![H256::from_low_u64_be(1), H256::from_low_u64_be(2)],
            signature_y_parity: 0u8.into(),
            signature_r: U256::from(0x01),
            signature_s: U256::from(0x02),
            ..Default::default()
        };

        assert_eq!(
            deserialized_eip4844_transaction,
            serde_json::from_str(eip4844_transaction).unwrap()
        )
    }

    #[test]
    fn serialize_deserialize_transaction() {
        let eip1559 = EIP1559Transaction {
            chain_id: 65536999,
            nonce: 1,
            max_priority_fee_per_gas: 1000,
            max_fee_per_gas: 2000,
            gas_limit: 21000,
            to: TxKind::Call(H160::from_str("0x000a52D537c4150ec274dcE3962a0d179B7E71B0").unwrap()),
            value: U256::from(100000),
            data: Bytes::from_static(b"03"),
            access_list: vec![(
                H160::from_str("0x000a52D537c4150ec274dcE3962a0d179B7E71B3").unwrap(),
                vec![H256::zero()],
            )],
            signature_y_parity: 1u8.into(),
            signature_r: U256::one(),
            signature_s: U256::zero(),
            ..Default::default()
        };
        let tx_to_serialize = Transaction::EIP1559Transaction(eip1559.clone());
        let serialized = serde_json::to_string(&tx_to_serialize).expect("Failed to serialize");

        let deserialized_tx: Transaction =
            serde_json::from_str(&serialized).expect("Failed to deserialize");

        assert!(deserialized_tx.tx_type() == TxType::EIP1559);

        if let Transaction::EIP1559Transaction(tx) = deserialized_tx {
            assert_eq!(tx, eip1559);
        }
    }

    #[test]
    fn serialize_deserialize_eip7702transaction() {
        let eip7702 = EIP7702Transaction {
            chain_id: 65536999,
            nonce: 1,
            max_priority_fee_per_gas: 1000,
            max_fee_per_gas: 2000,
            gas_limit: 21000,
            to: Address::from_str("0x000a52D537c4150ec274dcE3962a0d179B7E71B0").unwrap(),
            value: U256::from(100000),
            data: Bytes::from_static(b"03"),
            access_list: vec![],
            signature_y_parity: 1u8.into(),
            signature_r: U256::one(),
            signature_s: U256::zero(),
            authorization_list: vec![AuthorizationTuple {
                chain_id: U256::from(65536999),
                address: H160::from_str("0x000a52D537c4150ec274dcE3962a0d179B7E71B1").unwrap(),
                nonce: 2,
                y_parity: U256::one(),
                r_signature: U256::from(22),
                s_signature: U256::from(37),
            }],
            ..Default::default()
        };
        let tx_to_serialize = Transaction::EIP7702Transaction(eip7702.clone());
        let serialized = serde_json::to_string(&tx_to_serialize).expect("Failed to serialize");

        let deserialized_tx: Transaction =
            serde_json::from_str(&serialized).expect("Failed to deserialize");

        assert!(deserialized_tx.tx_type() == TxType::EIP7702);

        if let Transaction::EIP7702Transaction(tx) = deserialized_tx {
            assert_eq!(tx, eip7702);
        }
    }

    #[test]
    fn serialize_deserialize_privileged_l2_transaction() -> Result<(), RLPDecodeError> {
        let privileged_l2 = PrivilegedL2Transaction {
            chain_id: 65536999,
            nonce: 0,
            max_priority_fee_per_gas: 875000000,
            max_fee_per_gas: 875000000,
            gas_limit: 42000u64,
            to: TxKind::Call(
                Address::from_str("0x8943545177806ed17b9f23f0a21ee5948ecaa776").unwrap(),
            ),
            value: U256::from(500000000000000000000000000u128),
            data: Bytes::new(),
            access_list: vec![],
            from: Address::from_str("0x8943545177806ed17b9f23f0a21ee5948ecaa776").unwrap(),
            ..Default::default()
        };

        let encoded = PrivilegedL2Transaction::encode_to_vec(&privileged_l2);
        println!("encoded length: {}", encoded.len());
        assert_eq!(encoded.len(), privileged_l2.length());

        let deserialized_tx = PrivilegedL2Transaction::decode(&encoded)?;

        assert_eq!(deserialized_tx, privileged_l2);

        Ok(())
    }

    #[test]
    fn test_legacy_transaction_into_generic() {
        let legacy_tx = LegacyTransaction {
            nonce: 1,
            gas_price: U256::from(20_000_000_000u64),
            gas: 21000,
            to: TxKind::Call(
                Address::from_str("0x742d35Cc6634C0532925a3b844Bc454e4438f44e").unwrap(),
            ),
            value: U256::from(1_000_000_000_000_000_000u64),
            data: Bytes::default(),
            v: U256::from(27),
            r: U256::from(1),
            s: U256::from(1),
            ..Default::default()
        };

        let generic_tx: GenericTransaction = legacy_tx.into();
        assert_eq!(generic_tx.r#type, TxType::Legacy);
        assert_eq!(generic_tx.nonce, Some(1));
        assert_eq!(generic_tx.gas_price, U256::from(20_000_000_000u64));
        assert_eq!(generic_tx.gas, Some(21000));
        assert_eq!(generic_tx.max_priority_fee_per_gas, None);
        assert_eq!(generic_tx.max_fee_per_gas, None);
        assert_eq!(generic_tx.access_list.len(), 0);
        assert_eq!(generic_tx.chain_id, None);
    }

    #[test]
    fn test_eip2930_transaction_into_generic() {
        let access_list = vec![(
            Address::from_str("0x742d35Cc6634C0532925a3b844Bc454e4438f44e").unwrap(),
            vec![
                H256::from_str(
                    "0x1234567890123456789012345678901234567890123456789012345678901234",
                )
                .unwrap(),
            ],
        )];

        let eip2930_tx = EIP2930Transaction {
            chain_id: 1,
            nonce: 1,
            gas_price: U256::from(20_000_000_000u64),
            gas_limit: 21000,
            to: TxKind::Call(
                Address::from_str("0x742d35Cc6634C0532925a3b844Bc454e4438f44e").unwrap(),
            ),
            value: U256::from(1_000_000_000_000_000_000u64),
            data: Bytes::default(),
            access_list: access_list.clone(),
            signature_y_parity: 0u8.into(),
            signature_r: U256::from(1),
            signature_s: U256::from(1),
            ..Default::default()
        };

        let generic_tx: GenericTransaction = eip2930_tx.into();
        assert_eq!(generic_tx.r#type, TxType::EIP2930);
        assert_eq!(generic_tx.nonce, Some(1));
        assert_eq!(generic_tx.gas_price, U256::from(20_000_000_000u64));
        assert_eq!(generic_tx.gas, Some(21000));
        assert_eq!(generic_tx.max_priority_fee_per_gas, None);
        assert_eq!(generic_tx.max_fee_per_gas, None);
        assert_eq!(generic_tx.chain_id, Some(1));
        assert_eq!(generic_tx.access_list.len(), 1);
        assert_eq!(generic_tx.access_list[0].address, access_list[0].0);
        assert_eq!(generic_tx.access_list[0].storage_keys, access_list[0].1);
    }

    #[test]
    fn recover_address_rejects_high_s_signatures() {
        use ethrex_crypto::NativeCrypto;
        use k256::ecdsa::SigningKey;

        let crypto = NativeCrypto;

        // 1. Setup: Create a signer and a message
        // A random private key for testing
        let private_key = hex!("4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318");
        let signing_key = SigningKey::from_bytes(&private_key.into()).expect("Valid private key");

        // The message we want to sign
        let msg = b"Test message for high-s signature rejection";
        // Calculate the Keccak256 hash of the message (the payload)
        let payload = keccak(msg).to_fixed_bytes();

        // 2. Generate a valid low-s signature
        // k256's sign_prehash_recoverable produces canonical low-s signatures by default.
        let (signature, recovery_id) = signing_key
            .sign_prehash_recoverable(&payload)
            .expect("Signing failed");

        // 3. Construct the signature bytes (r||s||v, 65 bytes)
        let mut sig_bytes = [0u8; 65];
        sig_bytes[..64].copy_from_slice(&signature.to_bytes());
        sig_bytes[64] = recovery_id.to_byte();

        // 4. Verify that the valid low-s signature recovers the correct address
        // Calculate the expected address from the public key
        let uncompressed_pub = signing_key.verifying_key().to_encoded_point(false);
        let pub_hash = ethrex_crypto::keccak::keccak_hash(&uncompressed_pub.as_bytes()[1..]);
        let expected_address = Address::from_slice(&pub_hash[12..]);

        let recovered = crypto
            .recover_signer(&sig_bytes, &payload)
            .expect("Valid low-s signature should recover successfully");
        assert_eq!(recovered, expected_address, "Recovered address mismatch");

        // 5. Create a high-s signature: s' = N - s
        // The curve order N for secp256k1
        let n = U256::from_big_endian(&hex!(
            "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141"
        ));
        let s = U256::from_big_endian(&sig_bytes[32..64]);

        // Ensure the generated signature was indeed low-s (standard requirement)
        let half_n = n / 2;
        assert!(
            s <= half_n,
            "Generated signature was not low-s, cannot test high-s rejection"
        );

        // Calculate high-s
        let s_high = n - s;

        let mut sig_high_bytes = sig_bytes;
        // Replace s with s_high
        sig_high_bytes[32..64].copy_from_slice(&s_high.to_big_endian());
        // When flipping s to -s mod N, we must also flip the recovery ID (v) to maintain validity of the point R
        sig_high_bytes[64] ^= 1;

        // 6. Verify that the high-s signature is rejected
        // EIP-2 requires rejecting s > N/2 to prevent malleability
        assert!(
            crypto.recover_signer(&sig_high_bytes, &payload).is_err(),
            "High-s signature should be rejected (EIP-2 compliance)"
        );
    }

    #[test]
    fn encode_decode_low_size_tx() {
        let tx = Transaction::EIP2930Transaction(EIP2930Transaction::default());
        // Encode a separate copy so the original's cached_canonical stays uninit,
        // avoiding a false PartialEq mismatch with the decoded (uncached) tx.
        let tx_to_encode = tx.clone();
        let encoded = tx_to_encode.encode_to_vec();
        let decoded_tx = Transaction::decode(&encoded).unwrap();
        assert_eq!(tx, decoded_tx);
    }

    #[test]
    fn test_eip1559_simple_transfer_size() {
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction::default());
        assert_eq!(tx.encode_to_vec().len(), EIP1559_DEFAULT_SERIALIZED_LENGTH);
    }

    #[test]
    fn rlp_encode_and_length_ignore_stale_cached_canonical_bytes() {
        use crate::types::BlockBody;

        let eip1559 = EIP1559Transaction {
            chain_id: 1,
            nonce: 7,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 30_000_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x42)),
            value: U256::from(12345),
            data: Bytes::from(vec![0xab; 100]),
            signature_r: U256::from(1),
            signature_s: U256::from(2),
            ..Default::default()
        };
        // Populate `cached_canonical` with deliberately stale bytes of a completely different length.
        let _ = eip1559.cached_canonical.set(vec![0xff; 999]);
        let tx = Transaction::EIP1559Transaction(eip1559);

        let encoded = tx.encode_to_vec();
        assert_eq!(
            encoded.len(),
            tx.length(),
            "encoded byte length must always equal RLPEncode::length even with stale cached_canonical"
        );
        let decoded = Transaction::decode(&encoded).expect("transaction RLP decodes cleanly");
        assert_eq!(decoded, tx);

        // Verify `Vec<Transaction>` inside `BlockBody` encodes valid RLP with matching list length
        // and round-trips cleanly.
        let body = BlockBody {
            transactions: vec![tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let encoded_body = body.encode_to_vec();
        assert_eq!(encoded_body.len(), body.length());
        let decoded_body =
            BlockBody::decode(&encoded_body).expect("block body RLP round-trips cleanly");
        assert_eq!(decoded_body, body);
    }

    // ── Frame Transaction (EIP-8141) tests ──

    fn make_test_frame_tx() -> FrameTransaction {
        FrameTransaction {
            chain_id: U256::one(),
            nonce_keys: vec![],
            nonce: 42,
            sender: Address::from_low_u64_be(0xABCD),
            frames: vec![
                Frame {
                    mode: FrameMode::Verify as u8,
                    flags: 0x03, // APPROVE_PAYMENT_AND_EXECUTION
                    target: Address::from_low_u64_be(0xABCD),
                    gas_limit: 100_000,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::from_static(b"verify_data"),
                },
                Frame {
                    mode: FrameMode::Sender as u8,
                    flags: 0x00,
                    target: Address::from_low_u64_be(0x1234),
                    gas_limit: 200_000,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::from_static(b"call_data"),
                },
            ],
            // 0.01 ETH: a budget of 30 gwei over ~330k gas.
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
        }
    }

    #[test]
    fn atomic_batch_flag_valid_on_default_and_sender_frames() {
        // Per EIP-8141 the atomic batch flag is valid on DEFAULT and SENDER
        // frames, and a batch never contains a VERIFY frame.
        let mut tx = make_test_frame_tx();
        tx.frames = vec![
            Frame {
                mode: FrameMode::Default as u8,
                flags: 0x04, // atomic batch
                target: Address::from_low_u64_be(0xB0B),
                gas_limit: 21_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
            Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x04, // atomic batch
                target: Address::from_low_u64_be(0xB0B),
                gas_limit: 21_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
            Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x00, // terminator: no flag
                target: Address::from_low_u64_be(0xCAFE),
                gas_limit: 21_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
        ];
        assert!(tx.validate_static_constraints().is_ok());
    }

    #[test]
    fn atomic_batch_flag_on_last_frame_still_invalid() {
        let mut tx = make_test_frame_tx();
        tx.frames = vec![Frame {
            mode: FrameMode::Sender as u8,
            flags: 0x04,
            target: Address::from_low_u64_be(0xCAFE),
            gas_limit: 21_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::new(),
        }];
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("atomic batch flag on last frame"), "{err}");
    }

    #[test]
    fn test_frame_rlp_roundtrip() {
        let frame = Frame {
            mode: FrameMode::Verify as u8,
            flags: 0x03,
            target: Address::from_low_u64_be(0x1234),
            gas_limit: 50_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from_static(b"hello"),
        };
        let encoded = frame.encode_to_vec();
        let decoded = Frame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);
    }

    /// Every frame names a 20-byte target: the empty byte string that once stood
    /// for the sender does not decode, nor does a target of any other length, and a
    /// frame whose target is the sender carries its address.
    #[test]
    fn a_frame_target_decodes_only_as_twenty_bytes() {
        let frame = Frame {
            mode: FrameMode::Default as u8,
            flags: 0x00,
            target: Address::from_low_u64_be(0x1234),
            gas_limit: 10_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from_static(b"deploy"),
        };
        let encoded = frame.encode_to_vec();
        assert_eq!(Frame::decode(&encoded).unwrap(), frame);
        // `[mode, flags, target, [execution, state], value, data]` with the target
        // replaced by `target_rlp`.
        let with_target = |target_rlp: &[u8]| {
            let mut buf = Vec::new();
            Encoder::new(&mut buf)
                .encode_field(&0u64)
                .encode_field(&0u64)
                .encode_raw(target_rlp)
                .encode_field(&(10_000u64, 0u64))
                .encode_field(&U256::zero())
                .encode_field(&Bytes::from_static(b"deploy"))
                .finish();
            buf
        };
        let mut twenty = vec![0x94];
        twenty.extend_from_slice(frame.target.as_bytes());
        assert_eq!(with_target(&twenty), encoded);
        assert!(Frame::decode(&with_target(&[0x80])).is_err());
        let mut nineteen = vec![0x93];
        nineteen.extend_from_slice(&frame.target.as_bytes()[1..]);
        assert!(Frame::decode(&with_target(&nineteen)).is_err());
        let mut twenty_one = vec![0x95, 0x00];
        twenty_one.extend_from_slice(frame.target.as_bytes());
        assert!(Frame::decode(&with_target(&twenty_one)).is_err());
        // The empty target does not decode inside a transaction either.
        let tx = make_test_frame_tx();
        let raw = tx.encode_to_vec();
        let target_at = raw
            .windows(21)
            .position(|window| window == [&[0x94u8][..], tx.sender.as_bytes()].concat())
            .unwrap();
        let mut with_empty = raw[..target_at].to_vec();
        with_empty.push(0x80);
        with_empty.extend_from_slice(&raw[target_at + 21..]);
        assert!(FrameTransaction::decode(&with_empty).is_err());
    }

    #[test]
    fn test_frame_mode_with_flags_rlp_roundtrip() {
        // Test basic modes
        for mode_val in [0u8, 1, 2] {
            let frame = Frame {
                mode: mode_val,
                flags: if mode_val == 1 { 0x03 } else { 0x00 },
                target: Address::from_low_u64_be(0x1234),
                gas_limit: 50_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            };
            let encoded = frame.encode_to_vec();
            let decoded = Frame::decode(&encoded).unwrap();
            assert_eq!(frame, decoded);
        }
        // Test mode with scope restriction (bits 0-1 of flags) and atomic batch (bit 2 of flags)
        let frame = Frame {
            mode: 2,            // SENDER
            flags: 0x01 | 0x04, // scope=1 + atomic_batch
            target: Address::from_low_u64_be(0x1234),
            gas_limit: 50_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::new(),
        };
        assert_eq!(frame.execution_mode(), FrameMode::Sender);
        assert_eq!(frame.scope_restriction(), 1);
        assert!(frame.is_atomic_batch());
        let encoded = frame.encode_to_vec();
        let decoded = Frame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);
    }

    #[test]
    fn frame_rlp_roundtrip_preserves_value() {
        let frame = Frame {
            mode: FrameMode::Sender as u8,
            flags: 0x00,
            target: Address::from_low_u64_be(0xCAFE),
            gas_limit: 100_000,
            state_gas_limit: 0,
            value: U256::from(1_000_000_000_000_000u64), // 0.001 ETH
            data: Bytes::from_static(b"hello"),
        };
        let encoded = frame.encode_to_vec();
        let decoded = Frame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);
        assert_eq!(decoded.value, U256::from(1_000_000_000_000_000u64));
    }

    #[test]
    fn test_frame_transaction_rlp_roundtrip() {
        let tx = make_test_frame_tx();
        let encoded = tx.encode_to_vec();
        let decoded = FrameTransaction::decode(&encoded).unwrap();
        assert_eq!(tx, decoded);
    }

    #[test]
    fn test_frame_transaction_canonical_roundtrip() {
        let tx = Transaction::FrameTransaction(make_test_frame_tx());
        let encoded = tx.encode_canonical_to_vec();
        let decoded = Transaction::decode_canonical(&encoded).unwrap();
        // Compare hashes since OnceCell cached state differs after encode
        assert_eq!(
            tx.hash(&ethrex_crypto::NativeCrypto),
            decoded.hash(&ethrex_crypto::NativeCrypto)
        );
        // Also verify core fields match
        assert_eq!(tx.tx_type(), decoded.tx_type());
        assert_eq!(tx.nonce(), decoded.nonce());
        assert_eq!(tx.chain_id(), decoded.chain_id());
    }

    #[test]
    fn test_frame_transaction_sig_hash_covers_all_frame_data() {
        // Updated for frame data is NO LONGER elided.
        let tx = make_test_frame_tx();
        let hash1 = tx.compute_sig_hash();

        // Changing VERIFY frame data now DOES change the sig_hash.
        let mut tx2 = tx.clone();
        tx2.frames[0].data = Bytes::from_static(b"completely_different_verify_data");
        let hash2 = tx2.compute_sig_hash();
        assert_ne!(hash1, hash2);

        // Changing SENDER frame data also produces a different hash.
        let mut tx3 = tx;
        tx3.frames[1].data = Bytes::from_static(b"different_call_data");
        let hash3 = tx3.compute_sig_hash();
        assert_ne!(hash1, hash3);
    }

    #[test]
    fn test_frame_transaction_accessor_methods() {
        let frame_tx = make_test_frame_tx();
        let tx = Transaction::FrameTransaction(frame_tx);

        assert_eq!(tx.tx_type(), TxType::Frame);
        assert_eq!(tx.nonce(), 42);
        assert_eq!(tx.chain_id(), Some(U256::one()));
        assert_eq!(tx.to(), TxKind::Call(Address::from_low_u64_be(0xABCD)));
        assert_eq!(tx.value(), U256::zero());
        assert_eq!(tx.data(), &Bytes::new());
        assert!(tx.access_list().is_empty());
        assert!(tx.authorization_list().is_none());
        assert_eq!(tx.max_priority_fee(), Some(U256::from(1_000_000_000u64)));
        // EIP-8141: one `max_fee` budget, no per-gas or per-blob-gas caps.
        assert_eq!(tx.max_fee_per_gas(), None);
        assert_eq!(tx.max_fee_per_blob_gas(), None);
        assert_eq!(tx.gas_fee_cap(), U256::from(10_000_000_000_000_000u64));
        assert!(!tx.is_contract_creation());
        // sender returns explicit sender, no ECDSA
        assert_eq!(
            tx.sender(&ethrex_crypto::NativeCrypto).unwrap(),
            Address::from_low_u64_be(0xABCD)
        );
        // gas_limit = intrinsic + calldata_cost + sum(frame.gas_limit)
        assert!(tx.gas_limit() >= 300_000); // at least sum of frame gas limits
    }

    #[test]
    fn test_frame_transaction_hash_uses_oncecell() {
        let tx = Transaction::FrameTransaction(make_test_frame_tx());
        let h1 = tx.hash(&ethrex_crypto::NativeCrypto);
        let h2 = tx.hash(&ethrex_crypto::NativeCrypto);
        assert_eq!(h1, h2);
    }

    #[test]
    fn frame_transaction_rlp_roundtrip_preserves_fields() {
        let tx = make_test_frame_tx();
        let mut buf = Vec::new();
        tx.encode(&mut buf);
        let (decoded, rest) = FrameTransaction::decode_unfinished(&buf).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.chain_id, tx.chain_id);
        assert_eq!(decoded.nonce_keys, tx.nonce_keys);
        assert_eq!(decoded.nonce, tx.nonce);
        assert_eq!(decoded.sender, tx.sender);
    }

    #[test]
    fn frame_transaction_variant_is_exposed_on_transaction_enum() {
        let tx = Transaction::FrameTransaction(make_test_frame_tx());
        assert!(matches!(tx, Transaction::FrameTransaction(_)));
    }

    #[test]
    fn frame_transaction_serializes_proof_frames_among_its_frames() {
        // A proof travels in its frame's data: the RPC object has no separate
        // signature list, and the proof frame is serialized like any other frame.
        let tx = make_test_frame_tx_with_proof();
        let json = serde_json::to_value(&tx).unwrap();
        assert!(json.get("signatures").is_none());
        let frames = json
            .get("frames")
            .expect("frames field present")
            .as_array()
            .expect("frames serialized as an array");
        assert_eq!(frames.len(), tx.frames.len());
        assert_eq!(frames[0].get("mode").unwrap(), "0x3");
        assert_eq!(
            frames[0].get("data").unwrap().as_str().unwrap().len(),
            2 + 2 * tx.frames[0].data.len()
        );
    }

    /// `tx`'s JSON with its sender as `from`, as the RPC transaction object holds it.
    fn frame_tx_json(tx: &FrameTransaction) -> serde_json::Value {
        let mut json = serde_json::to_value(tx).unwrap();
        json["from"] = serde_json::json!(format!("{:#x}", tx.sender));
        json
    }

    /// Every frame transaction that decodes SHALL read back from its JSON as the same
    /// transaction, down to its payload hash: the official vectors, and one with a value,
    /// blobs and nonce keys, whose chain id, a `uint256`, passes 64 bits.
    #[test]
    fn frame_transactions_read_back_from_json() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(TRANSACTION_HASH_VECTORS).unwrap();
        let mut txs: Vec<FrameTransaction> = vectors.iter().map(decode_vector).collect();
        assert_eq!(txs.len(), 11);
        let mut every_field = make_test_frame_tx_with_proof();
        every_field.chain_id = U256::MAX;
        every_field.frames[2].value = U256::from(u64::MAX) + 1;
        every_field.frames[2].state_gas_limit = u64::MAX;
        every_field.nonce_keys = vec![U256::zero(), U256::MAX];
        every_field.max_fee = U256::from(u128::MAX);
        every_field.max_priority_fee_per_gas = U256::from(u128::MAX);
        every_field.blob_versioned_hashes = vec![H256::repeat_byte(1), H256::repeat_byte(2)];
        txs.push(every_field);

        for tx in txs {
            let json = frame_tx_json(&tx);
            let read: FrameTransaction = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(read, tx);
            assert_eq!(
                read.payload_hash(&NativeCrypto),
                tx.payload_hash(&NativeCrypto)
            );
            assert_eq!(
                serde_json::from_value::<Transaction>(json).unwrap(),
                Transaction::FrameTransaction(tx)
            );
        }
    }

    /// The fields a frame transaction's JSON may leave out SHALL read as empty when they
    /// are, and the sender SHALL read from `from` or `sender`.
    #[test]
    fn frame_transaction_json_reads_with_its_optional_fields_left_out() {
        let tx = make_test_frame_tx();
        let json = frame_tx_json(&tx);
        assert!(json.get("nonceKeys").is_none());
        assert_eq!(json["blobVersionedHashes"], serde_json::json!([]));

        let read = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut json = json.clone();
            edit(&mut json);
            serde_json::from_value::<FrameTransaction>(json).unwrap()
        };
        let remove = |json: &mut serde_json::Value, key: &str| {
            json.as_object_mut().unwrap().remove(key).unwrap()
        };
        assert_eq!(read(&|_| ()), tx);
        assert_eq!(read(&|json| json["nonceKeys"] = serde_json::json!([])), tx);
        assert_eq!(read(&|json| drop(remove(json, "blobVersionedHashes"))), tx);
        assert_eq!(
            read(&|json| {
                let from = remove(json, "from");
                json["sender"] = from;
            }),
            tx
        );
        assert_eq!(read(&|json| json["sender"] = json["from"].clone()), tx);
        // Nothing the transaction implies is needed to read it.
        assert_eq!(
            read(&|json| {
                for key in ["gas", "gasPrice", "to", "value", "input"] {
                    remove(json, key);
                }
            }),
            tx
        );
        // The largest mode and flags are read as they are, as from RLP.
        let largest = read(&|json| {
            json["frames"][0]["mode"] = serde_json::json!("0xff");
            json["frames"][0]["flags"] = serde_json::json!("0xff");
        });
        assert_eq!(
            (largest.frames[0].mode, largest.frames[0].flags),
            (255, 255)
        );
    }

    /// A frame transaction's JSON with a field missing, malformed or past the width it has
    /// in the transaction SHALL be rejected, never read as another transaction.
    #[test]
    fn malformed_frame_transaction_json_is_rejected() {
        use serde_json::{Value, json};
        let tx = make_test_frame_tx_with_proof();
        let valid = frame_tx_json(&tx);
        assert_eq!(
            serde_json::from_value::<FrameTransaction>(valid.clone()).unwrap(),
            tx
        );
        let rejected = |what: &str, expected: &str, edit: &dyn Fn(&mut Value)| {
            let mut json = valid.clone();
            edit(&mut json);
            assert_ne!(json, valid, "{what}: nothing changed");
            for error in [
                serde_json::from_value::<FrameTransaction>(json.clone()).map(drop),
                serde_json::from_value::<Transaction>(json).map(drop),
            ] {
                let error = error.expect_err(what).to_string();
                assert!(error.contains(expected), "{what}: {error}");
            }
        };

        // 2**8 would be read as DEFAULT, and 2**8 + 3 as flags that approve, if truncated.
        for (key, value) in [("mode", "0x100"), ("flags", "0x103")] {
            rejected(key, "Failed to deserialize u8 value", &|json| {
                json["frames"][1][key] = json!(value)
            });
        }
        let two_pow_64 = json!("0x10000000000000000");
        for key in ["executionGas", "stateGas"] {
            rejected(key, "Failed to deserialize u64 value", &|json| {
                json["frames"][1][key] = two_pow_64.clone()
            });
        }
        rejected("nonce", "nonce value overflows u64", &|json| {
            json["nonce"] = two_pow_64.clone()
        });
        rejected("chainId", "", &|json| {
            json["chainId"] = json!(format!("0x1{}", "0".repeat(64)))
        });
        let two_pow_128 = json!("0x100000000000000000000000000000000");
        for key in ["maxFee", "maxPriorityFeePerGas"] {
            rejected(key, &format!("{key} value exceeds 128 bits"), &|json| {
                json[key] = two_pow_128.clone()
            });
        }
        for key in [
            "chainId",
            "nonce",
            "from",
            "frames",
            "maxFee",
            "maxPriorityFeePerGas",
        ] {
            rejected(key, &format!("Missing field: {key}"), &|json| {
                json.as_object_mut().unwrap().remove(key).unwrap();
            });
        }
        // The target included, which every frame names: null is none.
        for key in [
            "mode",
            "flags",
            "target",
            "executionGas",
            "stateGas",
            "value",
            "data",
        ] {
            rejected(key, &format!("missing field `{key}`"), &|json| {
                let frame = json["frames"][1].as_object_mut().unwrap();
                frame.remove(key).unwrap();
            });
        }
        rejected("two senders", "from and sender are different", &|json| {
            json["sender"] = json!(format!("{:#x}", Address::repeat_byte(0x5e)))
        });
        // The key length of a claim is 32 to 64.
        rejected("claim", "Frame proof claim", &|json| {
            json["frames"][0]["data"] = json!("0x1f20")
        });
        for (key, value) in [
            ("target", json!("0x1234")),
            ("target", Value::Null),
            ("value", json!("0xzz")),
            ("data", json!("0x0")),
            ("mode", json!(1)),
        ] {
            rejected(key, "", &|json| json["frames"][1][key] = value.clone());
        }
        for (key, value) in [
            ("frames", Value::Null),
            ("nonceKeys", json!("0x1")),
            ("nonceKeys", Value::Null),
            ("blobVersionedHashes", json!(["0x01"])),
            ("blobVersionedHashes", Value::Null),
            ("from", json!("0x1234")),
        ] {
            rejected(key, "", &|json| json[key] = value.clone());
        }
    }

    fn make_frame_tx_with_gas_limits(limits: Vec<u64>) -> FrameTransaction {
        let frames = limits
            .into_iter()
            .map(|gl| Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x00,
                target: Address::from_low_u64_be(0x1234),
                gas_limit: gl,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            })
            .collect();
        FrameTransaction {
            chain_id: U256::one(),
            nonce_keys: vec![],
            nonce: 0,
            sender: Address::from_low_u64_be(0xABCD),
            frames,
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
        }
    }

    /// A transaction with one frame per entry of `limits`, each with that state
    /// budget and no execution budget.
    fn make_frame_tx_with_state_gas_limits(limits: Vec<u64>) -> FrameTransaction {
        let mut tx = make_frame_tx_with_gas_limits(vec![0; limits.len()]);
        for (frame, limit) in tx.frames.iter_mut().zip(limits) {
            frame.state_gas_limit = limit;
        }
        tx
    }

    /// Set the state budget of the last frame of `tx` so that `max_gas` is
    /// `TX_MAX_TOTAL_GAS_LIMIT + excess`. The calldata floor counts a budget at the
    /// size of its type, whatever its value, so it is the one the budget was
    /// computed against.
    fn fill_state_budget_to_the_total_cap(tx: &mut FrameTransaction, excess: u64) {
        let last = tx.frames.len() - 1;
        tx.frames[last].state_gas_limit = 0;
        let others: u64 = tx.frames[..last].iter().map(|f| f.state_gas_limit).sum();
        let budget = FRAME_TX_MAX_TOTAL_GAS_LIMIT - tx.execution_reservation() - others + excess;
        tx.frames[last].state_gas_limit = budget;
    }

    #[test]
    fn max_gas_at_the_total_cap_is_accepted_and_one_above_is_rejected() {
        // The execution side dominates: one frame's execution budget is far above the
        // calldata floor.
        let mut at_cap = make_frame_tx_with_gas_limits(vec![1_000_000]);
        fill_state_budget_to_the_total_cap(&mut at_cap, 0);
        assert!(at_cap.intrinsic_gas() + 1_000_000 > at_cap.calldata_floor_total());
        assert_eq!(at_cap.max_gas(), u64::from(u32::MAX));
        assert_eq!(at_cap.validate_static_constraints(), Ok(()));

        let mut above = make_frame_tx_with_gas_limits(vec![1_000_000]);
        fill_state_budget_to_the_total_cap(&mut above, 1);
        assert_eq!(above.max_gas(), u64::from(u32::MAX) + 1);
        let err = above.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("TX_MAX_TOTAL_GAS_LIMIT"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn the_total_cap_counts_the_state_budgets_over_the_calldata_floor() {
        // The calldata floor dominates: a frame with 10,000 bytes of data and no
        // execution budget. `max_gas` is then the floor plus the state budgets, which
        // the cap bounds as it bounds the execution side.
        let data_frame = |state_gas_limit: u64| Frame {
            mode: FrameMode::Sender as u8,
            flags: 0,
            target: Address::from_low_u64_be(0x1234),
            gas_limit: 0,
            state_gas_limit,
            value: U256::zero(),
            data: Bytes::from(vec![0u8; 10_000]),
        };
        let mut at_cap = make_frame_tx_with_gas_limits(vec![]);
        at_cap.frames = vec![data_frame(0), data_frame(0)];
        fill_state_budget_to_the_total_cap(&mut at_cap, 0);
        assert!(at_cap.calldata_floor_total() > at_cap.intrinsic_gas());
        assert_eq!(at_cap.max_gas(), u64::from(u32::MAX));
        assert_eq!(at_cap.validate_static_constraints(), Ok(()));

        let mut above = at_cap.clone();
        above.frames[1].state_gas_limit += 1;
        let err = above.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("TX_MAX_TOTAL_GAS_LIMIT"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn state_budgets_cannot_wrap_the_total_gas_under_its_cap() {
        // One budget of 2**64 - 1, two that sum past 2**64, and sixty-four of
        // 2**64 - 1: every one is over the cap, however a 64-bit sum would wrap.
        for limits in [
            vec![u64::MAX],
            vec![u64::MAX / 2 + 1, u64::MAX / 2 + 1],
            vec![u64::MAX; FRAME_TX_MAX_FRAMES],
            vec![u64::from(u32::MAX), u64::from(u32::MAX)],
        ] {
            let tx = make_frame_tx_with_state_gas_limits(limits.clone());
            let err = tx.validate_static_constraints().unwrap_err();
            assert!(
                err.contains("TX_MAX_TOTAL_GAS_LIMIT"),
                "{limits:?}: unexpected error: {err}"
            );
        }
        assert_eq!(FRAME_TX_MAX_TOTAL_GAS_LIMIT, 4_294_967_295);
    }

    #[test]
    fn fee_fields_below_two_to_the_128_are_accepted() {
        let mut tx = make_frame_tx_with_gas_limits(vec![21_000]);
        tx.max_fee = U256::from(u128::MAX);
        tx.max_priority_fee_per_gas = U256::from(u128::MAX);
        assert_eq!(tx.validate_static_constraints(), Ok(()));
        // They decode back in full.
        let encoded = Transaction::FrameTransaction(tx.clone()).encode_canonical_to_vec();
        assert_eq!(
            Transaction::decode_canonical(&encoded),
            Ok(Transaction::FrameTransaction(tx))
        );
    }

    #[test]
    fn fee_fields_at_two_to_the_128_are_rejected() {
        let at_bound = U256::from(u128::MAX) + U256::one();
        let mut tx = make_frame_tx_with_gas_limits(vec![21_000]);
        tx.max_fee = at_bound;
        assert_eq!(
            tx.validate_static_constraints(),
            Err("max_fee must be below 2**128".to_string())
        );
        let mut tx = make_frame_tx_with_gas_limits(vec![21_000]);
        tx.max_priority_fee_per_gas = at_bound;
        assert_eq!(
            tx.validate_static_constraints(),
            Err("max_priority_fee_per_gas must be below 2**128".to_string())
        );
        let mut tx = make_frame_tx_with_gas_limits(vec![21_000]);
        tx.max_fee = U256::MAX;
        tx.max_priority_fee_per_gas = U256::MAX;
        assert!(tx.validate_static_constraints().is_err());
    }

    /// Decodes a frame transaction with the given RLP list `[max_fee, max_priority_fee_per_gas]`
    /// among the fields of a valid one.
    fn decode_with_fees(encoded_fees: &[u8]) -> Result<Transaction, RLPDecodeError> {
        let tx = make_frame_tx_with_gas_limits(vec![21_000]);
        let mut encoded = vec![TxType::Frame as u8];
        Encoder::new(&mut encoded)
            .encode_field(&tx.chain_id)
            .encode_field(&tx.nonce_keys)
            .encode_field(&tx.nonce)
            .encode_field(&tx.sender)
            .encode_field(&tx.frames)
            .encode_raw(encoded_fees)
            .encode_field(&tx.blob_versioned_hashes)
            .finish();
        Transaction::decode_canonical(&encoded)
    }

    #[test]
    fn fee_fields_wider_than_128_bits_do_not_decode() {
        let max = u128::MAX;
        assert!(decode_with_fees(&(max, max).encode_to_vec()).is_ok());

        // 2**128, the largest 256-bit value and 2**256, which only a byte string holds.
        let two_to_the_256 = Bytes::from([vec![1], vec![0; 32]].concat());
        for wide in [
            (U256::from(max) + 1).encode_to_vec(),
            U256::MAX.encode_to_vec(),
            two_to_the_256.encode_to_vec(),
        ] {
            for (field, fees) in [
                ("max_fee", [wide.clone(), 1u64.encode_to_vec()]),
                (
                    "max_priority_fee_per_gas",
                    [max.encode_to_vec(), wide.clone()],
                ),
            ] {
                let mut encoded_fees = Vec::new();
                Encoder::new(&mut encoded_fees)
                    .encode_raw(&fees[0])
                    .encode_raw(&fees[1])
                    .finish();
                // The error names the field, which is how a client's rejection is told
                // to be of the fee cap or of the priority fee.
                assert_eq!(
                    decode_with_fees(&encoded_fees),
                    Err(RLPDecodeError::Custom(format!(
                        "Error decoding field '{field}' of type u128: exceeds 128 bits"
                    ))),
                    "{} bytes of {field}",
                    wide.len() - 1
                );
            }
        }
    }

    /// A fee that is missing, cut short, not a canonical integer or a list does not decode
    /// either, but its error is not the one of a fee wider than 128 bits.
    #[test]
    fn a_malformed_fee_field_does_not_exceed_128_bits() {
        // The 17 bytes of 2**128 with a leading zero, and in the long form of a string, which
        // is for 56 bytes or more.
        let zero_and_wide = [vec![0x92, 0, 1], vec![0; 16]].concat();
        let long_form = [vec![0xb8, 17, 1], vec![0; 16]].concat();
        let items: [(&[u8], &str); 8] = [
            (&[], "InvalidLength"),
            (&[0x91, 1, 0], "InvalidLength"),
            (&[0xb8], "InvalidLength"),
            (&[0x00], "MalformedData"),
            (&[0x81, 0x01], "MalformedData"),
            (&zero_and_wide, "MalformedData"),
            (&long_form, "MalformedData"),
            (&[0xc0], "UnexpectedList"),
        ];
        for (item, reason) in items {
            for (field, fees) in [
                ("max_fee", item.to_vec()),
                ("max_priority_fee_per_gas", [&[0x01][..], item].concat()),
            ] {
                let mut encoded_fees = Vec::new();
                Encoder::new(&mut encoded_fees).encode_raw(&fees).finish();
                assert_eq!(
                    decode_with_fees(&encoded_fees),
                    Err(RLPDecodeError::Custom(format!(
                        "Error decoding field '{field}' of type u128: {reason}"
                    ))),
                    "{field} encoded as {item:02x?}"
                );
            }
        }
    }

    #[test]
    fn execution_gas_above_the_transaction_cap_is_rejected() {
        // EIP-7825 caps the intrinsic cost plus the frames' execution budgets.
        let tx = make_frame_tx_with_gas_limits(vec![FRAME_TX_MAX_GAS_LIMIT]);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("TX_MAX_GAS_LIMIT"), "unexpected error: {err}");
    }

    #[test]
    fn non_empty_nonce_keys_are_rejected() {
        let mut tx = make_frame_tx_with_gas_limits(vec![21_000]);
        tx.nonce_keys = vec![U256::zero()];
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("nonce_keys must be empty"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn nonce_at_u64_max_is_rejected() {
        let mut tx = make_frame_tx_with_gas_limits(vec![21_000]);
        tx.nonce = u64::MAX;
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("nonce must be below"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn empty_frames_list_is_rejected_by_count_check_not_gas_check() {
        // The frame-count check fires before the gas-limit accumulator runs,
        // so an empty frame list surfaces the count error, not a gas error.
        let tx = make_frame_tx_with_gas_limits(vec![]);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("between 1 and"), "unexpected error: {err}");
    }

    #[test]
    fn sig_hash_covers_frame_value() {
        // Changing `value` on any frame (SENDER or VERIFY) must change the
        // canonical signature hash (all frame data covered).
        let tx = make_test_frame_tx();
        let baseline = tx.compute_sig_hash();

        let mut with_sender_value = tx.clone();
        with_sender_value.frames[1].value = U256::from(1u64);
        assert_ne!(
            baseline,
            with_sender_value.compute_sig_hash(),
            "sig_hash must change when a SENDER frame's value changes"
        );

        let mut with_verify_value = tx.clone();
        with_verify_value.frames[0].value = U256::from(1u64);
        assert_ne!(
            baseline,
            with_verify_value.compute_sig_hash(),
            "sig_hash must change when a VERIFY frame's value changes"
        );

        // VERIFY.data is now covered too (EIP-8141 removed elision).
        let mut with_verify_data = tx;
        with_verify_data.frames[0].data = Bytes::from_static(b"different_verify_data");
        assert_ne!(
            baseline,
            with_verify_data.compute_sig_hash(),
            "VERIFY.data is now covered by sig_hash (no longer elided)"
        );
    }

    /// Helper: a minimal frame transaction carrying `frames`, valid in every
    /// respect the test in question is not exercising.
    fn frame_tx_with(frames: Vec<Frame>) -> FrameTransaction {
        FrameTransaction {
            chain_id: U256::one(),
            nonce_keys: vec![],
            nonce: 0,
            sender: Address::from_low_u64_be(0xABCD),
            frames,
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
        }
    }

    #[test]
    fn validate_static_constraints_rejects_expiry_verifier_frame_with_state_gas() {
        // The expiry verifier creates no state, so its frame must declare no
        // state-gas budget. Everything else about this frame is well formed, so a
        // failure here can only come from the state budget.
        let tx = frame_tx_with(vec![Frame {
            mode: FrameMode::Verify as u8,
            flags: 0,
            target: frame_tx_expiry_verifier(),
            gas_limit: 100_000,
            state_gas_limit: 1,
            value: U256::zero(),
            data: Bytes::from(vec![0u8; FRAME_TX_EXPIRY_DATA_LENGTH]),
        }]);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("expiry verifier frame must have state_gas_limit == 0"),
            "unexpected error: {err}"
        );

        // The same frame with a zero state budget passes this rule.
        let ok = frame_tx_with(vec![Frame {
            mode: FrameMode::Verify as u8,
            flags: 0,
            target: frame_tx_expiry_verifier(),
            gas_limit: 100_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from(vec![0u8; FRAME_TX_EXPIRY_DATA_LENGTH]),
        }]);
        assert!(ok.validate_static_constraints().is_ok());
    }

    #[test]
    fn validate_static_constraints_sums_both_gas_dimensions() {
        // `max_gas` adds the execution side to the state budgets, so a total past
        // TX_MAX_TOTAL_GAS_LIMIT that neither dimension reaches on its own is caught.
        let cross = frame_tx_with(vec![Frame {
            mode: FrameMode::Default as u8,
            flags: 0,
            target: Address::from_low_u64_be(0xABCD),
            gas_limit: 100_000,
            state_gas_limit: FRAME_TX_MAX_TOTAL_GAS_LIMIT - 50_000,
            value: U256::zero(),
            data: Bytes::new(),
        }]);
        assert!(cross.execution_reservation() < FRAME_TX_MAX_GAS_LIMIT);
        assert!(cross.total_frame_state_gas() < FRAME_TX_MAX_TOTAL_GAS_LIMIT);
        let err = cross.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("TX_MAX_TOTAL_GAS_LIMIT"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_static_constraints_rejects_nonzero_value_on_non_sender_frames() {
        // VERIFY frame with non-zero value must be rejected.
        let verify_tx = FrameTransaction {
            chain_id: U256::one(),
            nonce_keys: vec![],
            nonce: 0,
            sender: Address::from_low_u64_be(0xABCD),
            frames: vec![Frame {
                mode: FrameMode::Verify as u8,
                flags: 0x01,
                target: Address::from_low_u64_be(0xABCD),
                gas_limit: 50_000,
                state_gas_limit: 0,
                value: U256::from(1u64),
                data: Bytes::new(),
            }],
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
        };
        let err = verify_tx.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("non-zero value only allowed in SENDER mode"),
            "unexpected error for VERIFY: {err}"
        );

        // DEFAULT frame with non-zero value must be rejected.
        let default_tx = FrameTransaction {
            frames: vec![Frame {
                mode: FrameMode::Default as u8,
                flags: 0x00,
                target: Address::from_low_u64_be(0x1234),
                gas_limit: 50_000,
                state_gas_limit: 0,
                value: U256::from(1u64),
                data: Bytes::new(),
            }],
            ..verify_tx
        };
        let err = default_tx.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("non-zero value only allowed in SENDER mode"),
            "unexpected error for DEFAULT: {err}"
        );

        // SENDER frame with a non-zero value must remain valid.
        let sender_tx = FrameTransaction {
            frames: vec![Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x00,
                target: Address::from_low_u64_be(0x1234),
                gas_limit: 50_000,
                state_gas_limit: 0,
                value: U256::from(1u64),
                data: Bytes::new(),
            }],
            ..default_tx
        };
        sender_tx
            .validate_static_constraints()
            .expect("SENDER frames may carry non-zero value");
    }

    // ── EIP-8141 fork-gate predicate tests ──

    fn chain_config_with_hegota(hegota_time: Option<u64>) -> crate::types::ChainConfig {
        crate::types::ChainConfig {
            hegota_time,
            ..Default::default()
        }
    }

    #[test]
    fn test_frame_tx_pre_fork_chain_config_rejects() {
        let cfg = chain_config_with_hegota(None);
        assert!(!cfg.is_hegota_activated(0));
        assert!(!cfg.is_hegota_activated(u64::MAX));
    }

    #[test]
    fn test_frame_tx_post_fork_admits() {
        let cfg = chain_config_with_hegota(Some(1000));
        assert!(cfg.is_hegota_activated(2000));
    }

    #[test]
    fn test_frame_tx_fork_boundary_admits() {
        let activation_time = 1_700_000_000u64;
        let cfg = chain_config_with_hegota(Some(activation_time));
        assert!(cfg.is_hegota_activated(activation_time));
        assert!(!cfg.is_hegota_activated(activation_time - 1));
    }

    #[test]
    fn test_frame_tx_devnet_fork_epoch_zero_admits() {
        let cfg = chain_config_with_hegota(Some(0));
        assert!(cfg.is_hegota_activated(0));
        assert!(cfg.is_hegota_activated(1));
        assert!(cfg.is_hegota_activated(u64::MAX));
    }

    #[test]
    fn test_frame_tx_pre_fork_rlp_roundtrip_still_decodes() {
        // RLP decoding is fork-unaware and must stay lossless so validators surface
        // a FrameTxPreFork error downstream rather than a corrupt-RLP error.
        let tx = make_test_frame_tx();
        let mut buf = Vec::new();
        tx.encode(&mut buf);
        let (decoded, rest) = FrameTransaction::decode_unfinished(&buf).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.chain_id, tx.chain_id);
        assert_eq!(decoded.nonce_keys, tx.nonce_keys);
        assert_eq!(decoded.nonce, tx.nonce);
        assert_eq!(decoded.sender, tx.sender);
    }

    // ── EIP-8141 expiry verifier frame tests ──

    fn expiry_frame(deadline: u64) -> Frame {
        Frame {
            mode: FrameMode::Verify as u8,
            flags: 0x00,
            target: frame_tx_expiry_verifier(),
            gas_limit: 30_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::copy_from_slice(&deadline.to_be_bytes()),
        }
    }

    #[test]
    fn expiry_verifier_frame_passes_static_validation() {
        let mut tx = make_test_frame_tx();
        tx.frames.insert(0, expiry_frame(1_700_000_000));
        assert!(tx.validate_static_constraints().is_ok());
    }

    #[test]
    fn expiry_verifier_frame_rejects_bad_data_length() {
        let mut tx = make_test_frame_tx();
        let mut f = expiry_frame(0);
        f.data = Bytes::from_static(b"short");
        tx.frames.insert(0, f);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("8 bytes"), "{err}");
    }

    #[test]
    fn expiry_verifier_frame_rejects_nonzero_flags() {
        let mut tx = make_test_frame_tx();
        let mut f = expiry_frame(0);
        f.flags = 0x01;
        tx.frames.insert(0, f);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("flags == 0"), "{err}");
    }

    #[test]
    fn at_most_one_expiry_verifier_frame() {
        let mut tx = make_test_frame_tx();
        tx.frames.insert(0, expiry_frame(1));
        tx.frames.insert(0, expiry_frame(2));
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("more than one expiry"), "{err}");
    }

    #[test]
    fn verify_frame_with_zero_scope_is_now_statically_valid() {
        // EIP-8141 has no the VERIFY-needs-nonzero-scope rule.
        // make_test_frame_tx() frame[0] is VERIFY with flags=0x03 targeting sender;
        // setting flags to 0 makes it a zero-scope VERIFY (not an expiry frame,
        // since target is the sender address, not EXPIRY_VERIFIER).
        let mut tx = make_test_frame_tx();
        tx.frames[0].flags = 0x00;
        assert!(tx.validate_static_constraints().is_ok());
    }

    #[test]
    fn sig_hash_covers_expiry_deadline_and_all_verify_data() {
        // Updated for all frame data is now covered.
        let mut tx_a = make_test_frame_tx();
        tx_a.frames.insert(0, expiry_frame(100));
        let mut tx_b = make_test_frame_tx();
        tx_b.frames.insert(0, expiry_frame(200));
        // Different deadlines -> different sig hashes (expiry data covered).
        assert_ne!(tx_a.compute_sig_hash(), tx_b.compute_sig_hash());

        // Different NON-expiry VERIFY data -> different sig hash (no longer elided).
        let tx_c = make_test_frame_tx();
        let mut tx_d = make_test_frame_tx();
        tx_d.frames[0].data = Bytes::from_static(b"different_verify_data");
        assert_ne!(tx_c.compute_sig_hash(), tx_d.compute_sig_hash());
    }

    #[test]
    fn expiry_deadline_parses_or_none() {
        let mut tx = make_test_frame_tx();
        assert_eq!(tx.expiry_deadline(), None);
        tx.frames.insert(0, expiry_frame(1_700_000_123));
        assert_eq!(tx.expiry_deadline(), Some(1_700_000_123));
    }

    /// The data of a proof frame proving `key` over `msg` with `proof`:
    /// `len(key) || len(msg) || key || msg || proof`.
    fn proof_data(key: &[u8], msg: &[u8], proof: &[u8]) -> Bytes {
        let mut data = vec![key.len() as u8, msg.len() as u8];
        data.extend_from_slice(key);
        data.extend_from_slice(msg);
        data.extend_from_slice(proof);
        Bytes::from(data)
    }

    /// A proof frame claiming that the key `0xABCD` authorizes the canonical
    /// signature hash, with a 65-byte proof for the secp256k1 verifier.
    fn make_test_proof_frame() -> Frame {
        Frame {
            mode: FrameMode::Proof as u8,
            flags: 0,
            target: FRAME_TX_SECP256K1_VERIFIER,
            gas_limit: 3_100,
            state_gas_limit: 0,
            value: U256::zero(),
            data: proof_data(
                H256::from(Address::from_low_u64_be(0xABCD)).as_bytes(),
                &[0u8; 32],
                &[0x01u8; 65],
            ),
        }
    }

    /// `make_test_frame_tx` behind a leading proof frame.
    fn make_test_frame_tx_with_proof() -> FrameTransaction {
        let mut tx = make_test_frame_tx();
        tx.frames.insert(0, make_test_proof_frame());
        tx
    }

    /// Replace the `msg` of the proof frame at index 0, keeping its key and proof.
    fn set_proof_msg(tx: &mut FrameTransaction, msg: &[u8]) {
        let parts = tx.frames[0].proof_parts().unwrap();
        let data = proof_data(parts.key, msg, parts.proof);
        tx.frames[0].data = data;
    }

    /// Replace the proof of the proof frame at index 0.
    fn set_proof(tx: &mut FrameTransaction, proof: &[u8]) {
        let parts = tx.frames[0].proof_parts().unwrap();
        let data = proof_data(parts.key, parts.msg, proof);
        tx.frames[0].data = data;
    }

    #[test]
    fn frame_tx_with_proof_frame_rlp_roundtrip() {
        let tx = make_test_frame_tx_with_proof();
        assert_eq!(tx.proof_frame_count(), 1);
        let mut buf = Vec::new();
        tx.encode(&mut buf);
        let (decoded, rest) = FrameTransaction::decode_unfinished(&buf).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.frames, tx.frames);
        assert_eq!(decoded.nonce_keys, tx.nonce_keys);
        assert_eq!(decoded.nonce, tx.nonce);
    }

    #[test]
    fn p2p_frame_transaction_rlp_roundtrip() {
        // A frame tx (EIP-8141) must survive a full P2PTransaction RLP
        // encode/decode round-trip so it can be served over the wire on request.
        let ft = make_test_frame_tx_with_proof();
        assert!(!ft.frames.is_empty());
        let original = P2PTransaction::FrameTransaction(ft);

        let encoded = original.encode_to_vec();
        let (decoded, rest) = P2PTransaction::decode_unfinished(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, original);
        assert_eq!(decoded.tx_type(), TxType::Frame);

        // The decoded variant converts cleanly into a regular Transaction
        // (frame txs carry no blobs bundle).
        let as_tx: Transaction = decoded.try_into().unwrap();
        assert!(matches!(as_tx, Transaction::FrameTransaction(_)));
    }

    #[test]
    fn a_pooled_frame_transaction_is_wrapped_exactly_when_it_carries_blobs() {
        let with_blobs = FrameTransaction {
            blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
            ..make_test_frame_tx_with_proof()
        };
        let bundle = BlobsBundle {
            blobs: vec![[0u8; crate::types::BYTES_PER_BLOB]],
            commitments: vec![[0u8; 48]],
            proofs: vec![[0u8; 48]],
            version: 0,
        };
        // With blobs, in the network wrapper: a pooled transaction.
        let wrapped = P2PTransaction::with_blobs_bundle(
            Transaction::FrameTransaction(with_blobs.clone()),
            bundle.clone(),
        )
        .unwrap();
        assert_eq!(
            P2PTransaction::decode(&wrapped.encode_to_vec()).unwrap(),
            wrapped
        );
        // With blobs, bare: a malformed pooled transaction.
        let bare = P2PTransaction::FrameTransaction(with_blobs.clone());
        assert!(P2PTransaction::decode(&bare.encode_to_vec()).is_err());
        // A block body holds exactly that bare transaction.
        let in_block = Transaction::FrameTransaction(with_blobs);
        assert_eq!(
            Transaction::decode(&in_block.encode_to_vec()).unwrap(),
            in_block
        );
        assert_eq!(
            Transaction::decode_canonical(&in_block.encode_canonical_to_vec()).unwrap(),
            in_block
        );
        // Without blobs, in the network wrapper: a malformed pooled transaction.
        let wrapped_blobless = P2PTransaction::FrameTransactionWithBlobs(WrappedFrameTransaction {
            tx: make_test_frame_tx_with_proof(),
            wrapper_version: None,
            blobs_bundle: bundle,
        });
        assert!(P2PTransaction::decode(&wrapped_blobless.encode_to_vec()).is_err());
        // Without blobs, bare: a pooled transaction.
        let blobless = P2PTransaction::FrameTransaction(make_test_frame_tx_with_proof());
        assert_eq!(
            P2PTransaction::decode(&blobless.encode_to_vec()).unwrap(),
            blobless
        );
    }

    /// A blob-carrying transaction lacks its sidecar unless it holds a blob, a commitment and
    /// the proofs of its wrapper version for each versioned hash. Where blobs are elided, an
    /// EIP-4844 transaction in the version 1 wrapper may leave all of them out. One in the
    /// wrapper of another version may not, nor may a frame transaction.
    #[test]
    fn a_blob_carrying_transaction_lacks_a_sidecar_that_is_not_whole() {
        let bundle = |blobs: usize, commitments: usize, proofs: usize, version: u8| BlobsBundle {
            blobs: vec![[0; crate::types::BYTES_PER_BLOB]; blobs],
            commitments: vec![[0; 48]; commitments],
            proofs: vec![[0; 48]; proofs],
            version,
        };
        const CELLS: usize = CELLS_PER_EXT_BLOB;
        // The versioned hashes, the sidecar, and whether it is missing something, first with
        // its blobs required and then where they are elided.
        for (hashes, sidecar, missing) in [
            (2, bundle(2, 2, 2, 0), [false, false]),
            (2, bundle(2, 2, 2 * CELLS, 1), [false, false]),
            (2, bundle(0, 2, 2 * CELLS, 1), [true, false]),
            (2, bundle(0, 2, 2, 0), [true, true]),
            (2, bundle(0, 2, 2 * CELLS, 0), [true, true]),
            (2, bundle(0, 2, 2, 1), [true, true]),
            (2, bundle(0, 2, 2 * CELLS, 2), [true, true]),
            (2, bundle(0, 0, 0, 0), [true, true]),
            (2, bundle(1, 2, 2 * CELLS, 1), [true, true]),
            (2, bundle(3, 2, 2 * CELLS, 1), [true, true]),
            (2, bundle(2, 1, 2 * CELLS, 1), [true, true]),
            (2, bundle(2, 3, 2 * CELLS, 1), [true, true]),
            (2, bundle(2, 2, 2 * CELLS, 0), [true, true]),
            (2, bundle(2, 2, 2, 1), [true, true]),
            (1, bundle(2, 2, 2, 0), [true, true]),
            (0, bundle(0, 0, 0, 0), [true, true]),
        ] {
            let blob_versioned_hashes = vec![H256::repeat_byte(0x01); hashes];
            let blob_tx = P2PTransaction::EIP4844TransactionWithBlobs(WrappedEIP4844Transaction {
                tx: EIP4844Transaction {
                    blob_versioned_hashes: blob_versioned_hashes.clone(),
                    ..Default::default()
                },
                wrapper_version: None,
                blobs_bundle: sidecar.clone(),
            });
            let frame_tx = P2PTransaction::FrameTransactionWithBlobs(WrappedFrameTransaction {
                tx: FrameTransaction {
                    blob_versioned_hashes,
                    ..make_test_frame_tx_with_proof()
                },
                wrapper_version: None,
                blobs_bundle: sidecar.clone(),
            });
            let what = format!(
                "{hashes} hashes, {} blobs, {} commitments, {} proofs of version {}",
                sidecar.blobs.len(),
                sidecar.commitments.len(),
                sidecar.proofs.len(),
                sidecar.version
            );
            assert_eq!(
                [false, true].map(|elides_blobs| blob_tx.lacks_sidecar(elides_blobs)),
                missing,
                "{what}"
            );
            assert_eq!(
                [false, true].map(|elides_blobs| frame_tx.lacks_sidecar(elides_blobs)),
                [missing[0]; 2],
                "{what}"
            );
        }
        // Without blobs there is nothing to lack.
        for blobless in [
            P2PTransaction::FrameTransaction(make_test_frame_tx_with_proof()),
            P2PTransaction::EIP1559Transaction(EIP1559Transaction::default()),
        ] {
            assert!(!blobless.lacks_sidecar(false) && !blobless.lacks_sidecar(true));
        }
    }

    #[test]
    fn proof_parts_split_the_claim_from_the_proof() {
        let frame = make_test_proof_frame();
        assert!(frame.is_proof());
        let parts = frame.proof_parts().unwrap();
        assert_eq!(
            parts.key,
            H256::from(Address::from_low_u64_be(0xABCD)).as_bytes()
        );
        assert_eq!(parts.msg, &[0u8; 32]);
        assert_eq!(parts.claim.len(), PROOF_CLAIM_MIN_LENGTH);
        assert_eq!(parts.claim[..2], [32, 32]);
        assert_eq!(parts.proof, &[0x01u8; 65]);
    }

    #[test]
    fn claim_length_bounds_every_field_and_rejects_a_zero_key() {
        let key = [0x11u8; 64];
        // Every pair of lengths from 32 to 64 delimits its claim exactly; an
        // empty proof is well formed.
        for k in 32..=64usize {
            for m in 32..=64usize {
                let data = proof_data(&key[..k], &key[..m], &[]);
                assert_eq!(claim_length(&data), Ok(2 + k + m), "k={k} m={m}");
                let data = proof_data(&key[..k], &key[..m], &[7u8; 3]);
                let parts = ProofParts::parse(&data).unwrap();
                assert_eq!((parts.key.len(), parts.msg.len()), (k, m));
                assert_eq!(parts.proof, &[7u8; 3]);
            }
        }
        // Lengths just outside the bounds, on either field.
        for bad in [0u8, 31, 65, 255] {
            let mut data = proof_data(&key[..32], &key[..32], &[0u8; 200]).to_vec();
            data[0] = bad;
            assert_eq!(claim_length(&data), Err(ProofClaimError::KeyLength(bad)));
            data[0] = 32;
            data[1] = bad;
            assert_eq!(claim_length(&data), Err(ProofClaimError::MsgLength(bad)));
        }
        // Too short for the header, or for the claim the header announces.
        assert_eq!(claim_length(&[]), Err(ProofClaimError::MissingLengths));
        assert_eq!(claim_length(&[32]), Err(ProofClaimError::MissingLengths));
        let data = proof_data(&key[..40], &key[..40], &[]);
        assert!(matches!(
            claim_length(&data[..data.len() - 1]),
            Err(ProofClaimError::Truncated {
                claim_length: 82,
                data_length: 81
            })
        ));
        // A key of zero bytes, whatever its length; a zero message is fine.
        for k in [32usize, 40, 64] {
            let data = proof_data(&vec![0u8; k], &key[..32], &[]);
            assert_eq!(claim_length(&data), Err(ProofClaimError::ZeroKey));
        }
        let mut one_bit = vec![0u8; 64];
        one_bit[63] = 1;
        assert_eq!(
            claim_length(&proof_data(&one_bit, &[0u8; 64], &[])),
            Ok(130)
        );
    }

    #[test]
    fn only_a_zero_message_of_32_or_40_bytes_is_the_signature_hash() {
        let sig_hash = SigHash40(core::array::from_fn(|i| i as u8 + 1));
        let key = [0x11u8; 32];
        for m in 32..=64usize {
            let data = proof_data(&key, &vec![0u8; m], &[]);
            let parts = ProofParts::parse(&data).unwrap();
            let resolved = parts.resolve(&sig_hash);
            if m == 32 || m == 40 {
                assert_eq!(&resolved[..34], &data[..34], "m={m}");
                assert_eq!(&resolved[34..], &sig_hash.0[..m], "m={m}");
            } else {
                assert_eq!(*resolved, *parts.claim, "m={m} stays literal");
            }
        }
        // A non-zero message of either length is literal too.
        let mut msg = [0u8; 40];
        msg[39] = 1;
        let data = proof_data(&key, &msg, &[]);
        let parts = ProofParts::parse(&data).unwrap();
        assert_eq!(*parts.resolve(&sig_hash), *parts.claim);
    }

    #[test]
    fn decoding_rejects_a_proof_frame_without_a_well_formed_claim() {
        let tx = make_test_frame_tx_with_proof();
        let mut bad = tx.clone();
        let mut data = bad.frames[0].data.to_vec();
        data[0] = 31;
        bad.frames[0].data = Bytes::from(data);
        let mut buf = Vec::new();
        bad.encode(&mut buf);
        assert!(FrameTransaction::decode(&buf).is_err());
        // The same bytes outside a proof frame are ordinary data.
        bad.frames[0].mode = FrameMode::Default as u8;
        let mut buf = Vec::new();
        bad.encode(&mut buf);
        assert!(FrameTransaction::decode(&buf).is_ok());
        // Nothing fabricates an identity for the malformed claim: every hash
        // fails with the claim's error, and `hash` answers the Keccak-256 hash of
        // the encoding, never the SHAKE256 output a transaction hash is.
        let mut in_memory = tx.clone();
        in_memory.frames[0].data = Bytes::from(vec![32u8, 32]);
        let error = ProofClaimError::Truncated {
            claim_length: 66,
            data_length: 2,
        };
        assert_eq!(in_memory.check_claims(), Err(error));
        assert_eq!(in_memory.compute_sig_hash_40().err(), Some(error.into()));
        assert_eq!(in_memory.compute_tx_hash(), Err(error.into()));
        let as_tx = Transaction::FrameTransaction(in_memory);
        assert_eq!(as_tx.try_hash(&NativeCrypto), Err(error.into()));
        let fallback = as_tx.hash(&NativeCrypto);
        assert_eq!(fallback, keccak(as_tx.encode_canonical_to_vec()));
        assert_ne!(fallback, tx.compute_tx_hash().unwrap());
    }

    #[test]
    fn replacing_a_proof_changes_the_payload_hash_and_the_encoding() {
        let mut as_tx = Transaction::FrameTransaction(make_test_frame_tx_with_proof());
        let hash = as_tx.hash(&NativeCrypto);
        let encoding = as_tx.encode_canonical_to_vec();
        let Transaction::FrameTransaction(tx) = &mut as_tx else {
            unreachable!("a frame transaction")
        };
        let sig_hash = tx.compute_sig_hash().unwrap();
        let payload_hash = tx.payload_hash(&NativeCrypto);
        tx.replace_proof(0, &[0x02u8; 65]).unwrap();
        // The claim and the proof length are kept, so the signature hash and the
        // transaction hash are too; the payload hash is not.
        assert_eq!(tx.compute_sig_hash().unwrap(), sig_hash);
        assert_eq!(tx.frames[0].proof_parts().unwrap().proof, &[0x02u8; 65][..]);
        assert_eq!(tx.compute_tx_hash(), Ok(hash));
        assert_ne!(tx.payload_hash(&NativeCrypto), payload_hash);
        assert_eq!(as_tx.hash(&NativeCrypto), hash);
        assert_eq!(as_tx.try_hash(&NativeCrypto), Ok(hash));
        assert_ne!(as_tx.encode_canonical_to_vec(), encoding);
        let mut fresh = Vec::new();
        as_tx.encode_canonical(&mut fresh);
        assert_eq!(as_tx.encode_canonical_to_vec(), fresh);
        let Transaction::FrameTransaction(tx) = &as_tx else {
            unreachable!("a frame transaction")
        };
        assert_eq!(
            as_tx.payload_hash(&NativeCrypto).as_bytes(),
            &tx.tx_ssz_root().unwrap()[..32]
        );

        // A proof of another length changes the signature hash, and so the
        // transaction hash.
        let Transaction::FrameTransaction(tx) = &mut as_tx else {
            unreachable!("a frame transaction")
        };
        tx.replace_proof(0, &[0x02u8; 64]).unwrap();
        let shorter = tx.compute_tx_hash().unwrap();
        assert_ne!(shorter, hash);
        assert_eq!(as_tx.hash(&NativeCrypto), shorter);

        // Only a proof frame's proof is replaced, and a failure changes nothing.
        let Transaction::FrameTransaction(tx) = &mut as_tx else {
            unreachable!("a frame transaction")
        };
        let before = tx.frames.clone();
        assert_eq!(
            tx.replace_proof(1, &[0u8; 65]),
            Err(ProofClaimError::NotAProofFrame)
        );
        assert_eq!(
            tx.replace_proof(tx.frames.len(), &[0u8; 65]),
            Err(ProofClaimError::NotAProofFrame)
        );
        assert_eq!(tx.frames, before);
        tx.frames[0].data = Bytes::from(vec![32u8, 32]);
        assert_eq!(
            tx.replace_proof(0, &[0u8; 65]),
            Err(ProofClaimError::Truncated {
                claim_length: 66,
                data_length: 2,
            })
        );
        assert_eq!(tx.frames[0].data, Bytes::from(vec![32u8, 32]));
    }

    /// A frame transaction's fields are public and change in place, so nothing it answered
    /// before an edit may outlive the edit. Whatever was asked of it before, its encoding,
    /// transaction hash, payload hash and trie value are those of the same transaction
    /// built afresh: across an edit from one valid value to another, to one that leaves it
    /// without tree hashes (a fee field of 2**128 or more, a malformed proof claim), and
    /// from there to a valid value other than the first.
    #[test]
    fn an_edited_frame_transaction_answers_as_one_built_afresh() {
        type Edit = fn(&mut FrameTransaction, U256);
        let max_fee: Edit = |tx, fee| tx.max_fee = fee;
        let priority_fee: Edit = |tx, fee| tx.max_priority_fee_per_gas = fee;
        // Value 0 leaves the claim malformed; any other is the last byte of its key.
        let claim: Edit = |tx, value| {
            let mut data = make_test_frame_tx_with_proof().frames[0].data.to_vec();
            if value.is_zero() {
                data = vec![32, 32];
            } else {
                data[33] = value.low_u32() as u8;
            }
            tx.frames[0].data = Bytes::from(data);
        };
        let oversized = U256::from(u128::MAX) + 1;
        let fee = make_test_frame_tx_with_proof().max_fee;
        let cases = [
            ("max_fee", max_fee, [fee, oversized, fee + 1, fee + 2]),
            (
                "max_priority_fee_per_gas",
                priority_fee,
                [U256::from(7), oversized, U256::from(8), U256::from(9)],
            ),
            (
                "a proof claim",
                claim,
                [U256::from(7), U256::zero(), U256::from(8), U256::from(9)],
            ),
        ];
        // Everything a frame transaction is served, relayed, pooled and committed by.
        let answers = |tx: &Transaction| {
            let mut trie_value = Vec::new();
            let trie_value = tx
                .encode_trie_value_into(&mut trie_value)
                .map(|()| trie_value);
            (
                (
                    tx.encode_canonical_to_vec(),
                    tx.with_canonical_bytes(<[u8]>::to_vec),
                    tx.encode_to_vec(),
                ),
                (tx.hash(&NativeCrypto), tx.try_hash(&NativeCrypto)),
                (
                    tx.payload_hash(&NativeCrypto),
                    tx.try_payload_hash(&NativeCrypto),
                ),
                trie_value,
            )
        };
        for (name, edit, [first, without_hashes, second, third]) in cases {
            let mut edited = Transaction::FrameTransaction(make_test_frame_tx_with_proof());
            let mut seen = Vec::new();
            for value in [first, without_hashes, second, third] {
                let Transaction::FrameTransaction(tx) = &mut edited else {
                    unreachable!("a frame transaction")
                };
                edit(tx, value);
                let mut fresh = make_test_frame_tx_with_proof();
                edit(&mut fresh, value);
                let fresh = answers(&Transaction::FrameTransaction(fresh));
                // Asked twice: neither the first answer nor the one before the edit is
                // what the second is taken from.
                assert_eq!(answers(&edited), fresh, "{name} set to {value}");
                assert_eq!(answers(&edited), fresh, "{name} set to {value}, again");
                assert_eq!(
                    edited.check_hashable().is_err(),
                    value == without_hashes,
                    "{name} set to {value}"
                );
                assert!(
                    !seen.contains(&fresh),
                    "{name} set to {value} names another transaction"
                );
                seen.push(fresh);
            }
        }
    }

    /// A frame transaction without tree hashes has no payload hash for a peer or the
    /// pool to track it by: neither its network form nor a pooled transaction answers
    /// a stand-in for it.
    #[test]
    fn an_unhashable_frame_transaction_has_no_tracked_hash() {
        let mut tx = make_test_frame_tx_with_proof();
        tx.max_fee = U256::from(u128::MAX) + 1;
        let error = FrameHashError::MaxFeeTooLarge;
        for p2p in [
            P2PTransaction::FrameTransaction(tx.clone()),
            P2PTransaction::FrameTransactionWithBlobs(WrappedFrameTransaction {
                tx: tx.clone(),
                wrapper_version: Some(1),
                blobs_bundle: BlobsBundle::default(),
            }),
        ] {
            assert_eq!(p2p.try_payload_hash(), Err(error));
            assert_eq!(p2p.check_hashable(), Err(error));
        }
        assert_eq!(
            MempoolTransaction::new(Transaction::FrameTransaction(tx), Address::zero()),
            Err(error)
        );
    }

    #[test]
    fn static_validation_accepts_leading_proof_frames() {
        let mut tx = make_test_frame_tx_with_proof();
        assert!(tx.validate_static_constraints().is_ok());
        // Any number of them, as long as they all come first.
        tx.frames.insert(0, make_test_proof_frame());
        assert!(tx.validate_static_constraints().is_ok());
        assert_eq!(tx.proof_frame_count(), 2);
    }

    #[test]
    fn static_validation_rejects_a_proof_frame_behind_another_frame() {
        let mut tx = make_test_frame_tx();
        tx.frames.insert(1, make_test_proof_frame());
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("proof frames must precede every other frame"),
        );
    }

    #[test]
    fn static_validation_rejects_a_proof_frame_with_state_gas() {
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[0].state_gas_limit = 1;
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("proof frame must have state_gas_limit == 0"),
        );
    }

    #[test]
    fn static_validation_rejects_a_proof_frame_with_value() {
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[0].value = U256::one();
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("non-zero value only allowed in SENDER mode"),
        );
    }

    #[test]
    fn static_validation_rejects_a_proof_frame_without_a_whole_claim() {
        let mut tx = make_test_frame_tx_with_proof();
        let claim = tx.frames[0].proof_parts().unwrap().claim.to_vec();
        tx.frames[0].data = Bytes::from(claim[..claim.len() - 1].to_vec());
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("cannot hold a 66-byte claim"),
        );
        // A claim with an empty proof is well formed: whether it holds is up to
        // its verifier.
        tx.frames[0].data = Bytes::from(claim);
        assert!(tx.validate_static_constraints().is_ok());
    }

    #[test]
    fn static_validation_rejects_a_zero_proof_key() {
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[0].data = proof_data(&[0u8; 32], &[0u8; 32], &[0x01u8; 65]);
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("key must not be zero"),
        );
    }

    #[test]
    fn static_validation_rejects_a_flag_under_the_wrong_mode() {
        // A proof frame sets no flags at all.
        for flags in [
            APPROVE_PAYMENT,
            APPROVE_EXECUTION,
            ATOMIC_BATCH_FLAG,
            0x08,
            0x10,
        ] {
            let mut tx = make_test_frame_tx_with_proof();
            tx.frames[0].flags = flags;
            assert!(
                tx.validate_static_constraints()
                    .unwrap_err()
                    .contains("invalid flags for its mode"),
                "proof frame flags {flags:#x}"
            );
        }
        // Bits 3 and above are reserved on every other frame.
        for flags in [0x08, 0x10, 0x80] {
            let mut tx = make_test_frame_tx_with_proof();
            tx.frames[2].flags = flags;
            assert!(
                tx.validate_static_constraints()
                    .unwrap_err()
                    .contains("invalid flags for its mode"),
                "sender frame flags {flags:#x}"
            );
        }
    }

    #[test]
    fn sig_hash_elides_proof_bytes() {
        // Changing a proof must not change the hash, whatever message it proves:
        // the hash commits to the claim and to the proof's length.
        let mut a = make_test_frame_tx_with_proof();
        let mut b = make_test_frame_tx_with_proof();
        set_proof(&mut a, &[1u8; 65]);
        set_proof(&mut b, &[2u8; 65]);
        assert_eq!(a.compute_sig_hash(), b.compute_sig_hash());
        set_proof_msg(&mut a, &[9u8; 32]);
        set_proof_msg(&mut b, &[9u8; 32]);
        assert_eq!(a.compute_sig_hash(), b.compute_sig_hash());
    }

    #[test]
    fn sig_hash_commits_to_the_proof_length() {
        let mut a = make_test_frame_tx_with_proof();
        let mut b = make_test_frame_tx_with_proof();
        set_proof(&mut a, &[1u8; 65]);
        set_proof(&mut b, &[1u8; 66]);
        assert_ne!(a.compute_sig_hash(), b.compute_sig_hash());
    }

    #[test]
    fn sig_hash_covers_the_claim_and_the_flags() {
        let base = make_test_frame_tx_with_proof();
        let mut other_msg = base.clone();
        set_proof_msg(&mut other_msg, &[9u8; 32]);
        assert_ne!(base.compute_sig_hash(), other_msg.compute_sig_hash());

        let mut other_key = base.clone();
        let mut data = other_key.frames[0].data.to_vec();
        data[33] ^= 1;
        other_key.frames[0].data = Bytes::from(data);
        assert_ne!(base.compute_sig_hash(), other_key.compute_sig_hash());

        // The flags of every other frame are covered too.
        let mut other_flags = base.clone();
        other_flags.frames[2].flags ^= ATOMIC_BATCH_FLAG;
        assert_ne!(base.compute_sig_hash(), other_flags.compute_sig_hash());
    }

    #[test]
    fn the_payload_hash_binds_the_proofs_the_transaction_hash_omits() {
        // Two transactions that differ only in a same-length proof share their
        // signature hash and their transaction hash, which is the signature hash,
        // but not their payload hash.
        let mut a = make_test_frame_tx_with_proof();
        let mut b = a.clone();
        set_proof(&mut a, &[1u8; 65]);
        set_proof(&mut b, &[2u8; 65]);
        assert_eq!(a.compute_sig_hash(), b.compute_sig_hash());
        assert_eq!(a.compute_sig_hash_40(), b.compute_sig_hash_40());
        assert_eq!(a.compute_tx_hash(), b.compute_tx_hash());
        assert_eq!(a.compute_tx_hash(), a.compute_sig_hash());
        assert_ne!(a.try_payload_hash(), b.try_payload_hash());
        assert_ne!(a.tx_ssz_root(), b.tx_ssz_root());
        // The payload hash is the first 32 bytes of the transaction's SSZ root, and
        // neither hash is a Keccak-256 hash of the encoding.
        let tx = Transaction::FrameTransaction(a.clone());
        let root = a.tx_ssz_root().unwrap();
        assert_eq!(a.try_payload_hash().unwrap().as_bytes(), &root[..32]);
        assert_eq!(
            tx.payload_hash(&NativeCrypto),
            a.try_payload_hash().unwrap()
        );
        assert_eq!(tx.try_payload_hash(&NativeCrypto), a.try_payload_hash());
        assert_eq!(tx.hash(&NativeCrypto), a.compute_tx_hash().unwrap());
        let keccak_of_encoding = keccak(tx.encode_canonical_to_vec());
        assert_ne!(tx.hash(&NativeCrypto), keccak_of_encoding);
        assert_ne!(tx.payload_hash(&NativeCrypto), keccak_of_encoding);
        // A proof of another length is another transaction.
        set_proof(&mut b, &[2u8; 66]);
        assert_ne!(a.compute_tx_hash(), b.compute_tx_hash());
    }

    #[test]
    fn the_transaction_trie_holds_the_type_byte_and_the_ssz_root() {
        // Variants that share their transaction hash are different trie values:
        // the trie holds `FRAME_TX_TYPE || hash_tree_root(ssz_transaction(tx))`,
        // which commits to the proofs, in place of the typed encoding.
        let a = make_test_frame_tx_with_proof();
        let mut b = a.clone();
        set_proof(&mut b, &[2u8; 65]);
        assert_eq!(a.compute_tx_hash(), b.compute_tx_hash());
        let root = |tx: &FrameTransaction| {
            compute_transactions_root(&[Transaction::FrameTransaction(tx.clone())], &NativeCrypto)
                .unwrap()
        };
        assert_ne!(root(&a), root(&b));
        let value = a.trie_value().unwrap();
        assert_eq!(value.len(), 41);
        assert_eq!(value[0], TxType::Frame as u8);
        assert_eq!(&value[1..], a.tx_ssz_root().unwrap().as_slice());
        let as_tx = Transaction::FrameTransaction(a.clone());
        let mut encoded = Vec::new();
        assert_eq!(as_tx.encode_trie_value_into(&mut encoded), Ok(()));
        assert_eq!(encoded, value.to_vec());
        assert_eq!(
            root(&a),
            ethrex_trie::Trie::compute_hash_from_unsorted_iter(
                [(0usize.encode_to_vec(), value.to_vec())].into_iter(),
                &NativeCrypto,
            )
        );
        // The wire encoding is unchanged: the type byte and the RLP payload.
        let mut canonical = Vec::new();
        as_tx.encode_canonical(&mut canonical);
        assert_eq!(canonical[0], TxType::Frame as u8);
        assert_eq!(&canonical[1..], a.encode_to_vec().as_slice());
    }

    #[test]
    fn sig_hash_covers_frame_data_now() {
        let mut a = make_test_frame_tx();
        let mut b = make_test_frame_tx();
        // frame 0 is a VERIFY frame; its data is now COVERED (not elided).
        a.frames[0].data = Bytes::from_static(b"aaaa");
        b.frames[0].data = Bytes::from_static(b"bbbb");
        assert_ne!(a.compute_sig_hash(), b.compute_sig_hash());
    }

    #[test]
    fn a_proof_is_priced_by_its_length_and_its_claim_by_its_content() {
        // The standard cost prices a proof as if all its bytes were non-zero, so
        // the payer's charge depends only on what the signature hash covers.
        let mut zeros = make_test_frame_tx_with_proof();
        let mut ones = make_test_frame_tx_with_proof();
        set_proof(&mut zeros, &[0u8; 65]);
        set_proof(&mut ones, &[1u8; 65]);
        assert_eq!(zeros.data_cost(), ones.data_cost());
        assert_eq!(zeros.max_gas(), ones.max_gas());

        // The claim is priced like any other data: 4 per zero byte, 16 per
        // non-zero, its two length bytes included.
        let without_proof_frame = make_test_frame_tx().data_cost();
        let claim_cost = 2 * 16 + (12 + 32 + 18) * 4 + 2 * 16;
        assert_eq!(ones.data_cost(), without_proof_frame + claim_cost + 65 * 16);

        // The encoding counts every byte of the proof frame, its proof included: a
        // 2-byte list prefix over mode, flags, the 21-byte target, the 5-byte limits
        // list, value and the 2-byte prefixed 131-byte data.
        let frame_len = 2 + 1 + 1 + 21 + 5 + 1 + 2 + 131;
        assert_eq!(
            ones.content_bytes(),
            make_test_frame_tx().content_bytes() + frame_len
        );
        // The floor prices the 65-byte proof of the secp256k1 verifier at
        // PROOF_FLOOR_GAS_PER_BYTE, and the frame's other fields, at 70 bytes, and
        // its 66-byte claim at FLOOR_GAS_PER_BYTE.
        assert_eq!(
            ones.calldata_floor_total(),
            make_test_frame_tx().calldata_floor_total() + (70 + 66) * 64 + 65 * 48
        );
        assert_eq!(zeros.calldata_floor_total(), ones.calldata_floor_total());
    }

    #[test]
    fn a_proof_frame_adds_no_cost_beyond_a_frame() {
        // Verification is charged through the frame's execution limit, like any
        // other execution: the mandatory costs only grow by the per-frame cost.
        let without = make_test_frame_tx();
        let with = make_test_frame_tx_with_proof();
        assert_eq!(
            with.mandatory_gas(),
            without.mandatory_gas() + FRAME_TX_PER_FRAME_COST
        );
        assert_eq!(with.proof_frames_gas(), 3_100);
        assert_eq!(without.proof_frames_gas(), 0);
    }

    /// `[secp256k1 proof, VERIFY(sender, 0x3), SENDER]`, the proof frame's and the
    /// VERIFY frame's execution limits adding up to exactly `MAX_VERIFY_GAS`.
    fn self_paying_frame_tx() -> FrameTransaction {
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[1].target = tx.sender;
        tx.frames[1].gas_limit = FRAME_TX_MAX_VERIFY_GAS - tx.frames[0].gas_limit;
        tx
    }

    #[test]
    fn validation_prefix_ends_at_the_senders_verify_frame() {
        let tx = self_paying_frame_tx();
        assert_eq!(
            tx.validation_prefix(),
            Ok(ValidationPrefix {
                verify_index: 1,
                expiry_index: None,
            })
        );
        // The proof frame's limit counts toward MAX_VERIFY_GAS.
        let mut over = tx.clone();
        over.frames[1].gas_limit += 1;
        assert_eq!(
            over.validation_prefix(),
            Err(FrameValidationError::VerifyGasBudgetExceeded {
                actual: FRAME_TX_MAX_VERIFY_GAS + 1,
                limit: FRAME_TX_MAX_VERIFY_GAS,
            })
        );
        // The body's frames do not count.
        let mut body = tx;
        body.frames[2].gas_limit = FRAME_TX_MAX_VERIFY_GAS * 10;
        body.frames[2].state_gas_limit = FRAME_TX_MAX_VERIFY_STATE_GAS * 10;
        assert!(body.validation_prefix().is_ok());
    }

    #[test]
    fn declared_prefix_budgets_count_the_expiry_verifier_frame() {
        // [proof, expiry_verify, self_verify, sender]: the expiry verifier frame's
        // limits count toward both budgets, with the proof frame's.
        let mut tx = self_paying_frame_tx();
        tx.frames.insert(1, expiry_frame(1_000));
        let expiry_gas = tx.frames[1].gas_limit;
        tx.frames[2].gas_limit -= expiry_gas;
        assert_eq!(
            tx.validation_prefix(),
            Ok(ValidationPrefix {
                verify_index: 2,
                expiry_index: Some(1),
            })
        );
        tx.frames[2].gas_limit += 1;
        assert_eq!(
            tx.validation_prefix(),
            Err(FrameValidationError::VerifyGasBudgetExceeded {
                actual: FRAME_TX_MAX_VERIFY_GAS + 1,
                limit: FRAME_TX_MAX_VERIFY_GAS,
            })
        );
        tx.frames[2].gas_limit -= 1;

        // The state budget runs through the same frames. Static validation keeps
        // an expiry verifier frame's state limit at zero, so give it one directly.
        tx.frames[2].state_gas_limit = FRAME_TX_MAX_VERIFY_STATE_GAS - 1;
        tx.frames[1].state_gas_limit = 1;
        assert!(tx.validation_prefix().is_ok());
        tx.frames[1].state_gas_limit = 2;
        assert_eq!(
            tx.validation_prefix(),
            Err(FrameValidationError::VerifyStateBudgetExceeded {
                actual: FRAME_TX_MAX_VERIFY_STATE_GAS + 1,
                limit: FRAME_TX_MAX_VERIFY_STATE_GAS,
            })
        );
    }

    #[test]
    fn validation_prefix_admits_only_a_self_paying_sender() {
        let tx = self_paying_frame_tx();
        let rejected = |mutate: &dyn Fn(&mut FrameTransaction)| {
            let mut tx = tx.clone();
            mutate(&mut tx);
            tx.validation_prefix().unwrap_err()
        };
        // A proof frame at the sender is at a contract verifier, as is one at any
        // other contract.
        assert_eq!(
            rejected(&|tx| tx.frames[0].target = tx.sender),
            FrameValidationError::ProofFrameNotProtocolVerifier { frame_index: 0 }
        );
        assert_eq!(
            rejected(&|tx| tx.frames[0].target = Address::from_low_u64_be(0x81a2)),
            FrameValidationError::ProofFrameNotProtocolVerifier { frame_index: 0 }
        );
        // A deploy frame, or any frame other than the sender's VERIFY frame.
        let deploy = Frame {
            mode: FrameMode::Default as u8,
            flags: 0,
            target: Address::from_low_u64_be(0xDE),
            gas_limit: 0,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::new(),
        };
        assert_eq!(
            rejected(&|tx| tx.frames.insert(1, deploy.clone())),
            FrameValidationError::UnexpectedPrefixFrame { frame_index: 1 }
        );
        assert_eq!(
            rejected(&|tx| {
                // The SENDER frame then stands where the VERIFY frame was.
                tx.frames.remove(1);
            }),
            FrameValidationError::UnexpectedPrefixFrame { frame_index: 1 }
        );
        // A split approval: execution, then payment by a sponsor.
        assert_eq!(
            rejected(&|tx| tx.frames[1].flags = APPROVE_EXECUTION),
            FrameValidationError::VerifyFlagsNotExecutionAndPayment {
                frame_index: 1,
                flags: APPROVE_EXECUTION,
            }
        );
        assert_eq!(
            rejected(&|tx| {
                tx.frames[1].flags = APPROVE_PAYMENT;
                tx.frames[1].target = Address::from_low_u64_be(0x5B);
            }),
            FrameValidationError::VerifyFlagsNotExecutionAndPayment {
                frame_index: 1,
                flags: APPROVE_PAYMENT,
            }
        );
        // A VERIFY frame at a sponsor allowed to approve both scopes is not the
        // sender's (static validity does not reach it through APPROVE_EXECUTION).
        let mut sponsor = tx.clone();
        sponsor.frames[1].target = Address::from_low_u64_be(0x5B);
        assert_eq!(
            sponsor.validation_prefix(),
            Err(FrameValidationError::VerifyTargetNotSender { frame_index: 1 })
        );
        // A VERIFY frame after the prefix, an expiry verifier frame among them.
        assert_eq!(
            rejected(&|tx| tx.frames.push(expiry_frame(1_000))),
            FrameValidationError::VerifyFrameAfterPrefix { frame_index: 3 }
        );
        let mut late_verify = tx.frames[1].clone();
        late_verify.gas_limit = 0;
        assert_eq!(
            rejected(&|tx| tx.frames.push(late_verify.clone())),
            FrameValidationError::VerifyFrameAfterPrefix { frame_index: 3 }
        );
        // No frame left for the sender's VERIFY frame.
        assert_eq!(
            rejected(&|tx| tx.frames.truncate(1)),
            FrameValidationError::MissingSenderVerify
        );
        assert_eq!(
            rejected(&|tx| tx.frames.clear()),
            FrameValidationError::MissingSenderVerify
        );
    }

    /// The EIP-8141 transaction hash vectors (`assets/eip-8141/transaction-hash-vectors.json`
    /// of the EIP): the full typed transaction, the signing preimage, both signature
    /// hashes, the transaction hash, the payload hash, the root of each proof, of
    /// `proofs` and of the transaction, and the resolved claims where given.
    pub(crate) const TRANSACTION_HASH_VECTORS: &str =
        include_str!("testdata/eip8141_transaction_hash_vectors.json");

    /// The EIP-8250 transaction hash vectors (`assets/eip-8250/transaction-hash-vectors.json`):
    /// the same fields over frame transactions that carry nonce keys, which EIP-8141
    /// reserves and static validation refuses, but which the payload root covers.
    const EIP8250_TRANSACTION_HASH_VECTORS: &str =
        include_str!("testdata/eip8250_transaction_hash_vectors.json");

    fn vector_bytes(vector: &serde_json::Value, field: &str) -> Vec<u8> {
        let text = vector[field].as_str().unwrap_or_else(|| panic!("{field}"));
        hex::decode(text.trim_start_matches("0x")).unwrap()
    }

    fn vector_named<'a>(vectors: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
        vectors
            .iter()
            .find(|vector| vector["name"] == name)
            .unwrap_or_else(|| panic!("no vector {name}"))
    }

    fn decode_vector(vector: &serde_json::Value) -> FrameTransaction {
        let raw = vector_bytes(vector, "rawTransaction");
        let Transaction::FrameTransaction(tx) = Transaction::decode_canonical(&raw).unwrap() else {
            panic!("{}: not a frame transaction", vector["name"]);
        };
        tx
    }

    fn vector_names(vectors: &[serde_json::Value]) -> Vec<&str> {
        vectors
            .iter()
            .map(|vector| vector["name"].as_str().unwrap())
            .collect()
    }

    /// Checks every hash and root a transaction hash vector gives against the
    /// transaction it decodes to, and returns that transaction.
    fn check_transaction_hash_vector(vector: &serde_json::Value) -> FrameTransaction {
        let name = vector["name"].as_str().unwrap();
        let raw = vector_bytes(vector, "rawTransaction");
        let tx = decode_vector(vector);
        // The typed encoding, which the network carries, round-trips byte for byte.
        let as_tx = Transaction::FrameTransaction(tx.clone());
        assert_eq!(as_tx.encode_canonical_to_vec(), raw, "{name}");

        assert_eq!(
            tx.signing_preimage().unwrap().to_vec(),
            vector_bytes(vector, "signingPreimage"),
            "{name}: signing preimage"
        );
        let wide = tx.compute_sig_hash_40().unwrap();
        assert_eq!(
            wide.as_bytes().to_vec(),
            vector_bytes(vector, "wideSigHash"),
            "{name}: wide signature hash"
        );
        let sig_hash = tx.compute_sig_hash().unwrap();
        assert_eq!(
            sig_hash.as_bytes().to_vec(),
            vector_bytes(vector, "sigHash"),
            "{name}: signature hash"
        );
        let tx_hash = tx.compute_tx_hash().unwrap();
        assert_eq!(
            tx_hash.as_bytes().to_vec(),
            vector_bytes(vector, "txHash"),
            "{name}: transaction hash"
        );
        assert_eq!(tx_hash, sig_hash, "{name}: the transaction hash");
        assert_eq!(as_tx.hash(&NativeCrypto), tx_hash, "{name}: hash");
        assert_eq!(as_tx.try_hash(&NativeCrypto), Ok(tx_hash), "{name}");

        let payload_hash = vector_bytes(vector, "payloadHash");
        assert_eq!(
            tx.try_payload_hash().unwrap().as_bytes().to_vec(),
            payload_hash,
            "{name}: payload hash"
        );
        assert_eq!(
            as_tx.payload_hash(&NativeCrypto).as_bytes().to_vec(),
            payload_hash,
            "{name}: payload hash of the transaction"
        );
        assert_ne!(
            as_tx.payload_hash(&NativeCrypto),
            keccak(&raw),
            "{name}: the payload hash is no hash of the encoding"
        );

        if vector.get("txRoot").is_some() {
            let tx_root = vector_bytes(vector, "txRoot");
            assert_eq!(tx.tx_ssz_root().unwrap().to_vec(), tx_root, "{name}: root");
            assert_eq!(&tx_root[..32], payload_hash.as_slice(), "{name}: prefix");
            assert_eq!(
                tx.trie_value().unwrap().to_vec(),
                [&[TxType::Frame as u8][..], &tx_root].concat(),
                "{name}: trie value"
            );
            assert_eq!(
                frame_ssz::frame_tx_proofs_root(&tx).unwrap().to_vec(),
                vector_bytes(vector, "proofsRoot"),
                "{name}: proofs root"
            );
            let proof_roots: Vec<Vec<u8>> = vector["proofRoots"]
                .as_array()
                .unwrap()
                .iter()
                .map(|root| hex::decode(root.as_str().unwrap().trim_start_matches("0x")).unwrap())
                .collect();
            let computed: Vec<Vec<u8>> = frame_ssz::frame_tx_proof_roots(&tx)
                .unwrap()
                .iter()
                .map(|root| root.to_vec())
                .collect();
            assert_eq!(computed, proof_roots, "{name}: proof roots");
            assert_eq!(
                proof_roots.len(),
                tx.frames.iter().filter(|frame| frame.is_proof()).count(),
                "{name}: one proof root per proof frame"
            );
        }

        if let Some(claims) = vector.get("resolvedClaims") {
            let expected: Vec<Vec<u8>> = claims
                .as_array()
                .unwrap()
                .iter()
                .map(|c| hex::decode(c.as_str().unwrap().trim_start_matches("0x")).unwrap())
                .collect();
            let resolved: Vec<Vec<u8>> = tx
                .frames
                .iter()
                .filter(|f| f.is_proof())
                .map(|f| f.proof_parts().unwrap().resolve(&wide).to_vec())
                .collect();
            assert_eq!(resolved, expected, "{name}: resolved claims");
        }
        tx
    }

    #[test]
    fn eip8141_transaction_hash_vectors() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(TRANSACTION_HASH_VECTORS).unwrap();
        assert_eq!(
            vector_names(&vectors),
            [
                "no-proofs",
                "empty-proof",
                "mixed",
                "replace-sighash-proof",
                "replace-explicit-proof",
                "variable-sighash",
                "variable-32-40",
                "variable-40-32",
                "wide-40",
                "literal-40",
                "literal-41",
            ]
        );
        for vector in &vectors {
            let tx = check_transaction_hash_vector(vector);
            assert_eq!(
                tx.validate_static_constraints(),
                Ok(()),
                "{}: a valid transaction",
                vector["name"]
            );
        }
    }

    #[test]
    fn eip8250_transaction_hash_vectors() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(EIP8250_TRANSACTION_HASH_VECTORS).unwrap();
        assert_eq!(
            vector_names(&vectors),
            [
                "legacy-domain-no-proofs",
                "single-key-empty-proof",
                "mixed",
                "different-keys",
                "single-use",
                "replace-sighash-proof",
                "replace-explicit-proof",
            ]
        );
        for vector in &vectors {
            let tx = check_transaction_hash_vector(vector);
            // The payload root covers nonce keys, which EIP-8141 reserves: a
            // transaction carrying one fails the static constraints.
            let expected = if tx.nonce_keys.is_empty() {
                Ok(())
            } else {
                Err("nonce_keys must be empty".to_string())
            };
            assert_eq!(
                tx.validate_static_constraints(),
                expected,
                "{}",
                vector["name"]
            );
        }
        // A nonce key is covered by the signature hash.
        let keyed = decode_vector(vector_named(&vectors, "different-keys"));
        let mut other_key = keyed.clone();
        other_key.nonce_keys[0] += U256::one();
        assert_ne!(keyed.compute_sig_hash_40(), other_key.compute_sig_hash_40());
    }

    /// A proof replaced by another of the same length keeps the payload root, so the
    /// signing preimage, both signature hashes and the transaction hash, and changes
    /// the proof's root, the `proofs` root, the transaction root and so the payload
    /// hash and the transaction trie value: the vectors that replace one proof of
    /// `mixed`, and `replace_proof` reproducing them.
    #[test]
    fn a_same_length_proof_replacement_keeps_the_signature_hashes_and_changes_the_roots() {
        for vectors in [TRANSACTION_HASH_VECTORS, EIP8250_TRANSACTION_HASH_VECTORS] {
            let vectors: Vec<serde_json::Value> = serde_json::from_str(vectors).unwrap();
            let mixed = decode_vector(vector_named(&vectors, "mixed"));
            for (name, frame_index) in [("replace-sighash-proof", 0), ("replace-explicit-proof", 1)]
            {
                let replaced = decode_vector(vector_named(&vectors, name));
                assert_eq!(mixed.payload_root(), replaced.payload_root(), "{name}");
                assert_eq!(
                    mixed.signing_preimage(),
                    replaced.signing_preimage(),
                    "{name}"
                );
                assert_eq!(mixed.compute_sig_hash_40(), replaced.compute_sig_hash_40());
                assert_eq!(
                    mixed.compute_tx_hash(),
                    replaced.compute_tx_hash(),
                    "{name}"
                );
                assert_ne!(
                    mixed.try_payload_hash(),
                    replaced.try_payload_hash(),
                    "{name}"
                );
                assert_ne!(mixed.tx_ssz_root(), replaced.tx_ssz_root(), "{name}");
                assert_ne!(
                    frame_ssz::frame_tx_proofs_root(&mixed),
                    frame_ssz::frame_tx_proofs_root(&replaced),
                    "{name}"
                );
                let root = |tx: &FrameTransaction| {
                    compute_transactions_root(
                        &[Transaction::FrameTransaction(tx.clone())],
                        &NativeCrypto,
                    )
                    .unwrap()
                };
                assert_ne!(root(&mixed), root(&replaced), "{name}: transactions root");
                // `replace_proof` turns `mixed` into the vector.
                let proof = replaced.frames[frame_index].proof_parts().unwrap().proof;
                let mut rebuilt = mixed.clone();
                rebuilt.replace_proof(frame_index, proof).unwrap();
                assert_eq!(rebuilt, replaced, "{name}");
                assert_eq!(rebuilt.tx_ssz_root(), replaced.tx_ssz_root(), "{name}");
            }
        }
    }

    /// The payload root, and so the signature hash, depends on the proofs only
    /// through their lengths: it is the same whatever bytes the proofs hold, the
    /// transaction root is the fixed container of the payload root and the proofs
    /// root, and a proof of another length changes the payload root.
    #[test]
    fn the_payload_root_commits_to_each_proof_length_not_its_bytes() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(TRANSACTION_HASH_VECTORS).unwrap();
        let mixed = decode_vector(vector_named(&vectors, "mixed"));
        let mut zeroed = mixed.clone();
        for index in 0..zeroed.proof_frame_count() {
            let length = zeroed.frames[index].proof_parts().unwrap().proof.len();
            zeroed.replace_proof(index, &vec![0u8; length]).unwrap();
        }
        assert_ne!(zeroed, mixed);
        assert_eq!(zeroed.payload_root(), mixed.payload_root());
        assert_eq!(zeroed.compute_tx_hash(), mixed.compute_tx_hash());
        assert_eq!(
            mixed.tx_ssz_root().unwrap(),
            frame_ssz::hash_nodes(
                &mixed.payload_root().unwrap(),
                &frame_ssz::frame_tx_proofs_root(&mixed).unwrap()
            )
        );
        let mut longer = mixed.clone();
        let length = longer.frames[0].proof_parts().unwrap().proof.len();
        longer.replace_proof(0, &vec![0u8; length + 1]).unwrap();
        assert_ne!(longer.payload_root(), mixed.payload_root());
        assert_ne!(longer.compute_tx_hash(), mixed.compute_tx_hash());
    }

    /// EIP-8141's `chain_id` is a `uint256`: the `no-proofs` vector with a chain id
    /// of 2**64 or 2**256 - 1 round-trips through its typed encoding and has the
    /// payload root and 40-byte signature hash the EIP's reference implementation
    /// (`assets/eip-8141/frame_tx_hashes.py`) gives it.
    #[test]
    fn a_chain_id_wider_than_64_bits_round_trips_and_hashes_as_a_uint256() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(TRANSACTION_HASH_VECTORS).unwrap();
        let vector = vector_named(&vectors, "no-proofs");
        for (chain_id, payload_root, sig_hash_40) in [
            (
                U256::one() << 64,
                "69c95a309c0fbb432f4425de181e6890f1c4d6ae3c9f77f346a736559f4526b5bf71fa2b5421c70c",
                "1e8de1ee84bed61c2e4f4aa9c6f7fca70160e1430136c22990693a15c829899c2d833febc351fa14",
            ),
            (
                U256::MAX,
                "ca067a53dce5a294b259862ea0937a4ab3261106c1a0855ac5f9d647e8d52eda48695762e023fd66",
                "a432f3aaf0832972adace90ecdb45212eba24c2d6c298c0a2f54498d6352eb72baf7cfb34864ac57",
            ),
        ] {
            let mut tx = decode_vector(vector);
            tx.chain_id = chain_id;
            let encoded = Transaction::FrameTransaction(tx.clone()).encode_canonical_to_vec();
            let decoded = Transaction::decode_canonical(&encoded).unwrap();
            assert_eq!(decoded.chain_id(), Some(chain_id));
            let Transaction::FrameTransaction(decoded) = decoded else {
                panic!("not a frame transaction");
            };
            assert_eq!(decoded, tx);
            assert_eq!(
                decoded.payload_root().unwrap().to_vec(),
                hex::decode(payload_root).unwrap(),
                "{chain_id:#x}: payload root"
            );
            assert_eq!(
                decoded.compute_sig_hash_40().unwrap().0.to_vec(),
                hex::decode(sig_hash_40).unwrap(),
                "{chain_id:#x}: signature hash"
            );
        }
    }

    /// The EIP-8141 mixed signature vector (`assets/eip-8141/mixed-signatures.json` of
    /// the EIP): a valid transaction whose secp256k1 and leanSPHINCS proof frames sign
    /// its 32-byte and 40-byte signature hashes.
    const MIXED_SIGNATURES_VECTOR: &str = include_str!("testdata/eip8141_mixed_signatures.json");

    #[test]
    fn eip8141_mixed_signatures_vector() {
        let vector: serde_json::Value = serde_json::from_str(MIXED_SIGNATURES_VECTOR).unwrap();
        assert_eq!(vector["name"], "mixed-signatures");
        let tx = check_transaction_hash_vector(&vector);
        assert_eq!(tx.validate_static_constraints(), Ok(()));
        let wide = tx.compute_sig_hash_40().unwrap();
        let sig_hash = tx.compute_sig_hash().unwrap();

        // The secp256k1 proof frame claims its signer over the 32-byte signature hash
        // and the leanSPHINCS one its 40-byte public key over the 40-byte one; each
        // zero `msg` resolves to the signature hash of its length.
        let proof_frames: Vec<&Frame> = tx.frames.iter().filter(|f| f.is_proof()).collect();
        assert_eq!(
            proof_frames
                .iter()
                .map(|frame| frame.target)
                .collect::<Vec<_>>(),
            [FRAME_TX_SECP256K1_VERIFIER, FRAME_TX_LEANSPHINCS_VERIFIER]
        );
        let resolved: Vec<Vec<u8>> = proof_frames
            .iter()
            .map(|frame| frame.proof_parts().unwrap().resolve(&wide).to_vec())
            .collect();
        assert!(resolved[0].ends_with(sig_hash.as_bytes()));
        assert!(resolved[1].ends_with(wide.as_bytes()));
    }

    #[test]
    fn the_signature_hash_is_a_shake256_prefix_not_a_keccak() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(TRANSACTION_HASH_VECTORS).unwrap();
        let tx = decode_vector(&vectors[0]);
        let preimage = tx.signing_preimage().unwrap();
        assert_eq!(preimage.len(), 81);
        assert_eq!(preimage[0], 0x81);
        assert_eq!(&preimage[1..41], tx.payload_root().unwrap().as_slice());
        assert_eq!(
            &preimage[41..],
            [&[6u8, 0, 0, 8][..], &[0; 36]].concat().as_slice()
        );
        assert_ne!(tx.compute_sig_hash().unwrap(), keccak(preimage));
        assert_eq!(
            tx.compute_sig_hash_40().unwrap().0,
            ethrex_crypto::shake::shake256::<40>(&preimage)
        );
    }

    #[test]
    fn the_committed_proof_length_is_four_big_endian_bytes_below_2_pow_32() {
        assert_eq!(committed_proof_length(0), Ok([0, 0, 0, 0]));
        assert_eq!(committed_proof_length(65), Ok([0, 0, 0, 65]));
        assert_eq!(committed_proof_length(0x0102_0304), Ok([1, 2, 3, 4]));
        #[cfg(target_pointer_width = "64")]
        {
            let max = usize::try_from(u32::MAX).unwrap();
            assert_eq!(committed_proof_length(max), Ok([0xff; 4]));
            assert_eq!(
                committed_proof_length(max + 1),
                Err(ProofClaimError::ProofTooLong(max + 1))
            );
        }
    }

    /// The `data` of a proof frame's `BasicFrame` is its claim and the four bytes of
    /// its proof length: a proof frame whose proof is exactly those four bytes has
    /// the same `data` root, but its own committed length makes its frame root
    /// another, so no payload root stands for two transactions.
    #[test]
    fn a_proof_of_its_own_length_bytes_is_another_frame() {
        let a = make_test_frame_tx_with_proof();
        let mut b = a.clone();
        set_proof(&mut b, &[0, 0, 0, 65]);
        assert_ne!(a.payload_root(), b.payload_root());
        assert_ne!(a.compute_sig_hash(), b.compute_sig_hash());
        let mut c = a.clone();
        c.frames[0].mode = FrameMode::Default as u8;
        c.frames[0].data =
            Bytes::from([a.frames[0].proof_parts().unwrap().claim, &[0, 0, 0, 65]].concat());
        // Only the mode tells the elided-looking DEFAULT frame from the proof frame.
        assert_ne!(
            frame_ssz::frame_root(&c.frames[0]),
            frame_ssz::frame_root(&a.frames[0])
        );
    }

    /// Flag bits 3 and above are reserved: valid with no mode, so a frame of any mode
    /// that sets one, bit 6 among them, fails the static constraints.
    #[test]
    fn static_validation_rejects_every_reserved_flag_on_every_mode() {
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames.push(Frame {
            mode: FrameMode::Default as u8,
            ..tx.frames[2].clone()
        });
        assert_eq!(tx.validate_static_constraints(), Ok(()));
        for index in 0..tx.frames.len() {
            for bit in 3..8 {
                let mut flagged = tx.clone();
                flagged.frames[index].flags |= 1 << bit;
                let error = flagged.validate_static_constraints().unwrap_err();
                assert!(
                    error.contains("invalid flags for its mode"),
                    "frame {index}, bit {bit}: {error}"
                );
            }
        }
    }

    /// A fee field of `2**128` or more does not fit the SSZ `uint128`: no encoding of
    /// it decodes, and a transaction built with one in memory fails static validation
    /// and has no signature hash, transaction hash, payload hash, tree root or trie
    /// value, so no list holding it has a transactions root. Its stand-in hash is the
    /// Keccak-256 hash of its encoding, never cached, and `2**128 - 1` hashes.
    #[test]
    fn a_fee_of_2_pow_128_has_no_tree_hash() {
        let at_bound = U256::from(u128::MAX) + U256::one();
        for (set, error) in [
            (
                (|tx: &mut FrameTransaction, fee| tx.max_fee = fee)
                    as fn(&mut FrameTransaction, U256),
                FrameHashError::MaxFeeTooLarge,
            ),
            (
                |tx: &mut FrameTransaction, fee| tx.max_priority_fee_per_gas = fee,
                FrameHashError::MaxPriorityFeeTooLarge,
            ),
        ] {
            let mut below = make_test_frame_tx_with_proof();
            set(&mut below, U256::from(u128::MAX));
            assert!(below.compute_sig_hash_40().is_ok());
            assert!(below.tx_ssz_root().is_ok());
            assert_eq!(below.check_hashable(), Ok(()));

            let mut tx = make_test_frame_tx_with_proof();
            set(&mut tx, at_bound);
            assert_eq!(tx.check_hashable(), Err(error));
            assert_eq!(tx.payload_root(), Err(error));
            assert_eq!(tx.signing_preimage(), Err(error));
            assert_eq!(tx.compute_sig_hash_40(), Err(error));
            assert_eq!(tx.compute_tx_hash(), Err(error));
            assert_eq!(tx.tx_ssz_root(), Err(error));
            assert_eq!(tx.try_payload_hash(), Err(error));
            assert_eq!(tx.trie_value(), Err(error));
            assert!(tx.validate_static_constraints().is_err());

            let tx = Transaction::FrameTransaction(tx);
            let raw = tx.encode_canonical_to_vec();
            assert_eq!(tx.try_hash(&NativeCrypto), Err(error));
            assert_eq!(tx.try_payload_hash(&NativeCrypto), Err(error));
            assert_eq!(tx.hash(&NativeCrypto), keccak(&raw));
            assert_eq!(tx.payload_hash(&NativeCrypto), keccak(&raw));
            let mut buf = vec![0xaa];
            assert_eq!(tx.encode_trie_value_into(&mut buf), Err(error));
            assert_eq!(buf, [0xaa], "a partial trie value was written");
            assert_eq!(
                compute_transactions_root(std::slice::from_ref(&tx), &NativeCrypto),
                Err(error)
            );
            // Neither the seeded decoder nor the payload leaf hasher, on its batched
            // and its scalar path, takes its encoding.
            let undecodable = Transaction::decode_canonical(&raw);
            assert!(
                matches!(&undecodable, Err(err) if err.to_string().ends_with("exceeds 128 bits")),
                "{undecodable:?}"
            );
            assert_eq!(
                Transaction::decode_canonical_seeded(&raw, &NativeCrypto),
                undecodable
            );
            for crypto in [&NativeCrypto as &dyn Crypto, &ScalarOnlyCrypto] {
                let trie = ethrex_trie::OrderedTrie::new(1);
                let mut out = Vec::new();
                let mut leaves = [ethrex_trie::NodeHash::default()];
                Transaction::decode_canonical_chunk_with_ordered_leaves(
                    &[0],
                    &[raw.as_slice()],
                    &trie,
                    crypto,
                    &mut Vec::new(),
                    &mut out,
                    &mut leaves,
                );
                assert_eq!(out, std::slice::from_ref(&undecodable), "{crypto:?}");
            }
        }
    }

    /// A provider without batched Keccak-256, so the payload leaf hasher takes its
    /// scalar path on every host; `NativeCrypto` batches on x86-64 only.
    #[derive(Debug)]
    struct ScalarOnlyCrypto;

    impl Crypto for ScalarOnlyCrypto {
        fn supports_keccak256_batch(&self) -> bool {
            false
        }
    }

    /// A transactions root over a mixed list: each ordinary transaction's leaf is its
    /// typed encoding and each frame transaction's `FRAME_TX_TYPE ||
    /// hash_tree_root(ssz_transaction(tx))`, on both sides of the parallel
    /// threshold and through the payload leaf hasher, batched and scalar, which
    /// agrees with it.
    #[test]
    fn a_mixed_transactions_root_holds_frame_transactions_by_their_ssz_root() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(TRANSACTION_HASH_VECTORS).unwrap();
        let frames: Vec<Transaction> = vectors
            .iter()
            .map(|vector| Transaction::FrameTransaction(decode_vector(vector)))
            .collect();
        let ordinary = |nonce: u64| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce,
                gas_limit: 21_000,
                ..Default::default()
            })
        };
        for count in [2usize, 15, 16, 17, 40] {
            let txs: Vec<Transaction> = (0..count)
                .map(|i| {
                    if i % 2 == 0 {
                        ordinary(i as u64)
                    } else {
                        frames[i % frames.len()].clone()
                    }
                })
                .collect();
            let expected = ethrex_trie::Trie::compute_hash_from_unsorted_iter(
                txs.iter().enumerate().map(|(idx, tx)| {
                    let value = match tx {
                        Transaction::FrameTransaction(frame_tx) => {
                            frame_tx.trie_value().unwrap().to_vec()
                        }
                        _ => tx.encode_canonical_to_vec(),
                    };
                    (idx.encode_to_vec(), value)
                }),
                &NativeCrypto,
            );
            assert_eq!(
                compute_transactions_root(&txs, &NativeCrypto),
                Ok(expected),
                "{count} transactions"
            );
            let raws: Vec<Vec<u8>> = txs.iter().map(|tx| tx.encode_canonical_to_vec()).collect();
            let raw_slices: Vec<&[u8]> = raws.iter().map(Vec::as_slice).collect();
            let indices: Vec<usize> = (0..count).collect();
            for crypto in [&NativeCrypto as &dyn Crypto, &ScalarOnlyCrypto] {
                let trie = ethrex_trie::OrderedTrie::new(count);
                let mut out = Vec::new();
                let mut leaves = vec![ethrex_trie::NodeHash::default(); count];
                Transaction::decode_canonical_chunk_with_ordered_leaves(
                    &indices,
                    &raw_slices,
                    &trie,
                    crypto,
                    &mut Vec::new(),
                    &mut out,
                    &mut leaves,
                );
                assert!(out.iter().all(Result::is_ok), "{count} transactions decode");
                assert_eq!(
                    trie.root(&leaves, crypto),
                    expected,
                    "{crypto:?}: {count} leaves"
                );
            }
        }
    }

    #[test]
    fn p2p_payload_hash_is_that_of_the_transaction_never_of_its_wrapper() {
        use crate::types::BYTES_PER_BLOB;

        let tx = make_test_frame_tx_with_proof();
        let payload_hash = tx.payload_hash(&NativeCrypto);
        assert_ne!(payload_hash, tx.compute_tx_hash().unwrap());
        assert_eq!(
            P2PTransaction::FrameTransaction(tx.clone())
                .try_payload_hash()
                .unwrap(),
            payload_hash
        );

        let with_blobs = FrameTransaction {
            blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
            ..tx
        };
        let bundle = BlobsBundle {
            blobs: vec![[0x11; BYTES_PER_BLOB]],
            commitments: vec![[0x22; 48]],
            proofs: vec![[0x33; 48]],
            version: 0,
        };
        let wrapped = P2PTransaction::with_blobs_bundle(
            Transaction::FrameTransaction(with_blobs.clone()),
            bundle,
        )
        .expect("a blob-carrying frame transaction wraps");
        assert_eq!(
            wrapped.try_payload_hash().unwrap(),
            with_blobs.payload_hash(&NativeCrypto)
        );
        assert_ne!(
            wrapped.try_payload_hash().unwrap(),
            keccak(wrapped.encode_canonical_to_vec()),
            "the payload hash was taken over the wrapper"
        );

        // Every other type is tracked by its transaction hash.
        let legacy = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 7,
            ..Default::default()
        });
        assert_eq!(
            legacy.payload_hash(&NativeCrypto),
            legacy.hash(&NativeCrypto)
        );
    }

    #[test]
    fn a_mempool_transaction_carries_its_payload_hash() {
        let tx = Transaction::FrameTransaction(make_test_frame_tx_with_proof());
        let sender = Address::from_low_u64_be(0xABCD);
        let pooled = MempoolTransaction::new(tx.clone(), sender).unwrap();
        assert_eq!(pooled.payload_hash(), tx.payload_hash(&NativeCrypto));
        assert_ne!(pooled.payload_hash(), tx.hash(&NativeCrypto));
        // Its encoding decodes back to it, its timestamp and sender included, and
        // decoding computes the payload hash again from the decoded transaction.
        let decoded = MempoolTransaction::decode(&pooled.encode_to_vec()).unwrap();
        assert_eq!(decoded, pooled);
        assert_eq!(decoded.time(), pooled.time());
        assert_eq!(decoded.sender(), sender);
        assert_eq!(decoded.payload_hash(), pooled.payload_hash());
    }

    #[test]
    fn test_cost_without_base_fee_eip4844_includes_blob_gas() {
        // Regression test for mempool balance check: for EIP-4844 txs,
        // cost_without_base_fee() MUST include blob_gas_used * max_fee_per_blob_gas.
        // Every peer client (geth, reth, nethermind, erigon, besu) does this.
        use crate::constants::GAS_PER_BLOB;

        let max_fee_per_gas: u64 = 100;
        let gas: u64 = 21_000;
        let value = U256::from(7u64);
        let max_fee_per_blob_gas = U256::from(50u64);
        let blob_count: usize = 1;

        let tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            max_fee_per_gas,
            gas,
            value,
            max_fee_per_blob_gas,
            blob_versioned_hashes: vec![H256::zero(); blob_count],
            ..Default::default()
        });

        let got = tx.cost_without_base_fee().expect("cost is computable");

        let gas_cost = U256::from(max_fee_per_gas) * U256::from(gas);
        let blob_gas = U256::from(GAS_PER_BLOB) * U256::from(blob_count as u64);
        let blob_cost = blob_gas * max_fee_per_blob_gas;
        let expected = gas_cost + blob_cost + value;

        assert_eq!(
            got, expected,
            "blob-gas term missing from cost_without_base_fee() for EIP-4844"
        );
    }

    #[test]
    fn wrapped_eip4844_length_matches_canonical_encoding() {
        use crate::types::BYTES_PER_BLOB;

        let empty_bundle = BlobsBundle::default();
        let one_blob_v0 = BlobsBundle {
            blobs: vec![[0x11; BYTES_PER_BLOB]],
            commitments: vec![[0x22; 48]],
            proofs: vec![[0x33; 48]],
            version: 0,
        };
        let two_blobs_v1 = BlobsBundle {
            blobs: vec![[0xaa; BYTES_PER_BLOB]; 2],
            commitments: vec![[0xbb; 48]; 2],
            proofs: vec![[0xcc; 48]; 256],
            version: 1,
        };

        let cases = [
            (None, empty_bundle.clone()),
            (Some(0), empty_bundle.clone()),
            (Some(1), empty_bundle.clone()),
            (Some(128), empty_bundle),
            (None, one_blob_v0),
            (Some(1), two_blobs_v1.clone()),
            (Some(128), two_blobs_v1),
        ];

        for (wrapper_version, blobs_bundle) in cases {
            let tx = EIP4844Transaction {
                nonce: 7,
                gas: 21_000,
                blob_versioned_hashes: vec![
                    H256::from_low_u64_be(1);
                    blobs_bundle.commitments.len()
                ],
                ..Default::default()
            };
            let sidecar_len =
                wrapped_eip4844_sidecar_fields_rlp_len(wrapper_version, &blobs_bundle);
            let canonical_from_fields =
                wrapped_eip4844_canonical_len_from_sidecar_fields(&tx, sidecar_len);
            let wrapped = WrappedEIP4844Transaction {
                tx,
                wrapper_version,
                blobs_bundle,
            };
            let encoded_rlp = wrapped.encode_to_vec();
            assert_eq!(wrapped.length(), encoded_rlp.len());
            let p2p_tx = P2PTransaction::EIP4844TransactionWithBlobs(wrapped);
            let canonical_encoded = p2p_tx.encode_canonical_to_vec();
            assert_eq!(p2p_tx.encode_canonical_len(), canonical_encoded.len());
            assert_eq!(canonical_from_fields, canonical_encoded.len());
        }
    }

    #[test]
    fn wrapped_blob_carrying_canonical_len_from_sidecar_fields_matches_the_wire_encoding() {
        use crate::types::BYTES_PER_BLOB;

        let empty_bundle = BlobsBundle::default();
        let one_blob_v0 = BlobsBundle {
            blobs: vec![[0x11; BYTES_PER_BLOB]],
            commitments: vec![[0x22; 48]],
            proofs: vec![[0x33; 48]],
            version: 0,
        };
        let two_blobs_v1 = BlobsBundle {
            blobs: vec![[0xaa; BYTES_PER_BLOB]; 2],
            commitments: vec![[0xbb; 48]; 2],
            proofs: vec![[0xcc; 48]; 256],
            version: 1,
        };

        for blobs_bundle in [empty_bundle, one_blob_v0, two_blobs_v1] {
            let wrapper_version = (blobs_bundle.version != 0).then_some(blobs_bundle.version);
            let sidecar_len =
                wrapped_eip4844_sidecar_fields_rlp_len(wrapper_version, &blobs_bundle);
            let hashes = vec![H256::from_low_u64_be(1); blobs_bundle.commitments.len().max(1)];
            let eip4844 = Transaction::EIP4844Transaction(EIP4844Transaction {
                nonce: 7,
                gas: 21_000,
                blob_versioned_hashes: hashes.clone(),
                ..Default::default()
            });
            let frame = Transaction::FrameTransaction(FrameTransaction {
                nonce: 7,
                blob_versioned_hashes: hashes,
                ..Default::default()
            });
            for tx in [eip4844, frame] {
                let from_fields =
                    wrapped_blob_carrying_canonical_len_from_sidecar_fields(&tx, sidecar_len);
                let p2p_tx = P2PTransaction::with_blobs_bundle(tx, blobs_bundle.clone())
                    .expect("a blob-carrying transaction wraps");
                assert_eq!(from_fields, Some(p2p_tx.encode_canonical_to_vec().len()));
            }
        }

        // A frame transaction without blobs has no wrapped form.
        let plain_frame = Transaction::FrameTransaction(FrameTransaction::default());
        assert_eq!(
            wrapped_blob_carrying_canonical_len_from_sidecar_fields(&plain_frame, 0),
            None
        );
    }

    #[cfg(not(target_os = "zkvm"))]
    #[test]
    fn test_verified_signer_record_batch_refresh_restores_protected_entries() {
        let mut records = Vec::new();
        for i in 0u64..8 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[..8]
                .copy_from_slice(&0xfeed_0000_0000_0000u64.wrapping_add(i).to_be_bytes());
            hash_bytes[24..].copy_from_slice(&0xcafe_babe_1234_5678u64.to_be_bytes());
            let tx_hash = H256::from(hash_bytes);
            let sender = Address::from_low_u64_be(0x9000 + i);
            records.push(VerifiedSignerRecord { tx_hash, sender });
        }

        // First insert via batch refresh, then explicitly evict the first record from its shard's
        // protected LRU and verify that a second batch refresh restores it cleanly.
        VerifiedSignerRecord::refresh_batch_in_global_cache(records.iter());
        let evicted = records[0];
        {
            let shard = signer_cache_shard(&evicted.tx_hash);
            let mut cache = shard.lock().unwrap();
            assert_eq!(cache.protected.pop(&evicted.tx_hash), Some(evicted.sender));
            assert!(cache.protected.get(&evicted.tx_hash).is_none());
        }

        VerifiedSignerRecord::refresh_batch_in_global_cache(records.iter());

        for rec in &records {
            let shard = signer_cache_shard(&rec.tx_hash);
            let mut cache = shard.lock().unwrap();
            assert_eq!(
                cache.protected.get(&rec.tx_hash).copied(),
                Some(rec.sender),
                "batch refresh must restore every verified record into its shard's protected tier"
            );
        }
    }

    #[cfg(all(not(target_os = "zkvm"), feature = "secp256k1"))]
    #[test]
    fn test_sender_and_hash_concurrent_lock_free_recovery_parity() {
        let secret = secp256k1::SecretKey::from_byte_array(&[0x37; 32]).unwrap();
        let mut legacy = LegacyTransaction {
            nonce: 42,
            gas_price: U256::from(2_000_000_000u64),
            gas: 21_000,
            to: TxKind::Call(Address::repeat_byte(0xab)),
            value: U256::from(1234u64),
            v: U256::from(37u64), // chain_id = 1
            ..Default::default()
        };
        let (payload, _) = Transaction::LegacyTransaction(legacy.clone())
            .signing_payload()
            .unwrap()
            .unwrap();
        let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, &secret)
            .serialize_compact();
        legacy.r = U256::from_big_endian(&signature[..32]);
        legacy.s = U256::from_big_endian(&signature[32..]);
        legacy.v += U256::from(i32::from(recovery_id));
        let tx = std::sync::Arc::new(Transaction::LegacyTransaction(legacy));

        assert!(tx.cached_sender().is_none());
        let expected_sender = tx.compute_sender(&NativeCrypto).unwrap();
        let expected_hash = tx.compute_hash(&NativeCrypto);

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let tx = std::sync::Arc::clone(&tx);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let sender = tx.sender(&NativeCrypto).unwrap();
                    let hash = tx.hash(&NativeCrypto);
                    (sender, hash)
                })
            })
            .collect();

        for h in handles {
            let (sender, hash) = h.join().unwrap();
            assert_eq!(sender, expected_sender);
            assert_eq!(hash, expected_hash);
        }
        assert_eq!(tx.cached_sender(), Some(expected_sender));
    }

    #[cfg(all(not(target_os = "zkvm"), feature = "secp256k1"))]
    #[test]
    fn test_verified_hash_caches_sealed_digest_and_invalidates_on_mutation() {
        let secret = secp256k1::SecretKey::from_byte_array(&[0x49; 32]).unwrap();
        let mut legacy = LegacyTransaction {
            nonce: 7,
            gas_price: U256::from(2_000_000_000u64),
            gas: 21_000,
            to: TxKind::Call(Address::repeat_byte(0xcd)),
            value: U256::from(555u64),
            v: U256::from(37u64),
            ..Default::default()
        };
        let (payload, _) = Transaction::LegacyTransaction(legacy.clone())
            .signing_payload()
            .unwrap()
            .unwrap();
        let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, &secret)
            .serialize_compact();
        legacy.r = U256::from_big_endian(&signature[..32]);
        legacy.s = U256::from_big_endian(&signature[32..]);
        legacy.v += U256::from(i32::from(recovery_id));

        let mut tx = Transaction::LegacyTransaction(legacy);
        assert!(tx.verified_decoded_hash().is_none());

        // Calling `sender` populates the probationary tier and seeds `verified_digest` so
        // `refresh_global_signer_cache` promotes in O(1) without re-encoding.
        let sender = tx.sender(&NativeCrypto).unwrap();
        let h1 = tx.verified_decoded_hash().expect("verified_digest seeded");
        assert_eq!(h1, tx.compute_verified_hash(&NativeCrypto));
        tx.refresh_global_signer_cache(&NativeCrypto);
        {
            let shard = signer_cache_shard(&h1);
            let mut cache = shard.lock().unwrap();
            assert_eq!(cache.protected.get(&h1).copied(), Some(sender));
        }

        // Mutating any canonical field invalidates the sealed snapshot and recomputes fresh hash.
        if let Transaction::LegacyTransaction(inner) = &mut tx {
            inner.nonce = 8;
        }
        assert!(tx.verified_decoded_hash().is_none());
        let h2 = tx.verified_hash(&NativeCrypto);
        assert_ne!(h2, h1);
        assert_eq!(h2, tx.compute_verified_hash(&NativeCrypto));
    }
}
