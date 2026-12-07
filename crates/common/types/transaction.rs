use std::{
    cmp::min,
    collections::BTreeMap,
    fmt::Display,
    num::NonZeroUsize,
    sync::{LazyLock, Mutex},
};

use crate::utils::keccak;
use bytes::Bytes;
use ethereum_types::{Address, H256, U256};
use ethrex_crypto::{Crypto, CryptoError, NativeCrypto};
use lru::LruCache;
pub use mempool::MempoolTransaction;

const MAX_SIGNER_CACHE_ENTRIES: usize = 100_000;

/// Global cache mapping transaction hash → recovered sender address.
/// Keyed by tx hash (unique per transaction), so each entry is safe to reuse.
/// Not suitable for EIP-7702 authorization tuples where the same message hash
/// can correspond to different signers (the message excludes the signature).
/// Uses LRU eviction to avoid periodic cold-start spikes from clearing all entries.
///
/// Lock with `.unwrap_or_else(|e| e.into_inner())` — a poisoned mutex just means
/// a thread panicked mid-update; the LruCache invariants are maintained by the
/// std Mutex (data is still accessible), and a missing entry only costs one
/// redundant recovery, so it's safe to keep using.
pub static GLOBAL_SIGNER_CACHE: LazyLock<Mutex<LruCache<H256, Address>>> = LazyLock::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(MAX_SIGNER_CACHE_ENTRIES).expect("MAX_SIGNER_CACHE_ENTRIES is non-zero"),
    ))
});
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
    encode::{PayloadRLPEncode, RLPEncode},
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};

#[cfg(all(feature = "zisk", target_arch = "riscv64"))]
use super::unsync_cell::OnceCell;
use crate::types::{
    AccessList, AuthorizationList, BlobsBundle, constants::VERSIONED_HASH_VERSION_KZG,
};
#[cfg(not(all(feature = "zisk", target_arch = "riscv64")))]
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
                EnvelopeTxType::Frame => {
                    if WrappedFrameTransaction::is_wrapped(tx_encoding)? {
                        P2PTransaction::FrameTransactionWithBlobs(WrappedFrameTransaction::decode(
                            tx_encoding,
                        )?)
                    } else {
                        P2PTransaction::FrameTransaction(FrameTransaction::decode(tx_encoding)?)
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

#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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
}

#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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
    pub signature_y_parity: bool,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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
    pub signature_y_parity: bool,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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
    pub signature_y_parity: bool,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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
    pub signature_y_parity: bool,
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
}
#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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

    /// Returns a reference to the `cached_canonical` cell for non-legacy
    /// transaction types, or `None` for legacy transactions.
    fn cached_canonical_cell(&self) -> Option<&OnceCell<Vec<u8>>> {
        match self {
            Transaction::LegacyTransaction(_) => None,
            Transaction::EIP2930Transaction(t) => Some(&t.cached_canonical),
            Transaction::EIP1559Transaction(t) => Some(&t.cached_canonical),
            Transaction::EIP4844Transaction(t) => Some(&t.cached_canonical),
            Transaction::EIP7702Transaction(t) => Some(&t.cached_canonical),
            Transaction::PrivilegedL2Transaction(t) => Some(&t.cached_canonical),
            Transaction::FeeTokenTransaction(t) => Some(&t.cached_canonical),
            Transaction::FrameTransaction(t) => Some(&t.cached_canonical),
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
                let canonical = self.encode_canonical_to_vec();
                <[u8] as RLPEncode>::encode(canonical.as_slice(), buf)
            }
        };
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
        };
        Ok((tx, decoder.finish()?))
    }
}

/// The bytes a transaction's signature covers, paired with the 65-byte
/// `r || s || v` signature itself. See [`Transaction::signing_payload`].
pub type SigningPayload = (Vec<u8>, [u8; 65]);

impl Transaction {
    pub fn sender(&self, crypto: &dyn Crypto) -> Result<Address, CryptoError> {
        // Frame transactions have explicit sender, no ECDSA recovery
        if let Transaction::FrameTransaction(tx) = self {
            return Ok(tx.sender);
        }
        let sender_cache = match self {
            Transaction::LegacyTransaction(tx) => &tx.sender_cache,
            Transaction::EIP2930Transaction(tx) => &tx.sender_cache,
            Transaction::EIP1559Transaction(tx) => &tx.sender_cache,
            Transaction::EIP4844Transaction(tx) => &tx.sender_cache,
            Transaction::EIP7702Transaction(tx) => &tx.sender_cache,
            Transaction::PrivilegedL2Transaction(tx) => &tx.sender_cache,
            Transaction::FeeTokenTransaction(tx) => &tx.sender_cache,
            Transaction::FrameTransaction(_) => unreachable!(),
        };
        sender_cache
            .get_or_try_init(|| {
                let tx_hash = self.hash(crypto);
                // Fast path: check process-level signer cache
                let mut cache = GLOBAL_SIGNER_CACHE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(&addr) = cache.get(&tx_hash) {
                    return Ok(addr);
                }
                drop(cache);
                // Slow path: actual secp256k1 recovery
                let sender = self.compute_sender(crypto)?;
                // Store in global cache for future lookups (LRU evicts oldest on overflow)
                GLOBAL_SIGNER_CACHE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .put(tx_hash, sender);
                Ok(sender)
            })
            .copied()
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
                let parity = match self.chain_id() {
                    Some(chain_id) => tx.v.checked_sub(U256::from(35) + U256::from(chain_id) * 2),
                    None => tx.v.checked_sub(U256::from(27)),
                };
                let signature_y_parity = match parity {
                    Some(parity) if parity.is_zero() => false,
                    Some(parity) if parity == U256::one() => true,
                    _ => return Err(CryptoError::InvalidSignature),
                };
                let mut buf = vec![];
                match self.chain_id() {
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
                sig[64] = tx.signature_y_parity as u8;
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
                sig[64] = tx.signature_y_parity as u8;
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
                sig[64] = tx.signature_y_parity as u8;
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
                sig[64] = tx.signature_y_parity as u8;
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
                sig[64] = tx.signature_y_parity as u8;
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

    pub fn chain_id(&self) -> Option<u64> {
        match self {
            Transaction::LegacyTransaction(tx) => derive_legacy_chain_id(tx.v),
            Transaction::EIP2930Transaction(tx) => Some(tx.chain_id),
            Transaction::EIP1559Transaction(tx) => Some(tx.chain_id),
            Transaction::EIP4844Transaction(tx) => Some(tx.chain_id),
            Transaction::EIP7702Transaction(tx) => Some(tx.chain_id),
            Transaction::PrivilegedL2Transaction(tx) => Some(tx.chain_id),
            Transaction::FeeTokenTransaction(tx) => Some(tx.chain_id),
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
            // EIP-8250: the sequence shared by the selected nonce keys. It equals the
            // sender's account nonce only for the empty key set.
            Transaction::FrameTransaction(tx) => tx.nonce_seq,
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
            // A stripped proof frame keeps no digest of its proof, so the hash of
            // such a transaction is not reconstructed here.
            Transaction::FrameTransaction(tx) if !tx.has_stripped_proofs() => {
                return tx.compute_tx_hash();
            }
            _ => {}
        }
        H256(crypto.keccak256(&self.encode_canonical_to_vec()))
    }

    pub fn hash(&self, crypto: &dyn Crypto) -> H256 {
        let inner_hash = match self {
            Transaction::LegacyTransaction(tx) => &tx.inner_hash,
            Transaction::EIP2930Transaction(tx) => &tx.inner_hash,
            Transaction::EIP1559Transaction(tx) => &tx.inner_hash,
            Transaction::EIP4844Transaction(tx) => &tx.inner_hash,
            Transaction::EIP7702Transaction(tx) => &tx.inner_hash,
            Transaction::PrivilegedL2Transaction(tx) => &tx.inner_hash,
            Transaction::FeeTokenTransaction(tx) => &tx.inner_hash,
            Transaction::FrameTransaction(tx) => &tx.inner_hash,
        };

        *inner_hash.get_or_init(|| self.compute_hash(crypto))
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

#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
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
    pub signature_y_parity: bool,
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
    /// EIP-7906 `ASSERT`: a read-only assertion frame. `ASSERT` frames form a
    /// trailing suffix of the frame list and are the only context in which
    /// `TXTRACE` and `EVENTDATACOPY` are valid. One that fails reverts
    /// the execution body without invalidating the transaction.
    Assert = 4,
}

impl FrameMode {
    /// Convert from the lower 8 bits of the mode field.
    /// Returns None for reserved values (5-255).
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(FrameMode::Default),
            1 => Some(FrameMode::Verify),
            2 => Some(FrameMode::Sender),
            3 => Some(FrameMode::Proof),
            4 => Some(FrameMode::Assert),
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
            FrameMode::Assert => 4,
        }
    }
}

/// EIP-8141 Frame: a single execution step within a frame transaction.
///
/// `mode` is the execution mode (0=DEFAULT, 1=VERIFY, 2=SENDER, 3=ASSERT,
/// 4=PROOF; 5-255 reserved).
/// `flags` bits: 0-1 = APPROVE scope restriction, 2 = atomic batch flag (valid
/// on DEFAULT and SENDER frames only), 3 = committed proof and 4 = readable
/// proof (valid on PROOF frames only), 5-7 reserved (must be zero).
#[derive(Clone, Debug, PartialEq, Eq, Default, RSerialize, RDeserialize, Archive)]
pub struct Frame {
    pub mode: u8,
    pub flags: u8,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::H160Wrapper>)]
    pub target: Option<Address>,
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

    /// The claim a proof frame's data opens with, `key || msg`. Shorter than
    /// `PROOF_CLAIM_LENGTH` only for a frame static validation rejects.
    pub fn proof_claim(&self) -> &[u8] {
        self.data.get(..PROOF_CLAIM_LENGTH).unwrap_or(&self.data)
    }

    /// The proof of a proof frame: its data after the claim.
    pub fn proof_bytes(&self) -> &[u8] {
        self.data.get(PROOF_CLAIM_LENGTH..).unwrap_or(&[])
    }

    /// The `key` of a proof frame's claim. Zero when the data cannot hold one,
    /// which static validation rejects.
    pub fn proof_key(&self) -> H256 {
        self.data
            .get(..32)
            .map(H256::from_slice)
            .unwrap_or_default()
    }

    /// The `msg` of a proof frame's claim as it is encoded: zero stands for the
    /// canonical signature hash.
    pub fn proof_msg(&self) -> H256 {
        self.data
            .get(32..PROOF_CLAIM_LENGTH)
            .map(H256::from_slice)
            .unwrap_or_default()
    }

    /// Whether the canonical signature hash commits to this proof frame's proof
    /// through its digest (`PROOF_COMMIT_FLAG`).
    pub fn commits_proof(&self) -> bool {
        self.flags & PROOF_COMMIT_FLAG != 0
    }

    /// Whether `VERIFY` frames may read this proof frame's data
    /// (`PROOF_READ_FLAG`).
    pub fn proof_is_readable(&self) -> bool {
        self.flags & PROOF_READ_FLAG != 0
    }

    /// An expiry verifier frame is a VERIFY frame targeting EXPIRY_VERIFIER
    /// (EIP-8141).
    pub fn is_expiry_verifier(&self) -> bool {
        self.execution_mode() == FrameMode::Verify
            && self.target == Some(frame_tx_expiry_verifier())
    }

    /// EIP-8272 §Recent root verifier frame: a VERIFY frame to `RECENT_ROOT_ADDRESS`
    /// with no flags, no value, no state budget, and data that is one to sixteen
    /// packed 72-byte tuples. A frame to that address with any other shape is an
    /// ordinary frame, which the contract handles as such and the public mempool
    /// judges by the ordinary rules.
    pub fn is_recent_root_verifier(&self) -> bool {
        let len = self.data.len();
        self.execution_mode() == FrameMode::Verify
            && self.target == Some(frame_tx_recent_root())
            && self.flags == 0
            && self.value.is_zero()
            && self.state_gas_limit == 0
            && (FRAME_TX_RECENT_ROOT_TUPLE_BYTES
                ..=FRAME_TX_MAX_RECENT_ROOT_REFERENCES * FRAME_TX_RECENT_ROOT_TUPLE_BYTES)
                .contains(&len)
            && len.is_multiple_of(FRAME_TX_RECENT_ROOT_TUPLE_BYTES)
    }

    /// The tuples a recent root verifier frame carries, in order. Empty for any frame
    /// [`Frame::is_recent_root_verifier`] rejects.
    pub fn recent_root_tuples(&self) -> Vec<RecentRootReference> {
        if !self.is_recent_root_verifier() {
            return Vec::new();
        }
        self.data
            .chunks_exact(FRAME_TX_RECENT_ROOT_TUPLE_BYTES)
            .filter_map(RecentRootReference::from_tuple_bytes)
            .collect()
    }
}

impl RLPEncode for Frame {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        // target: encode as address or RLP null (empty bytes) for None
        let target_kind = match self.target {
            Some(addr) => TxKind::Call(addr),
            None => TxKind::Create, // RLP_NULL encodes "no target" → sender
        };
        Encoder::new(buf)
            .encode_field(&(self.mode as u64))
            .encode_field(&(self.flags as u64))
            .encode_field(&target_kind)
            .encode_field(&(self.gas_limit, self.state_gas_limit))
            .encode_field(&self.value)
            .encode_field(&self.data)
            .finish();
    }
}

impl RLPDecode for Frame {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (decoded, rest) = DecodedFrame::decode_unfinished(rlp)?;
        if decoded.stripped_proof_len.is_some() {
            return Err(RLPDecodeError::Custom(
                "A stripped proof frame decodes only as part of its transaction".to_string(),
            ));
        }
        Ok((decoded.frame, rest))
    }
}

/// A frame as the encoding of its transaction carries it, with the length of its
/// proof when the proof was stripped (see [`FrameTransaction::stripped_proofs`]).
struct DecodedFrame {
    frame: Frame,
    stripped_proof_len: Option<u64>,
}

impl RLPDecode for DecodedFrame {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (mode_u64, decoder): (u64, _) = decoder.decode_field("mode")?;
        let mode = u8::try_from(mode_u64)
            .map_err(|_| RLPDecodeError::Custom(format!("Frame mode too large: {mode_u64}")))?;
        let (flags_u64, decoder): (u64, _) = decoder.decode_field("flags")?;
        let flags = u8::try_from(flags_u64)
            .map_err(|_| RLPDecodeError::Custom(format!("Frame flags too large: {flags_u64}")))?;
        let (target_kind, decoder): (TxKind, _) = decoder.decode_field("target")?;
        let target = match target_kind {
            TxKind::Call(addr) => Some(addr),
            TxKind::Create => None,
        };
        let ((gas_limit, state_gas_limit), decoder): ((u64, u64), _) =
            decoder.decode_field("limits")?;
        let (value, decoder): (U256, _) = decoder.decode_field("value")?;
        // EIP-8141 §Aggregation: the `data` of a proof frame is a byte string or,
        // once its proof was stripped, the list `[claim, proof_length]`. No other
        // frame has a list for its `data`.
        let (stripped, decoder): (Option<(Bytes, u64)>, _) = if mode == FrameMode::Proof as u8 {
            decoder.decode_optional_field()
        } else {
            (None, decoder)
        };
        let (data, stripped_proof_len, decoder) = match stripped {
            Some((claim, proof_len)) => {
                if claim.len() != PROOF_CLAIM_LENGTH {
                    return Err(RLPDecodeError::Custom(format!(
                        "Stripped proof frame must hold a {PROOF_CLAIM_LENGTH}-byte claim, got {} bytes",
                        claim.len()
                    )));
                }
                (claim, Some(proof_len), decoder)
            }
            None => {
                let (data, decoder) = decoder.decode_field("data")?;
                (data, None, decoder)
            }
        };
        let frame = Frame {
            mode,
            flags,
            target,
            gas_limit,
            state_gas_limit,
            value,
            data,
        };
        Ok((
            DecodedFrame {
                frame,
                stripped_proof_len,
            },
            decoder.finish()?,
        ))
    }
}

/// Encodes `frame` with its `data` in elided form (EIP-8141 §Signature Hash): the
/// list of its claim and `proof_len`, extended with `digest` when there is one.
fn encode_elided_frame(
    frame: &Frame,
    proof_len: u64,
    digest: Option<H256>,
    buf: &mut dyn bytes::BufMut,
) {
    let target_kind = match frame.target {
        Some(addr) => TxKind::Call(addr),
        None => TxKind::Create,
    };
    let claim = Bytes::copy_from_slice(frame.proof_claim());
    let encoder = Encoder::new(buf)
        .encode_field(&(frame.mode as u64))
        .encode_field(&(frame.flags as u64))
        .encode_field(&target_kind)
        .encode_field(&(frame.gas_limit, frame.state_gas_limit))
        .encode_field(&frame.value);
    match digest {
        Some(digest) => encoder.encode_field(&(claim, proof_len, digest)).finish(),
        None => encoder.encode_field(&(claim, proof_len)).finish(),
    }
}

/// A frame as the encoding of its transaction carries it (EIP-8141 §Aggregation):
/// as it is, unless its proof was stripped. A stripped proof frame keeps its
/// elided form, the one the signature hash gives it, so its `data` is the list
/// `[claim, proof_length]`.
struct EncodedFrame<'a> {
    frame: &'a Frame,
    stripped_proof_len: Option<u64>,
}

impl RLPEncode for EncodedFrame<'_> {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self.stripped_proof_len {
            Some(proof_len) => encode_elided_frame(self.frame, proof_len, None, buf),
            None => self.frame.encode(buf),
        }
    }
}

/// A frame as the canonical signature hash sees it (EIP-8141 §Signature Hash).
/// Every frame is encoded as it is, except a proof frame, whose `data` becomes the
/// list `[claim, len(proof)]`, extended with `keccak256(proof)` when the frame sets
/// `PROOF_COMMIT_FLAG`. A proof over the signature hash cannot commit to its own
/// bytes, but committing to their length fixes what the payer is charged for them.
///
/// A stripped proof frame already has that form, with the length of the proof
/// that left, so stripping a proof does not change the signature hash.
struct SigHashFrame<'a> {
    frame: &'a Frame,
    stripped_proof_len: Option<u64>,
}

impl RLPEncode for SigHashFrame<'_> {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let frame = self.frame;
        if !frame.is_proof() {
            frame.encode(buf);
            return;
        }
        match self.stripped_proof_len {
            // Only a proof without `PROOF_COMMIT_FLAG` is stripped, so there is no
            // digest to commit to.
            Some(proof_len) => encode_elided_frame(frame, proof_len, None, buf),
            None => {
                let proof = frame.proof_bytes();
                let digest = frame.commits_proof().then(|| keccak(proof));
                encode_elided_frame(frame, proof.len() as u64, digest, buf);
            }
        }
    }
}

/// EIP-8141 Frame Transaction
/// A transaction whose validity and gas payment are defined abstractly via frames.
/// No ECDSA signature — sender is explicit. Authentication happens via APPROVE opcode.
#[derive(Clone, Debug, PartialEq, Eq, RSerialize, RDeserialize, Archive)]
pub struct FrameTransaction {
    pub chain_id: u64,
    /// EIP-8250 keyed nonces, replacing EIP-8141's single `nonce`: up to sixteen
    /// strictly increasing keys sharing [`Self::nonce_seq`]. The empty set selects
    /// the sender's account nonce; any other set selects independent sequences held
    /// in the `NONCE_MANAGER` system contract, key `0` included.
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::U256Wrapper>)]
    pub nonce_keys: Vec<U256>,
    /// EIP-8250: the sequence every selected nonce key must currently hold.
    pub nonce_seq: u64,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub sender: Address,
    pub frames: Vec<Frame>,
    /// EIP-8141 §Aggregation: the proof frames whose proof was stripped, by frame
    /// index, each with the byte length of the proof that left. The `data` of such
    /// a frame holds its claim alone, and the transaction encodes it as the list
    /// `[claim, proof_length]`, the frame's elided form in the signature hash.
    /// The block's aggregate proof stands for the proofs that left, so only a
    /// transaction inside a block from IStar has an entry here.
    pub stripped_proofs: BTreeMap<usize, u64>,
    /// EIP-8141 `fees.max_fee`: one budget, in wei, for all of the transaction's
    /// execution, state and blob gas. The fee fields are bounded at 2**256, not
    /// 2**64: a frame transaction may legitimately name a fee no balance could
    /// pay, and a node still has to decode it to reject it for the balance rather
    /// than for the field width.
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub max_fee: U256,
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub max_priority_fee_per_gas: U256,
    #[rkyv(with=rkyv::with::Map<crate::rkyv_utils::H256Wrapper>)]
    pub blob_versioned_hashes: Vec<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub inner_hash: OnceCell<H256>,
    #[rkyv(with=rkyv::with::Skip)]
    pub cached_canonical: OnceCell<Vec<u8>>,
}

impl Default for FrameTransaction {
    /// Selects the empty nonce key set, the sender's account nonce (EIP-8250).
    fn default() -> Self {
        Self {
            chain_id: 0,
            nonce_keys: Vec::new(),
            nonce_seq: 0,
            sender: Address::zero(),
            frames: Vec::new(),
            stripped_proofs: BTreeMap::new(),
            max_fee: U256::zero(),
            max_priority_fee_per_gas: U256::zero(),
            blob_versioned_hashes: Vec::new(),
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
        }
    }
}

/// Intrinsic gas cost for frame transactions (EIP-8141)
pub const FRAME_TX_INTRINSIC_COST: u64 = 12000;
/// EIP-2780 `TX_VALUE_COST`: the intrinsic charge for a value-moving frame.
pub const TX_VALUE_COST: u64 = 6000;
/// Per-frame cost (EIP-8141): CALL context overhead (100) + G_log (375)
pub const FRAME_TX_PER_FRAME_COST: u64 = 475;
/// ENTRY_POINT address used as caller for DEFAULT/VERIFY frames per EIP-8141.
pub const FRAME_TX_ENTRY_POINT_U64: u64 = 0xaa;
/// Maximum number of frames allowed per EIP-8141 frame transaction.
pub const FRAME_TX_MAX_FRAMES: usize = 64;
/// EIP-8250 `MAX_NONCE_KEYS`: the most nonce keys a frame transaction may select.
pub const FRAME_TX_MAX_NONCE_KEYS: usize = 16;
/// EIP-8250 `MAX_NONCE_SEQ`: the bound of a nonce sequence, and the single-use
/// sequence of a keyed transaction.
pub const FRAME_TX_MAX_NONCE_SEQ: u64 = u64::MAX;
/// EIP-8250 `KEYED_NONCE_ACCESS_COST`: EIP-8038's `COLD_STORAGE_ACCESS` (2,100) plus
/// `STORAGE_WRITE` (10,000), the cold read and the write of one keyed-nonce slot. It
/// tracks the Amsterdam storage schedule in `ethrex_levm::gas_cost`, which a test pins.
pub const FRAME_TX_KEYED_NONCE_ACCESS_COST: u64 = 2_100 + 10_000;
/// EIP-8272 `MAX_RECENT_ROOT_REFERENCES`: the most `(source_id, slot, root)` tuples a
/// recent root verifier frame may carry.
pub const FRAME_TX_MAX_RECENT_ROOT_REFERENCES: usize = 16;
/// EIP-8272 `RECENT_ROOT_TUPLE_BYTES`: one packed tuple, `source_id(32) || slot(8) || root(32)`.
pub const FRAME_TX_RECENT_ROOT_TUPLE_BYTES: usize = 72;
/// EIP-7623 `STANDARD_TOKEN_COST`, and the EIP-7976 floor per token. Frame
/// transactions exist only from Hegota onward, which is after Amsterdam, so the
/// raised EIP-7976 floor always applies and neither needs a fork parameter.
const FRAME_TX_STANDARD_TOKEN_COST: u64 = 4;
const FRAME_TX_TOTAL_COST_FLOOR_PER_TOKEN: u64 = 16;
/// EIP-8141 `ATOMIC_BATCH_FLAG` (bit 2 of `flags`): the frame is in a batch with
/// the frame that follows it. Valid on DEFAULT and SENDER frames.
pub const ATOMIC_BATCH_FLAG: u8 = 0x04;
/// EIP-8141 `PROOF_COMMIT_FLAG` (bit 3 of `flags`, proof frames only): the
/// canonical signature hash commits to the frame's proof through its digest.
pub const PROOF_COMMIT_FLAG: u8 = 0x08;
/// EIP-8141 `PROOF_READ_FLAG` (bit 4 of `flags`, proof frames only): `VERIFY`
/// frames may read the frame's data with `FRAMEDATALOAD` and `FRAMEDATACOPY`.
pub const PROOF_READ_FLAG: u8 = 0x10;
/// Length of the claim a proof frame's data opens with:
/// `key (32 bytes) || msg (32 bytes)`.
pub const PROOF_CLAIM_LENGTH: usize = 64;
/// EIP-8141 `SECP256K1_VERIFIER`. The EIP has yet to assign the verifier
/// precompile addresses; these continue the contiguous precompile range, outside
/// the range EIP-7587 reserves for RIPs.
pub const FRAME_TX_SECP256K1_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "0000000000000000000000000000000000000012"
));
/// EIP-8141 `P256_VERIFIER` (see [`FRAME_TX_SECP256K1_VERIFIER`]).
pub const FRAME_TX_P256_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "0000000000000000000000000000000000000013"
));
/// EIP-8141 `LEANSPHINCS_VERIFIER` (see [`FRAME_TX_SECP256K1_VERIFIER`]).
pub const FRAME_TX_LEANSPHINCS_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "0000000000000000000000000000000000000014"
));
/// Gas the `SECP256K1_VERIFIER` precompile requires on every input.
pub const SECP256K1_VERIFIER_GAS: u64 = 3000;
/// Gas the `P256_VERIFIER` precompile requires on every input.
pub const P256_VERIFIER_GAS: u64 = 6900;
/// Gas the `LEANSPHINCS_VERIFIER` precompile requires on every input.
pub const LEANSPHINCS_VERIFIER_GAS: u64 = 13200;
/// Length in bytes of the proof the `LEANSPHINCS_VERIFIER` precompile accepts: a
/// leanSPHINCS signature.
pub const LEANSPHINCS_VERIFIER_PROOF_LENGTH: u64 = 7740;
/// EIP-8141 §Mempool `MAX_VERIFY_GAS`: the maximum gas
/// a public-mempool node should expend simulating the validation prefix,
/// including its proof frames. Their `limits.execution` count against this budget
/// (rule #6), so a frame tx whose proof frames alone exceed it can never
/// satisfy the prefix budget and must be rejected at admission.
pub const FRAME_TX_MAX_VERIFY_GAS: u64 = 100_000;
/// EIP-8141 `MAX_VERIFY_STATE_GAS`: the most state gas the frames of a validation
/// prefix may declare between them (structural rule 6). It bounds the state growth
/// a public-mempool transaction can buy while establishing its payer -- a deploy
/// frame, the sender-account creation an `APPROVE` may charge, and under EIP-8250
/// the keyed nonce slots it creates -- and measures no node validation work, which
/// `MAX_VERIFY_GAS` alone bounds.
pub const FRAME_TX_MAX_VERIFY_STATE_GAS: u64 = 500_000;
/// EIP-8141 APPROVE scope-restriction values (bits 0-1 of `Frame.flags`).
/// Used by VERIFY and PAY frames to declare which capabilities they grant.
pub const APPROVE_PAYMENT: u8 = 0x1;
pub const APPROVE_EXECUTION: u8 = 0x2;
pub const APPROVE_EXECUTION_AND_PAYMENT: u8 = 0x3;
/// Maximum number of pending frame txs using a non-canonical paymaster per
/// paymaster address. Per OQ1, all paymasters are currently non-canonical
/// (FRAME_CANONICAL_PAYMASTER_CODE_HASH is unresolved in the draft EIP), so
/// this de-facto limits sponsored frame txs to 1 per paymaster in the pool.
pub const FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER: u8 = 1;

/// Returns the ENTRY_POINT `Address` (0x…00aa) used as caller for
/// DEFAULT/VERIFY frames per EIP-8141.
pub fn frame_tx_entry_point() -> Address {
    Address::from_low_u64_be(FRAME_TX_ENTRY_POINT_U64)
}

/// EIP-8141 `EXPIRY_VERIFIER`: an ordinary contract that its keyless deployment
/// transaction creates at this address. The protocol installs nothing at activation;
/// until the contract is deployed an expiry verifier frame runs the default code.
pub const FRAME_TX_EXPIRY_VERIFIER: Address = ethereum_types::H160(hex_literal::hex!(
    "81413f0cF12e9b6a49B1D0439E081c577D57FfFf"
));
/// Required `data` length for an expiry verifier frame (8-byte BE deadline).
pub const FRAME_TX_EXPIRY_DATA_LENGTH: usize = 8;

/// Returns the EXPIRY_VERIFIER `Address` per EIP-8141.
pub fn frame_tx_expiry_verifier() -> Address {
    FRAME_TX_EXPIRY_VERIFIER
}

/// EIP-8250 `NONCE_MANAGER`, whose storage holds every sender's keyed nonce
/// sequences. An ordinary contract that its keyless deployment transaction creates at
/// this address; EIP-8250 requires it in state, deployed or in genesis, when the fork
/// activates.
pub const FRAME_TX_NONCE_MANAGER: Address = ethereum_types::H160(hex_literal::hex!(
    "8250968C12e01A19d6F667b9B2F3b3A4d0e51cB7"
));

/// Returns the `NONCE_MANAGER` `Address` per EIP-8250.
pub fn frame_tx_nonce_manager() -> Address {
    FRAME_TX_NONCE_MANAGER
}

/// EIP-8250 `nonce_slot`: the `NONCE_MANAGER` storage slot holding `sender`'s
/// sequence for `nonce_key`, `keccak256(left_pad_32(sender) || uint256_be(nonce_key))`.
pub fn keyed_nonce_slot(sender: Address, nonce_key: U256) -> H256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(sender.as_bytes());
    buf[32..].copy_from_slice(&nonce_key.to_big_endian());
    keccak(buf)
}

/// EIP-8272 `RECENT_ROOT_ADDRESS`: an ordinary contract that its keyless deployment
/// transaction creates at this address. Until it is deployed, a recent root verifier
/// frame runs the default code, which reverts.
pub const FRAME_TX_RECENT_ROOT: Address = ethereum_types::H160(hex_literal::hex!(
    "8272D9679689Ea2f307140CdF9002D27dC00Ffff"
));

/// Returns the `RECENT_ROOT_ADDRESS` `Address` per EIP-8272.
pub fn frame_tx_recent_root() -> Address {
    FRAME_TX_RECENT_ROOT
}

/// EIP-8272 `RECENT_ROOT_LENGTH`: each root source keeps one entry per slot for the
/// last `RECENT_ROOT_LENGTH` slots, at `slot mod RECENT_ROOT_LENGTH`.
pub const FRAME_TX_RECENT_ROOT_LENGTH: u64 = 8192;
/// EIP-8272 `RECENT_ROOT_USABLE_WINDOW`: a reference is usable while
/// `current_slot - slot <= RECENT_ROOT_USABLE_WINDOW`. One less than the ring length
/// because the current slot itself is never referenceable.
pub const FRAME_TX_RECENT_ROOT_USABLE_WINDOW: u64 = 8191;

/// EIP-8272 `RECENT_ROOT_ENTRY_DOMAIN`: `keccak256("RECENT_ROOT_ENTRY")`.
pub fn recent_root_entry_domain() -> H256 {
    keccak(b"RECENT_ROOT_ENTRY")
}

/// EIP-8272 `RECENT_ROOT_STORAGE_DOMAIN`: `keccak256("RECENT_ROOT_STORAGE")`.
pub fn recent_root_storage_domain() -> H256 {
    keccak(b"RECENT_ROOT_STORAGE")
}

/// One `(source_id, slot, root)` tuple of an EIP-8272 recent root verifier frame,
/// packed in the frame's data as `source_id(32) || uint64_be(slot) || root(32)`.
/// `root` is opaque to consensus; applications bind its meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RecentRootReference {
    pub source_id: H256,
    pub slot: u64,
    pub root: H256,
}

impl RecentRootReference {
    /// Parse one packed tuple. `None` unless `bytes` is exactly
    /// `RECENT_ROOT_TUPLE_BYTES` long.
    pub fn from_tuple_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != FRAME_TX_RECENT_ROOT_TUPLE_BYTES {
            return None;
        }
        let slot = u64::from_be_bytes(bytes.get(32..40)?.try_into().ok()?);
        Some(Self {
            source_id: H256::from_slice(bytes.get(..32)?),
            slot,
            root: H256::from_slice(bytes.get(40..)?),
        })
    }

    /// EIP-8272 `entry_hash`:
    /// `keccak256(RECENT_ROOT_ENTRY_DOMAIN || source_id || uint64_be(slot) || root)`.
    /// It commits to the full slot, not its ring index, so an entry overwritten by a
    /// newer slot sharing the index can never satisfy a reference to the older one.
    pub fn entry_hash(&self) -> H256 {
        let mut buf = Vec::with_capacity(32 + 32 + 8 + 32);
        buf.extend_from_slice(recent_root_entry_domain().as_bytes());
        buf.extend_from_slice(self.source_id.as_bytes());
        buf.extend_from_slice(&self.slot.to_be_bytes());
        buf.extend_from_slice(self.root.as_bytes());
        keccak(&buf)
    }

    /// EIP-8272 `storage_key`:
    /// `keccak256(RECENT_ROOT_STORAGE_DOMAIN || source_id || uint64_be(slot mod RECENT_ROOT_LENGTH))`.
    pub fn storage_key(&self) -> H256 {
        let mut buf = Vec::with_capacity(32 + 32 + 8);
        buf.extend_from_slice(recent_root_storage_domain().as_bytes());
        buf.extend_from_slice(self.source_id.as_bytes());
        buf.extend_from_slice(&(self.slot % FRAME_TX_RECENT_ROOT_LENGTH).to_be_bytes());
        keccak(&buf)
    }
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
    /// Canonical signature hash (EIP-8141): the proof of every proof frame is
    /// elided and replaced by its byte length and, for a frame with
    /// `PROOF_COMMIT_FLAG`, also by its keccak256 digest (see [`SigHashFrame`]).
    /// The claim of a proof frame and the data of every other frame are fully
    /// covered, and so are the flags.
    pub fn compute_sig_hash(&self) -> H256 {
        let mut buf = vec![TxType::Frame as u8];
        let elided_frames: Vec<SigHashFrame> = self
            .frames
            .iter()
            .enumerate()
            .map(|(index, frame)| SigHashFrame {
                frame,
                stripped_proof_len: self.stripped_proof_len(index),
            })
            .collect();
        Encoder::new(&mut buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce_keys)
            .encode_field(&self.nonce_seq)
            .encode_field(&self.sender)
            .encode_field(&elided_frames)
            .encode_field(&(self.max_fee, self.max_priority_fee_per_gas))
            .encode_field(&self.blob_versioned_hashes)
            .finish();
        keccak(&buf)
    }

    /// Transaction hash (EIP-8141): `keccak(FRAME_TX_TYPE || rlp([sig_hash, witness_hash]))`.
    /// `witness_hash` is the keccak256 of the digests of the proofs, in frame order.
    /// Replacing a proof changes the hash, even where the signature hash elides it.
    pub fn compute_tx_hash(&self) -> H256 {
        let proof_digests: Vec<u8> = self
            .frames
            .iter()
            .filter(|frame| frame.is_proof())
            .flat_map(|frame| keccak(frame.proof_bytes()).0)
            .collect();
        let witness_hash = keccak(&proof_digests);
        let mut buf = vec![TxType::Frame as u8];
        Encoder::new(&mut buf)
            .encode_field(&self.compute_sig_hash())
            .encode_field(&witness_hash)
            .finish();
        keccak(&buf)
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

    /// The byte length of the proof that proof frame `index` had before it was
    /// stripped (EIP-8141 §Aggregation), or `None` for a frame that carries its
    /// `data` whole.
    pub fn stripped_proof_len(&self, index: usize) -> Option<u64> {
        self.stripped_proofs.get(&index).copied()
    }

    /// Whether the proof of any proof frame was stripped. Such a transaction is
    /// valid only inside a block from IStar, whose aggregate proof covers the
    /// claims of its stripped frames.
    pub fn has_stripped_proofs(&self) -> bool {
        !self.stripped_proofs.is_empty()
    }

    /// The byte length of the `data` of frame `index` as EVM code observes it
    /// (`FRAMEPARAM`). A stripped proof frame keeps the length it had, that of its
    /// claim and of the proof that left. Zero for an index out of bounds.
    pub fn frame_data_len(&self, index: usize) -> u64 {
        let carried = self.frames.get(index).map_or(0, |f| f.data.len() as u64);
        carried.saturating_add(self.stripped_proof_len(index).unwrap_or(0))
    }

    /// Checks that the protocol may strip a proof of `proof_len` bytes from the
    /// proof frame `frame` of a transaction from `sender` (EIP-8141 §Aggregation):
    ///
    /// - the frame's verifier, its resolved target, is `LEANSPHINCS_VERIFIER`,
    ///   whose claims a block's aggregate proof covers;
    /// - `PROOF_READ_FLAG` is clear, since an aggregate does not supply the bytes
    ///   `VERIFY` code may read;
    /// - `PROOF_COMMIT_FLAG` is clear, since the aggregate does not show that the
    ///   proof hashes to a committed digest;
    /// - the proof is one leanSPHINCS signature long.
    fn check_proof_can_be_stripped(
        frame: &Frame,
        sender: Address,
        proof_len: u64,
    ) -> Result<(), &'static str> {
        if !frame.is_proof() {
            return Err("only a proof frame has a proof to strip");
        }
        if frame.target.unwrap_or(sender) != FRAME_TX_LEANSPHINCS_VERIFIER {
            return Err("only a proof for LEANSPHINCS_VERIFIER can be stripped");
        }
        if frame.proof_is_readable() {
            return Err("a proof with PROOF_READ_FLAG cannot be stripped");
        }
        if frame.commits_proof() {
            return Err("a proof with PROOF_COMMIT_FLAG cannot be stripped");
        }
        if proof_len != LEANSPHINCS_VERIFIER_PROOF_LENGTH {
            return Err("only a proof of 7740 bytes can be stripped");
        }
        Ok(())
    }

    /// Validates the stripped proof frames (EIP-8141 §Aggregation): each holds its
    /// claim alone, and only a proof the protocol may strip left its frame (see
    /// [`Self::check_proof_can_be_stripped`]). Whether a stripped frame may appear
    /// at all, which is only in a block from IStar, is for the caller to decide.
    pub fn validate_stripped_proofs(&self) -> Result<(), String> {
        for (index, proof_len) in &self.stripped_proofs {
            let Some(frame) = self.frames.get(*index) else {
                return Err(format!(
                    "Frame {index}: no such frame to strip a proof from"
                ));
            };
            Self::check_proof_can_be_stripped(frame, self.sender, *proof_len)
                .map_err(|reason| format!("Frame {index}: {reason}"))?;
            if frame.data.len() != PROOF_CLAIM_LENGTH {
                return Err(format!(
                    "Frame {index}: a stripped proof frame holds its {PROOF_CLAIM_LENGTH}-byte claim alone, got {} bytes",
                    frame.data.len()
                ));
            }
        }
        Ok(())
    }

    /// The claim of the proof frame `frame` as its verifier checks it:
    /// `(key, msg)`, with the canonical signature hash in place of a zero `msg`.
    fn resolved_claim(frame: &Frame, sig_hash: H256) -> (H256, H256) {
        let msg = frame.proof_msg();
        (
            frame.proof_key(),
            if msg.is_zero() { sig_hash } else { msg },
        )
    }

    /// The claims of the stripped proof frames, resolved (see
    /// [`Self::resolved_claim`]), in frame order. These are the claims a block's
    /// aggregate proof has to cover for this transaction.
    pub fn stripped_claims(&self) -> Vec<(H256, H256)> {
        if !self.has_stripped_proofs() {
            return Vec::new();
        }
        let sig_hash = self.compute_sig_hash();
        self.stripped_proofs
            .keys()
            .filter_map(|index| self.frames.get(*index))
            .map(|frame| Self::resolved_claim(frame, sig_hash))
            .collect()
    }

    /// Strips every proof the protocol may strip (see
    /// [`Self::check_proof_can_be_stripped`]): the frame keeps its claim and the
    /// length of its proof, and the proof leaves the transaction. Returns the
    /// resolved claim and the proof of each frame this call stripped, in frame
    /// order, for the aggregate proof that will stand for them.
    ///
    /// The signature hash, and with it the payer's charge, stay those of the
    /// transaction before the call. The transaction hash does not: it covers the
    /// encoding, which no longer holds the proofs.
    pub fn strip_proofs(&mut self) -> Vec<((H256, H256), Bytes)> {
        let sig_hash = self.compute_sig_hash();
        let sender = self.sender;
        let mut stripped = Vec::new();
        for (index, frame) in self.frames.iter_mut().enumerate() {
            let proof_len = frame.proof_bytes().len() as u64;
            if self.stripped_proofs.contains_key(&index)
                || Self::check_proof_can_be_stripped(frame, sender, proof_len).is_err()
            {
                continue;
            }
            stripped.push((
                Self::resolved_claim(frame, sig_hash),
                frame.data.slice(PROOF_CLAIM_LENGTH..),
            ));
            frame.data.truncate(PROOF_CLAIM_LENGTH);
            self.stripped_proofs.insert(index, proof_len);
        }
        if !stripped.is_empty() {
            // The encoding changed, and the transaction hash with it.
            self.inner_hash = OnceCell::new();
            self.cached_canonical = OnceCell::new();
        }
        stripped
    }

    /// Iterate the data priced by its content: each frame's `data`, except that a
    /// proof frame contributes only its claim. Its proof is priced by length alone
    /// (see [`Self::elided_proof_len`]). The RLP framing and the remaining scalar
    /// fields are not included.
    fn data_fields(&self) -> impl Iterator<Item = &[u8]> {
        self.frames.iter().map(|f| {
            if f.is_proof() {
                f.proof_claim()
            } else {
                f.data.as_ref()
            }
        })
    }

    /// Total length of the proofs of the proof frames. EIP-8141's canonical
    /// signature hash commits only to their length, so the intrinsic cost prices
    /// them as if all non-zero: the payer's charge then depends only on what the
    /// signature hash covers.
    ///
    /// A stripped proof counts with the length it had: the frame keeps it, so the
    /// charge is the same with the proof in the transaction or out of it.
    fn elided_proof_len(&self) -> u64 {
        self.frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.is_proof())
            .fold(0u64, |acc, (index, f)| {
                acc.saturating_add(
                    self.stripped_proof_len(index)
                        .unwrap_or(f.proof_bytes().len() as u64),
                )
            })
    }

    /// EIP-7623 calldata cost over the frame data and EIP-8250's nonce calldata:
    /// 4 gas per zero byte, 16 per non-zero byte, and 16 per byte of a proof
    /// whatever its value.
    pub fn data_cost(&self) -> u64 {
        let nonce_calldata = self.nonce_calldata();
        self.data_fields()
            .chain(std::iter::once(nonce_calldata.as_slice()))
            .flatten()
            .fold(0u64, |acc, byte| {
                acc.saturating_add(if *byte == 0 { 4 } else { 16 })
            })
            .saturating_add(self.elided_proof_len().saturating_mul(16))
    }

    /// EIP-7623 token count over the frame data and EIP-8250's nonce
    /// calldata, used for the calldata floor. Frame transactions exist only from
    /// Hegota onward, which is after Amsterdam, so EIP-7976's unweighted count
    /// (every byte costs `STANDARD_TOKEN_COST`) always applies.
    pub fn calldata_tokens(&self) -> u64 {
        self.data_fields()
            .fold(0u64, |acc, field| acc.saturating_add(field.len() as u64))
            .saturating_add(self.elided_proof_len())
            .saturating_add(self.nonce_calldata().len() as u64)
            .saturating_mul(FRAME_TX_STANDARD_TOKEN_COST)
    }

    /// EIP-8250 `nonce_calldata`: `rlp(nonce_keys) || rlp(nonce_seq)`, the bytes the
    /// keyed nonce fields add to the payload. They are priced exactly as frame
    /// data, so they enter both [`Self::data_cost`] and
    /// [`Self::calldata_tokens`]. A single-use key set (keyed, at `MAX_NONCE_SEQ`)
    /// is exempt from pricing its `nonce_seq`, so the single-use form never costs
    /// more than first use at sequence zero; the field is still encoded and signed.
    pub fn nonce_calldata(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.nonce_keys.encode(&mut buf);
        if !self.is_single_use() {
            self.nonce_seq.encode(&mut buf);
        }
        buf
    }

    /// EIP-8250 `nonce_keys_hash`: `keccak256(uint256_be(len) || uint256_be(k) for k)`.
    /// Valid keys are strictly increasing, so each key set has one digest.
    pub fn nonce_keys_hash(&self) -> H256 {
        let mut buf = Vec::with_capacity(32 * (self.nonce_keys.len() + 1));
        buf.extend_from_slice(&U256::from(self.nonce_keys.len()).to_big_endian());
        for key in &self.nonce_keys {
            buf.extend_from_slice(&key.to_big_endian());
        }
        keccak(&buf)
    }

    /// Whether the transaction selects keyed nonces (EIP-8250) rather than the
    /// sender's account nonce, which the empty key set selects. Key `0` is an
    /// ordinary key.
    pub fn is_keyed(&self) -> bool {
        !self.nonce_keys.is_empty()
    }

    /// EIP-8250's single-use form: a keyed transaction at `MAX_NONCE_SEQ`, valid only
    /// while every selected key is unused, and exhausting each of them.
    pub fn is_single_use(&self) -> bool {
        self.is_keyed() && self.nonce_seq == FRAME_TX_MAX_NONCE_SEQ
    }

    /// EIP-8272: the index of the recent root verifier frame when it sits where the
    /// public mempool requires it -- first, or second behind an expiry verifier
    /// frame. A matching frame anywhere else is not the protocol verifier and fails
    /// the structural rules ([`FrameValidationError::RecentRootFrameMisplaced`]).
    pub fn recent_root_verifier_index(&self) -> Option<usize> {
        // Proof frames lead the frame list; the position is counted after them.
        let proofs = self.proof_frame_count();
        match self.frames.get(proofs..)? {
            [first, ..] if first.is_recent_root_verifier() => Some(proofs),
            [first, second, ..]
                if first.is_expiry_verifier() && second.is_recent_root_verifier() =>
            {
                Some(proofs.saturating_add(1))
            }
            _ => None,
        }
    }

    /// The `(source_id, slot, root)` tuples the recent root verifier frame declares,
    /// empty when the transaction carries none in the mempool position.
    pub fn recent_root_tuples(&self) -> Vec<RecentRootReference> {
        self.recent_root_verifier_index()
            .and_then(|index| self.frames.get(index))
            .map(Frame::recent_root_tuples)
            .unwrap_or_default()
    }

    /// The EIP-7623 calldata floor: the least the frame data may cost, whatever
    /// execution actually consumes.
    pub fn calldata_floor_gas(&self) -> u64 {
        self.calldata_tokens()
            .saturating_mul(FRAME_TX_TOTAL_COST_FLOOR_PER_TOKEN)
    }

    /// The mandatory costs, always charged in full: the intrinsic cost, the
    /// per-frame cost, value transfers, and EIP-8250's keyed-nonce access. They are the terms EIP-8141's `frame_tx_intrinsic_gas` and
    /// `calldata_floor_gas` share, so each is charged once on either side.
    pub fn mandatory_gas(&self) -> u64 {
        FRAME_TX_INTRINSIC_COST
            .saturating_add((self.frames.len() as u64).saturating_mul(FRAME_TX_PER_FRAME_COST))
            .saturating_add(self.value_transfer_gas())
            .saturating_add(self.keyed_nonce_access_cost())
    }

    /// EIP-8250 `keyed_nonce_access_cost`: `KEYED_NONCE_ACCESS_COST` for every key,
    /// so nothing for the empty set. EIP-8250 adds it to both
    /// `frame_tx_intrinsic_gas` and `calldata_floor_gas`, so the cold read and write
    /// of each slot is paid even when the calldata floor binds.
    pub fn keyed_nonce_access_cost(&self) -> u64 {
        (self.nonce_keys.len() as u64).saturating_mul(FRAME_TX_KEYED_NONCE_ACCESS_COST)
    }

    /// EIP-2780's `TX_VALUE_COST` per frame that moves value to an explicit target
    /// other than `tx.sender`.
    ///
    /// A frame with no explicit target resolves to the sender, and a frame paying the
    /// sender moves nothing between accounts, so neither is a transfer to charge for.
    pub fn value_transfer_gas(&self) -> u64 {
        self.frames.iter().fold(0u64, |acc, frame| {
            let moves_value =
                !frame.value.is_zero() && frame.target.is_some_and(|target| target != self.sender);
            if moves_value {
                acc.saturating_add(TX_VALUE_COST)
            } else {
                acc
            }
        })
    }

    /// EIP-8141 `standard_gas_limit`: mandatory costs + data cost + the frames'
    /// total gas budget across **both** dimensions.
    ///
    /// `total_frame_gas` sums `limits.execution + limits.state` per frame. The two
    /// dimensions are separate budgets during execution, but the transaction
    /// reserves and is charged over their sum -- so a frame's state budget counts
    /// here even though its execution budget can never be spent on it.
    pub fn standard_gas_limit(&self) -> u64 {
        self.mandatory_gas()
            .saturating_add(self.data_cost())
            .saturating_add(self.total_frame_gas())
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

    /// EIP-8141 `calldata_floor_gas`: the mandatory costs plus the EIP-7623
    /// floor over every byte this transaction carries. The mandatory costs are
    /// always charged, so they sit on both sides of the `max_gas` comparison.
    pub fn calldata_floor_total(&self) -> u64 {
        self.mandatory_gas()
            .saturating_add(self.calldata_floor_gas())
    }

    /// EIP-8141 `max_gas = max(standard_gas_limit, calldata_floor_gas)`: the gas
    /// reserved from the block pool before execution and the quantity `max_cost`
    /// is charged over. A transaction whose data floor exceeds what it declared
    /// for execution reserves the floor rather than being rejected.
    pub fn max_gas(&self) -> u64 {
        // Both sides of the comparison span both dimensions: the floor prices
        // calldata in the execution dimension only, so the frames' state budget is
        // added to it. Comparing a floor without the state budget against a standard
        // limit that includes it would escrow less than a floor-bound transaction
        // goes on to spend.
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

    /// Validate static constraints per EIP-8141 spec.
    /// Returns an error string if the transaction is invalid.
    pub fn validate_static_constraints(&self) -> Result<(), String> {
        // EIP-8250: the account nonce cannot be used at `MAX_NONCE_SEQ`, which only
        // a keyed set may select, as its single-use form.
        if !self.is_keyed() && self.nonce_seq == FRAME_TX_MAX_NONCE_SEQ {
            return Err("nonce_seq must be below MAX_NONCE_SEQ (2**64 - 1)".to_string());
        }
        // EIP-8250: at most sixteen strictly increasing keys.
        if self.nonce_keys.len() > FRAME_TX_MAX_NONCE_KEYS {
            return Err(format!(
                "nonce_keys count must be at most {FRAME_TX_MAX_NONCE_KEYS}"
            ));
        }
        if self.nonce_keys.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("nonce_keys must be strictly increasing".to_string());
        }
        if self.frames.is_empty() || self.frames.len() > FRAME_TX_MAX_FRAMES {
            return Err(format!(
                "Frame count must be between 1 and {FRAME_TX_MAX_FRAMES}"
            ));
        }
        // EIP-8141 §Aggregation: a proof left its frame only if the protocol may
        // strip it.
        self.validate_stripped_proofs()?;
        // Per EIP-8141, every versioned hash must carry the EIP-4844 KZG version
        // byte. Blob gas is paid from the `max_fee` budget, so there is no blob fee
        // field to constrain.
        for (i, hash) in self.blob_versioned_hashes.iter().enumerate() {
            if hash.0.first() != Some(&VERSIONED_HASH_VERSION_KZG) {
                return Err(format!("Blob versioned hash {i}: wrong version byte"));
            }
        }
        // Tracked as u128 so the running addition itself cannot overflow; the
        // bound below rejects tx-level totals that don't fit in signed i64.
        let mut total_frame_gas: u128 = 0;
        let mut expiry_frame_count: usize = 0;
        let mut seen_assert = false;
        for (i, frame) in self.frames.iter().enumerate() {
            // Reject reserved execution modes (5-255). EIP-7906 adds ASSERT (3) to
            // the modes EIP-8141 accepts.
            if FrameMode::from_u8(frame.mode).is_none() {
                return Err(format!("Frame {i}: reserved execution mode {}", frame.mode));
            }
            // EIP-7906: ASSERT frames form a contiguous trailing suffix, so the diff
            // they observe is the transaction's final outcome.
            if frame.mode == FrameMode::Assert as u8 {
                seen_assert = true;
            } else if seen_assert {
                return Err(format!(
                    "Frame {i}: only ASSERT frames may follow an ASSERT frame"
                ));
            }
            // A flag is valid only under its mode: a proof frame may set the two
            // proof flags, every other frame the approval scope and the atomic
            // batch flag. Bits 5-7 are reserved.
            let valid_flags = if frame.is_proof() {
                PROOF_COMMIT_FLAG | PROOF_READ_FLAG
            } else {
                APPROVE_EXECUTION_AND_PAYMENT | ATOMIC_BATCH_FLAG
            };
            if frame.flags & !valid_flags != 0 {
                return Err(format!(
                    "Frame {i}: reserved flag bits must be zero (flags={:#04x})",
                    frame.flags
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
                if frame.data.len() < PROOF_CLAIM_LENGTH {
                    return Err(format!(
                        "Frame {i}: proof frame data must hold a {PROOF_CLAIM_LENGTH}-byte claim, got {} bytes",
                        frame.data.len()
                    ));
                }
                if frame.proof_key().is_zero() {
                    return Err(format!("Frame {i}: proof frame key must not be zero"));
                }
                // A proof over the canonical signature hash cannot commit to itself.
                if frame.commits_proof() && frame.proof_msg().is_zero() {
                    return Err(format!(
                        "Frame {i}: PROOF_COMMIT_FLAG requires an explicit msg"
                    ));
                }
            }
            // Expiry verifier frames (EIP-8141): VERIFY
            // frames targeting EXPIRY_VERIFIER must have flags == 0, value == 0
            // (already enforced by the non-SENDER value rule below), and exactly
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
                if frame.data.len() != FRAME_TX_EXPIRY_DATA_LENGTH {
                    return Err(format!(
                        "Frame {i}: expiry verifier frame data must be {FRAME_TX_EXPIRY_DATA_LENGTH} bytes"
                    ));
                }
                // The expiry verifier creates no state, so its frame must declare
                // no state-gas budget.
                if frame.state_gas_limit != 0 {
                    return Err(format!(
                        "Frame {i}: expiry verifier frame must have state_gas_limit == 0 (got {})",
                        frame.state_gas_limit
                    ));
                }
            }
            // Per EIP-8141, only SENDER frames may carry a
            // non-zero value. DEFAULT and VERIFY frames with a non-zero
            // value are statically invalid.
            if frame.mode != FrameMode::Sender as u8 && !frame.value.is_zero() {
                return Err(format!(
                    "Frame {i}: non-zero value only allowed in SENDER mode (mode={}, value={})",
                    frame.mode, frame.value
                ));
            }
            // Intentional stricter-than-spec bound. EIP-8141 allows
            // gas_limit and cumulative frame gas up to 2**64-1; ethrex caps both
            // at i64::MAX (2**63-1) so the state-gas dimension (tracked as i64) can
            // never overflow downstream. This is documented as a known divergence
            // in docs/eip-8141.md. It is effectively unreachable: any gas_limit
            // >= 2**63 dwarfs every real block gas limit and is rejected by the
            // gas-limit-vs-block-limit check regardless.
            if frame.gas_limit > i64::MAX as u64 {
                return Err(format!(
                    "Frame {i}: gas_limit {} exceeds 2**63-1",
                    frame.gas_limit
                ));
            }
            if frame.state_gas_limit > i64::MAX as u64 {
                return Err(format!(
                    "Frame {i}: state_gas_limit {} exceeds 2**63-1",
                    frame.state_gas_limit
                ));
            }
            // The cumulative bound sums *both* dimensions. A state budget drives the
            // same overflow an execution budget does, and either alone can fit in 64
            // bits while their sum does not, so accumulating only execution gas lets a
            // statically invalid transaction through to execution -- where it surfaces
            // as a block gas-allowance failure instead of a format one.
            total_frame_gas = total_frame_gas
                .checked_add(frame.gas_limit as u128)
                .and_then(|t| t.checked_add(frame.state_gas_limit as u128))
                .ok_or_else(|| format!("Frame {i}: cumulative frame gas overflow"))?;
            if total_frame_gas > i64::MAX as u128 {
                return Err(format!(
                    "Frame {i}: cumulative frame gas {total_frame_gas} exceeds 2**63-1"
                ));
            }
            // Per EIP-8141, approval of execution is only allowed when the
            // frame's target is empty or `tx.sender`.
            if frame.flags & APPROVE_EXECUTION != 0
                && frame.target.is_some_and(|target| target != self.sender)
            {
                return Err(format!(
                    "Frame {i}: APPROVE_EXECUTION requires an empty target or tx.sender"
                ));
            }
            // Per EIP-8141, the atomic batch flag (bit 2 of flags) is only valid
            // on a non-VERIFY frame, requires a subsequent frame to batch with,
            // and that frame must be non-VERIFY too: batches never contain
            // VERIFY frames.
            // EIP-7906 extends this to ASSERT frames: the flag is not valid on one,
            // nor on the frame before one, so no batch contains an assertion and
            // unrolling a failed batch can never skip it.
            if frame.is_atomic_batch() {
                if frame.mode == FrameMode::Verify as u8 {
                    return Err(format!("Frame {i}: atomic batch flag on a VERIFY frame"));
                }
                if frame.mode == FrameMode::Assert as u8 {
                    return Err(format!("Frame {i}: atomic batch flag on an ASSERT frame"));
                }
                match self.frames.get(i.saturating_add(1)) {
                    None => return Err(format!("Frame {i}: atomic batch flag on last frame")),
                    Some(next) if next.mode == FrameMode::Verify as u8 => {
                        return Err(format!(
                            "Frame {i}: atomic batch flag followed by a VERIFY frame"
                        ));
                    }
                    Some(next) if next.mode == FrameMode::Assert as u8 => {
                        return Err(format!(
                            "Frame {i}: atomic batch flag followed by an ASSERT frame"
                        ));
                    }
                    Some(_) => {}
                }
            }

            // Per EIP-8141, approval scope is disallowed on every frame of an
            // atomic batch, including its terminating frame -- a frame belongs to a
            // batch when it or its predecessor carries the flag. This keeps the
            // approval context constant across a batch, so unrolling one can never
            // withdraw an execution approval later SENDER frames rely on, nor make
            // whether the transaction sets a payer depend on a batch outcome.
            // Approval can be placed in a frame preceding the batch instead.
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
        }
        Ok(())
    }

    /// Identify and return the validation prefix of this frame transaction.
    ///
    /// The validation prefix is the minimal leading subsequence of frames (ignoring
    /// proof frames and expiry-verifier frames) that establishes who pays for the
    /// transaction. Proof frames precede every recognized shape and always belong
    /// to the prefix; they are not listed in `frame_indices`.
    /// Four shapes are recognized (per EIP-8141 §Mempool):
    ///
    /// - `SelfVerify`: one VERIFY frame targeting `tx.sender` with scope `APPROVE_EXECUTION_AND_PAYMENT`.
    /// - `DeploySelfVerify`: one DEFAULT frame (deploy) then one VERIFY frame as above.
    /// - `OnlyVerifyPay`: one VERIFY frame (only_verify, scope `APPROVE_EXECUTION`) +
    ///   one VERIFY frame (pay, scope `APPROVE_PAYMENT`).
    /// - `DeployOnlyVerifyPay`: DEFAULT deploy frame + OnlyVerifyPay pair.
    ///
    /// Expiry-verifier frames (see `Frame::is_expiry_verifier`) are transparent; they
    /// are skipped during shape matching but their indices are NOT included in
    /// `frame_indices` (which holds only the semantically meaningful prefix frames).
    pub fn validation_prefix(&self) -> Result<ValidationPrefix, FrameValidationError> {
        // EIP-8272: a leading recent root verifier frame is a protocol frame like the
        // expiry verifier and is skipped by shape matching. Only the leading position
        // is skipped; a matching frame elsewhere stays in the sequence and fails the
        // shape or the structural rules.
        let recent_root_index = self.recent_root_verifier_index();
        // Collect the frame indices left after the protocol verifier frames, in order.
        let non_expiry: Vec<usize> = self
            .frames
            .iter()
            .enumerate()
            .filter(|(idx, f)| {
                !f.is_proof() && !f.is_expiry_verifier() && Some(*idx) != recent_root_index
            })
            .map(|(i, _)| i)
            .collect();

        // Helper to get a frame by its position in non_expiry.
        let frame = |pos: usize| -> Option<&Frame> {
            non_expiry.get(pos).and_then(|&idx| self.frames.get(idx))
        };

        let is_default = |pos: usize| -> bool {
            frame(pos).is_some_and(|f| f.execution_mode() == FrameMode::Default)
        };
        let is_verify = |pos: usize| -> bool {
            frame(pos).is_some_and(|f| f.execution_mode() == FrameMode::Verify)
        };
        let scope_of = |pos: usize| -> u8 { frame(pos).map_or(0, |f| f.scope_restriction()) };

        if non_expiry.is_empty() {
            return Err(FrameValidationError::UnrecognizedPrefix);
        }

        // Attempt to match each of the four shapes.
        //
        // Shape: DeployOnlyVerifyPay — DEFAULT + VERIFY(exec) + VERIFY(pay)
        if is_default(0)
            && is_verify(1)
            && scope_of(1) == APPROVE_EXECUTION
            && is_verify(2)
            && scope_of(2) == APPROVE_PAYMENT
        {
            return Ok(ValidationPrefix {
                shape: PrefixShape::DeployOnlyVerifyPay,
                frame_indices: vec![non_expiry[0], non_expiry[1], non_expiry[2]],
                deploy_index: Some(non_expiry[0]),
                pay_index: Some(non_expiry[2]),
                recent_root_index,
            });
        }

        // Shape: DeploySelfVerify — DEFAULT + VERIFY(exec+pay)
        if is_default(0) && is_verify(1) && scope_of(1) == APPROVE_EXECUTION_AND_PAYMENT {
            return Ok(ValidationPrefix {
                shape: PrefixShape::DeploySelfVerify,
                frame_indices: vec![non_expiry[0], non_expiry[1]],
                deploy_index: Some(non_expiry[0]),
                pay_index: Some(non_expiry[1]),
                recent_root_index,
            });
        }

        // Shape: OnlyVerifyPay — VERIFY(exec) + VERIFY(pay)
        if is_verify(0)
            && scope_of(0) == APPROVE_EXECUTION
            && is_verify(1)
            && scope_of(1) == APPROVE_PAYMENT
        {
            return Ok(ValidationPrefix {
                shape: PrefixShape::OnlyVerifyPay,
                frame_indices: vec![non_expiry[0], non_expiry[1]],
                deploy_index: None,
                pay_index: Some(non_expiry[1]),
                recent_root_index,
            });
        }

        // Shape: SelfVerify — VERIFY(exec+pay)
        if is_verify(0) && scope_of(0) == APPROVE_EXECUTION_AND_PAYMENT {
            return Ok(ValidationPrefix {
                shape: PrefixShape::SelfVerify,
                frame_indices: vec![non_expiry[0]],
                deploy_index: None,
                pay_index: Some(non_expiry[0]),
                recent_root_index,
            });
        }

        Err(FrameValidationError::UnrecognizedPrefix)
    }

    /// Validate structural rules for the identified validation prefix.
    ///
    /// Checks:
    /// - Deploy frame (if any) is at index 0 and uses DEFAULT execution mode.
    /// - At most one deploy frame exists in the prefix.
    /// - self_verify / only_verify / pay frames use VERIFY execution mode.
    /// - Resolved target of each self_verify / only_verify frame matches
    ///   `tx.sender` (target == None means sender). The pay frame of the
    ///   OnlyVerifyPay / DeployOnlyVerifyPay shapes has no target restriction
    ///   (EIP-8141 structural rule 4): it may target a non-sender sponsor.
    /// - Scope restriction matches the frame's role:
    ///   self_verify → `APPROVE_EXECUTION_AND_PAYMENT`, only_verify → `APPROVE_EXECUTION`,
    ///   pay → `APPROVE_PAYMENT`.
    /// - No frame in the prefix has the atomic-batch flag set.
    /// - An expiry verifier frame, if present, is the first frame after the proof frames.
    /// - No VERIFY frame follows the validation prefix.
    /// - Total gas budget: Σ(prefix frame gas_limits), proof frames included, ≤ `max_verify_gas`.
    ///
    /// `max_verify_gas` is the node's `MAX_VERIFY_GAS` budget; the spec value is
    /// [`FRAME_TX_MAX_VERIFY_GAS`], but it is mempool policy and therefore
    /// operator-tunable.
    pub fn validate_prefix_structure(
        &self,
        prefix: &ValidationPrefix,
        max_verify_gas: u64,
    ) -> Result<(), FrameValidationError> {
        let mut deploy_count = 0usize;

        for &idx in &prefix.frame_indices {
            let frame = &self.frames[idx];

            if frame.is_atomic_batch() {
                return Err(FrameValidationError::AtomicBatchInPrefix { frame_index: idx });
            }

            match prefix.deploy_index {
                Some(deploy_idx) if deploy_idx == idx => {
                    // This is the deploy frame.
                    deploy_count += 1;
                    if deploy_count > 1 {
                        return Err(FrameValidationError::MultipleDeploys { frame_index: idx });
                    }
                    // The deploy must be first among prefix frames. `validation_prefix`
                    // structurally guarantees this, but the raw frame index can be
                    // non-zero when expiry-verifier frames precede the deploy — check
                    // against the first element of `frame_indices`, not the raw index.
                    if prefix.frame_indices.first() != Some(&idx) {
                        return Err(FrameValidationError::DeployNotFirst { frame_index: idx });
                    }
                    if frame.execution_mode() != FrameMode::Default {
                        return Err(FrameValidationError::DeployNotDefaultMode {
                            frame_index: idx,
                        });
                    }
                }
                _ => {
                    // VERIFY frame (self_verify, only_verify, or pay).
                    if frame.execution_mode() != FrameMode::Verify {
                        return Err(FrameValidationError::VerifyFrameNotVerifyMode {
                            frame_index: idx,
                        });
                    }

                    // EIP-8141 structural rule 3 restricts the target to
                    // tx.sender (None means sender) only for self_verify /
                    // only_verify frames. Rule 4 places no target requirement
                    // on the pay frame: it may target a non-sender sponsor,
                    // which approves payment via APPROVE(APPROVE_PAYMENT)
                    // when the frame executes.
                    // The shape guard is load-bearing: every shape populates
                    // `pay_index`, and for SelfVerify / DeploySelfVerify it points
                    // at the self_verify frame, which carries
                    // APPROVE_EXECUTION_AND_PAYMENT and does require the sender as
                    // its target. Matching on `pay_index` alone would exempt it.
                    let is_pay_frame = matches!(
                        prefix.shape,
                        PrefixShape::OnlyVerifyPay | PrefixShape::DeployOnlyVerifyPay
                    ) && prefix.pay_index == Some(idx);
                    let target_ok = match frame.target {
                        None => true,
                        Some(addr) => addr == self.sender || is_pay_frame,
                    };
                    if !target_ok {
                        return Err(FrameValidationError::VerifyTargetNotSender {
                            frame_index: idx,
                        });
                    }

                    // Scope restriction must match role.
                    let expected_scope = match prefix.shape {
                        PrefixShape::SelfVerify | PrefixShape::DeploySelfVerify => {
                            APPROVE_EXECUTION_AND_PAYMENT
                        }
                        PrefixShape::OnlyVerifyPay | PrefixShape::DeployOnlyVerifyPay => {
                            // The only_verify frame comes before the pay frame.
                            if prefix.pay_index == Some(idx) {
                                APPROVE_PAYMENT
                            } else {
                                APPROVE_EXECUTION
                            }
                        }
                    };
                    if frame.scope_restriction() != expected_scope {
                        return Err(FrameValidationError::WrongScopeRestriction {
                            frame_index: idx,
                            expected: expected_scope,
                            actual: frame.scope_restriction(),
                        });
                    }
                }
            }
        }

        // EIP-8141 §Expiry Verifier Frame: an expiry verifier frame may appear
        // only as the first frame after the proof frames. Expiry frames are otherwise
        // transparent to prefix matching, so a misplaced one would silently pin
        // the transaction's validity to a deadline outside the recognized shapes.
        if let Some((frame_index, _)) = self
            .frames
            .iter()
            .enumerate()
            .skip(self.proof_frame_count().saturating_add(1))
            .find(|(_, frame)| frame.is_expiry_verifier())
        {
            return Err(FrameValidationError::ExpiryFrameNotFirst { frame_index });
        }

        // EIP-8272 §Public mempool handling: at most one recent root verifier frame,
        // immediately after the optional expiry frame and before every other frame.
        // A frame matching its shape anywhere else is rejected rather than run as an
        // ordinary frame.
        if let Some((frame_index, _)) = self.frames.iter().enumerate().find(|(idx, frame)| {
            frame.is_recent_root_verifier() && Some(*idx) != prefix.recent_root_index
        }) {
            return Err(FrameValidationError::RecentRootFrameMisplaced { frame_index });
        }

        // EIP-8141 §Structural Rules rule 8: no VERIFY frame may follow the
        // validation prefix. A reverting VERIFY frame invalidates the whole
        // transaction wherever it sits, so one placed after the prefix would make
        // validity depend on state that prefix simulation never inspects — the
        // unbounded-invalidation case the public mempool rules exist to prevent.
        if let Some(&prefix_end) = prefix.frame_indices.last()
            && let Some((frame_index, _)) = self
                .frames
                .iter()
                .enumerate()
                .skip(prefix_end.saturating_add(1))
                .find(|(_, frame)| frame.execution_mode() == FrameMode::Verify)
        {
            return Err(FrameValidationError::VerifyFrameAfterPrefix { frame_index });
        }

        // Gas budget: prefix frame gas limits, proof frames included, ≤ MAX_VERIFY_GAS.
        // EIP-8272 counts the recent root verifier frame's `limits.execution` too.
        let prefix_gas: u64 = prefix
            .frame_indices
            .iter()
            .chain(prefix.recent_root_index.iter())
            .map(|&i| self.frames[i].gas_limit)
            .fold(0u64, |acc, g| acc.saturating_add(g));
        let total_verify_gas = prefix_gas.saturating_add(self.proof_frames_gas());
        if total_verify_gas > max_verify_gas {
            return Err(FrameValidationError::VerifyGasBudgetExceeded {
                actual: total_verify_gas,
                limit: max_verify_gas,
            });
        }

        // State budget (rule 6): Σ(prefix frame `limits.state`) ≤ MAX_VERIFY_STATE_GAS.
        // The whole prefix counts, deploy frame included: the cap bounds the state a
        // public-mempool transaction may create while establishing its payer. The
        // recent root verifier frame declares no state budget by definition.
        let prefix_state_gas: u64 = prefix
            .frame_indices
            .iter()
            .map(|&i| self.frames[i].state_gas_limit)
            .fold(0u64, |acc, g| acc.saturating_add(g));
        if prefix_state_gas > FRAME_TX_MAX_VERIFY_STATE_GAS {
            return Err(FrameValidationError::VerifyStateBudgetExceeded {
                actual: prefix_state_gas,
                limit: FRAME_TX_MAX_VERIFY_STATE_GAS,
            });
        }

        Ok(())
    }
}

/// The four recognized shapes of an EIP-8141 validation prefix (§Mempool).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixShape {
    /// Single VERIFY frame: sender verifies + authorizes payment for itself.
    SelfVerify,
    /// DEFAULT (deploy) frame, then VERIFY frame that verifies + authorizes payment.
    DeploySelfVerify,
    /// VERIFY(exec) + VERIFY(pay): separate verifier and paymaster.
    OnlyVerifyPay,
    /// DEFAULT (deploy) + VERIFY(exec) + VERIFY(pay).
    DeployOnlyVerifyPay,
}

/// Identified validation prefix of an EIP-8141 frame transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationPrefix {
    /// Recognized shape of this prefix.
    pub shape: PrefixShape,
    /// Frame indices (into `FrameTransaction.frames`) that form the prefix,
    /// in order. Does not include expiry-verifier frames.
    pub frame_indices: Vec<usize>,
    /// Index of the deploy frame within `frames`, if this shape has one.
    pub deploy_index: Option<usize>,
    /// Index of the pay (or self_verify) frame within `frames`.
    pub pay_index: Option<usize>,
    /// Index of the EIP-8272 recent root verifier frame, when one leads the
    /// transaction (first, or second behind an expiry verifier). Skipped by shape
    /// matching like the expiry frame; its `limits.execution` counts toward
    /// `MAX_VERIFY_GAS`.
    pub recent_root_index: Option<usize>,
}

/// Errors produced by `FrameTransaction::validation_prefix` and
/// `FrameTransaction::validate_prefix_structure`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameValidationError {
    #[error("frame transaction validation prefix does not match any recognized shape")]
    UnrecognizedPrefix,
    #[error("frame {frame_index}: prefix has more than one DEFAULT deploy frame")]
    MultipleDeploys { frame_index: usize },
    #[error("frame {frame_index}: deploy frame must be at index 0")]
    DeployNotFirst { frame_index: usize },
    #[error("frame {frame_index}: deploy frame must use DEFAULT execution mode")]
    DeployNotDefaultMode { frame_index: usize },
    #[error("frame {frame_index}: prefix VERIFY frame does not use VERIFY execution mode")]
    VerifyFrameNotVerifyMode { frame_index: usize },
    #[error("frame {frame_index}: VERIFY frame target is not tx.sender")]
    VerifyTargetNotSender { frame_index: usize },
    #[error("frame {frame_index}: scope restriction is {actual:#04x}, expected {expected:#04x}")]
    WrongScopeRestriction {
        frame_index: usize,
        expected: u8,
        actual: u8,
    },
    #[error("frame {frame_index}: prefix frame has atomic-batch flag set")]
    AtomicBatchInPrefix { frame_index: usize },
    #[error(
        "frame {frame_index}: expiry verifier frame must be the first frame after the proof frames"
    )]
    ExpiryFrameNotFirst { frame_index: usize },
    #[error("frame {frame_index}: VERIFY frame follows the validation prefix")]
    VerifyFrameAfterPrefix { frame_index: usize },
    #[error("prefix gas budget exceeded: {actual} > {limit} (MAX_VERIFY_GAS)")]
    VerifyGasBudgetExceeded { actual: u64, limit: u64 },
    #[error("prefix state gas budget exceeded: {actual} > {limit} (MAX_VERIFY_STATE_GAS)")]
    VerifyStateBudgetExceeded { actual: u64, limit: u64 },
    #[error(
        "frame {frame_index}: a recent root verifier frame must be the first frame, or the second behind an expiry verifier frame"
    )]
    RecentRootFrameMisplaced { frame_index: usize },
}

impl RLPEncode for FrameTransaction {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let encoded_frames: Vec<EncodedFrame> = self
            .frames
            .iter()
            .enumerate()
            .map(|(index, frame)| EncodedFrame {
                frame,
                stripped_proof_len: self.stripped_proof_len(index),
            })
            .collect();
        Encoder::new(buf)
            .encode_field(&self.chain_id)
            .encode_field(&self.nonce_keys)
            .encode_field(&self.nonce_seq)
            .encode_field(&self.sender)
            .encode_field(&encoded_frames)
            .encode_field(&(self.max_fee, self.max_priority_fee_per_gas))
            .encode_field(&self.blob_versioned_hashes)
            .finish();
    }
}

impl RLPDecode for FrameTransaction {
    fn decode_unfinished(rlp: &[u8]) -> Result<(FrameTransaction, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (chain_id, decoder) = decoder.decode_field("chain_id")?;
        // EIP-8250: `nonce_keys` must be an RLP list of canonical integers below
        // 2**256; the U256 decoder rejects non-canonical and over-wide items.
        let (nonce_keys, decoder) = decoder.decode_field("nonce_keys")?;
        // `nonce_seq < 2**64`: a wider value is a malformed payload, rejected while
        // decoding like any other frame-transaction field too wide for its type.
        let (nonce_seq, decoder) = decoder.decode_field("nonce_seq")?;
        let (sender, decoder) = decoder.decode_field("sender")?;
        let (decoded_frames, decoder): (Vec<DecodedFrame>, _) = decoder.decode_field("frames")?;
        let mut stripped_proofs = BTreeMap::new();
        let frames = decoded_frames
            .into_iter()
            .enumerate()
            .map(|(index, decoded)| {
                if let Some(proof_len) = decoded.stripped_proof_len {
                    stripped_proofs.insert(index, proof_len);
                }
                decoded.frame
            })
            .collect();
        // Decode the nested `fees` list, `[max_fee, max_priority_fee_per_gas]`,
        // field by field rather than as one tuple. A fee wider than 256 bits is
        // rejected here, during decoding, and the field name is the only thing that
        // says *which* fee was malformed -- decoding the pair as a unit reports
        // `fees ... InvalidLength`, which cannot distinguish the two.
        let (fees_encoded, decoder) = decoder.get_encoded_item()?;
        let fees_decoder = Decoder::new(&fees_encoded)?;
        let (max_fee, fees_decoder): (U256, _) = fees_decoder.decode_field("max_fee")?;
        let (max_priority_fee_per_gas, fees_decoder): (U256, _) =
            fees_decoder.decode_field("max_priority_fee_per_gas")?;
        fees_decoder.finish()?;
        let (blob_versioned_hashes, decoder) = decoder.decode_field("blob_versioned_hashes")?;
        let tx = FrameTransaction {
            chain_id,
            nonce_keys,
            nonce_seq,
            sender,
            frames,
            stripped_proofs,
            max_fee,
            max_priority_fee_per_gas,
            blob_versioned_hashes,
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
        };
        Ok((tx, decoder.finish()?))
    }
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

        pub fn compute_hash(&self) -> H256 {
            match self {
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
                P2PTransaction::FrameTransaction(t) => {
                    Transaction::FrameTransaction(t.clone()).compute_hash(&NativeCrypto)
                }
                P2PTransaction::FrameTransactionWithBlobs(t) => {
                    Transaction::FrameTransaction(t.tx.clone()).compute_hash(&NativeCrypto)
                }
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
        #[serde(with = "crate::serde_utils::u64::hex_str")]
        pub mode: u64,
        #[serde(with = "crate::serde_utils::u64::hex_str")]
        pub flags: u64,
        pub target: Option<Address>,
        #[serde(with = "crate::serde_utils::u64::hex_str")]
        pub execution_gas: u64,
        #[serde(default, with = "crate::serde_utils::u64::hex_str")]
        pub state_gas: u64,
        #[serde(
            default,
            serialize_with = "serialize_u256_hex",
            deserialize_with = "crate::serde_utils::u256::deser_hex_str"
        )]
        pub value: U256,
        #[serde(with = "crate::serde_utils::bytes")]
        pub data: Bytes,
        /// EIP-8141 §Aggregation: the byte length of the proof a stripped proof
        /// frame had. The `data` of such a frame is its claim alone. Absent for
        /// every other frame.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "crate::serde_utils::u64::hex_str_opt"
        )]
        pub proof_length: Option<u64>,
    }

    fn serialize_u256_hex<S: serde::Serializer>(value: &U256, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{value:#x}"))
    }

    impl From<&Frame> for FrameEntry {
        fn from(value: &Frame) -> FrameEntry {
            FrameEntry {
                mode: value.mode as u64,
                flags: value.flags as u64,
                target: value.target,
                execution_gas: value.gas_limit,
                state_gas: value.state_gas_limit,
                value: value.value,
                data: value.data.clone(),
                proof_length: None,
            }
        }
    }

    impl From<FrameEntry> for Frame {
        fn from(entry: FrameEntry) -> Frame {
            Frame {
                mode: entry.mode as u8,
                flags: entry.flags as u8,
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
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity as u8))?;
            struct_serializer
                .serialize_field("v", &format!("{:#x}", self.signature_y_parity as u8))?; // added to match Hive tests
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
            let mut struct_serializer = serializer.serialize_struct("Eip1559Transaction", 14)?;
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
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity as u8))?;
            struct_serializer
                .serialize_field("v", &format!("{:#x}", self.signature_y_parity as u8))?; // added to match Hive tests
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
            let mut struct_serializer = serializer.serialize_struct("Eip4844Transaction", 15)?;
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
            struct_serializer
                .serialize_field("gasPrice", &format!("{:#x}", self.max_fee_per_gas))?;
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
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity as u8))?;
            struct_serializer
                .serialize_field("v", &format!("{:#x}", self.signature_y_parity as u8))?; // added to match Hive tests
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
            let mut struct_serializer = serializer.serialize_struct("Eip7702Transaction", 15)?;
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
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity as u8))?;
            struct_serializer
                .serialize_field("v", &format!("{:#x}", self.signature_y_parity as u8))?; // added to match Hive tests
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
            let mut struct_serializer = serializer.serialize_struct("FeeTokenTransaction", 15)?;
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
            struct_serializer.serialize_field("feeToken", &format!("{:#x}", self.fee_token))?;
            struct_serializer.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            struct_serializer
                .serialize_field("yParity", &format!("{:#x}", self.signature_y_parity as u8))?;
            struct_serializer
                .serialize_field("v", &format!("{:#x}", self.signature_y_parity as u8))?;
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
            let mut s = serializer.serialize_struct("FrameTransaction", 9)?;
            s.serialize_field("type", &TxType::Frame)?;
            s.serialize_field("chainId", &format!("{:#x}", self.chain_id))?;
            // EIP-8250, named as in the execution-apis frame transaction schema:
            // `nonce` carries the shared sequence and `nonceKeys` the selected keys.
            s.serialize_field("nonce", &format!("{:#x}", self.nonce_seq))?;
            s.serialize_field(
                "nonceKeys",
                &self
                    .nonce_keys
                    .iter()
                    .map(|key| format!("{key:#x}"))
                    .collect::<Vec<_>>(),
            )?;
            // The sender is not serialized here: the RPC transaction object
            // carries it as `from`, as for every other transaction type.
            s.serialize_field(
                "frames",
                &self
                    .frames
                    .iter()
                    .enumerate()
                    .map(|(index, frame)| FrameEntry {
                        proof_length: self.stripped_proof_len(index),
                        ..FrameEntry::from(frame)
                    })
                    .collect::<Vec<_>>(),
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
                TxType::Frame => Err(serde::de::Error::custom(
                    "Frame transaction JSON deserialization not supported",
                )),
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
                signature_y_parity: u8::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?
                    != 0,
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
                signature_y_parity: u8::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?
                    != 0,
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
                signature_y_parity: u8::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?
                    != 0,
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
                signature_y_parity: u8::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?
                    != 0,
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
                signature_y_parity: u8::from_str_radix(
                    deserialize_field::<String, D>(&mut map, "yParity")?.trim_start_matches("0x"),
                    16,
                )
                .map_err(serde::de::Error::custom)?
                    != 0,
                signature_r: deserialize_field::<U256, D>(&mut map, "r")?,
                signature_s: deserialize_field::<U256, D>(&mut map, "s")?,
                ..Default::default()
            })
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
        #[serde(default)]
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
        // rename is needed here so we dont attempt to deserialize the `input` field rather than the remainder of the fields
        #[serde(
            flatten,
            rename = "input_or_data",
            deserialize_with = "deserialize_input",
            serialize_with = "crate::serde_utils::bytes::serialize"
        )]
        pub input: Bytes,
    }
    /// Custom deserialization function to parse either `data` or `input` fields, or both as long as they have the same value
    pub fn deserialize_input<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        // The input field can be named either input or data
        // In case we have both fields both should be named the same
        let variables = HashMap::<String, Value>::deserialize(deserializer)?;
        let data = variables.get("data");
        let input = variables.get("input");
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
                nonce: Some(value.nonce_seq),
                to: TxKind::Call(value.sender),
                from: value.sender,
                gas: Some(value.max_gas()),
                value: U256::zero(),
                // The frame transaction caps its total fee, not a price per gas;
                // its per-gas share of the budget stands in for the cap here.
                gas_price: value.max_fee_per_gas_share(),
                // `GenericTransaction` keeps these as `u64`, and `U256::as_u64`
                // panics rather than truncating, so saturate: this conversion feeds
                // RPC and simulation shapes, and a fee this large is unaffordable at
                // any balance, so the clamp cannot change an outcome.
                max_priority_fee_per_gas: Some(
                    u64::try_from(value.max_priority_fee_per_gas).unwrap_or(u64::MAX),
                ),
                max_fee_per_gas: Some(
                    u64::try_from(value.max_fee_per_gas_share()).unwrap_or(u64::MAX),
                ),
                // Blob gas is paid from the same budget: there is no blob fee cap.
                max_fee_per_blob_gas: None,
                access_list: vec![],
                fee_token: None,
                authorization_list: None,
                blob_versioned_hashes: value.blob_versioned_hashes,
                blobs: vec![],
                wrapper_version: None,
                chain_id: Some(value.chain_id),
                input: Bytes::new(),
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
        inner: Arc<Transaction>,
    }

    impl MempoolTransaction {
        pub fn new(tx: Transaction, sender: Address) -> Self {
            Self {
                timestamp: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("Invalid system time")
                    .as_micros(),
                sender,
                inner: Arc::new(tx),
            }
        }
        pub fn time(&self) -> u128 {
            self.timestamp
        }

        pub fn sender(&self) -> Address {
            self.sender
        }

        pub fn transaction(&self) -> &Transaction {
            &self.inner
        }
    }

    impl RLPEncode for MempoolTransaction {
        fn encode(&self, buf: &mut dyn bytes::BufMut) {
            Encoder::new(buf)
                .encode_field(&self.timestamp)
                .encode_field(&*self.inner)
                .finish();
        }
    }

    impl RLPDecode for MempoolTransaction {
        fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
            let decoder = Decoder::new(rlp)?;
            let (timestamp, decoder) = decoder.decode_field("timestamp")?;
            let (sender, decoder) = decoder.decode_field("sender")?;
            let (inner, decoder) = decoder.decode_field("inner")?;
            Ok((
                Self {
                    timestamp,
                    sender,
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
        assert_eq!(legacy_chain_id(35), Some(0));
        assert_eq!(legacy_chain_id(36), Some(0));
        assert_eq!(legacy_chain_id(37), Some(1));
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
        assert_eq!(largest.chain_id(), Some(u64::MAX));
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
        let result = compute_transactions_root(&body.transactions, &ethrex_crypto::NativeCrypto);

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
            signature_y_parity: false,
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

        let result = compute_receipts_root(&[receipt], &ethrex_crypto::NativeCrypto);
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
            signature_y_parity: false,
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
        };
        assert_eq!(
            deserialized_generic_transaction,
            serde_json::from_str(generic_transaction).unwrap()
        )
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
            signature_y_parity: false,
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
            signature_y_parity: true,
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
            signature_y_parity: true,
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
            signature_y_parity: false,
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

    // ── Frame Transaction (EIP-8141) tests ──

    fn make_test_frame_tx() -> FrameTransaction {
        FrameTransaction {
            chain_id: 1,
            nonce_keys: vec![],
            nonce_seq: 42,
            sender: Address::from_low_u64_be(0xABCD),
            frames: vec![
                Frame {
                    mode: FrameMode::Verify as u8,
                    flags: 0x03, // APPROVE_PAYMENT_AND_EXECUTION
                    target: Some(Address::from_low_u64_be(0xABCD)),
                    gas_limit: 100_000,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::from_static(b"verify_data"),
                },
                Frame {
                    mode: FrameMode::Sender as u8,
                    flags: 0x00,
                    target: Some(Address::from_low_u64_be(0x1234)),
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
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
            stripped_proofs: Default::default(),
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
                target: Some(Address::from_low_u64_be(0xB0B)),
                gas_limit: 21_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
            Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x04, // atomic batch
                target: Some(Address::from_low_u64_be(0xB0B)),
                gas_limit: 21_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
            Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x00, // terminator: no flag
                target: Some(Address::from_low_u64_be(0xCAFE)),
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
            target: Some(Address::from_low_u64_be(0xCAFE)),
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
            target: Some(Address::from_low_u64_be(0x1234)),
            gas_limit: 50_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from_static(b"hello"),
        };
        let encoded = frame.encode_to_vec();
        let decoded = Frame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);
    }

    #[test]
    fn test_frame_null_target_rlp_roundtrip() {
        let frame = Frame {
            mode: FrameMode::Default as u8,
            flags: 0x00,
            target: None,
            gas_limit: 10_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from_static(b"deploy"),
        };
        let encoded = frame.encode_to_vec();
        let decoded = Frame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);
    }

    #[test]
    fn test_frame_mode_with_flags_rlp_roundtrip() {
        // Test basic modes
        for mode_val in [0u8, 1, 2] {
            let frame = Frame {
                mode: mode_val,
                flags: if mode_val == 1 { 0x03 } else { 0x00 },
                target: Some(Address::from_low_u64_be(0x1234)),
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
            target: Some(Address::from_low_u64_be(0x1234)),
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
            target: Some(Address::from_low_u64_be(0xCAFE)),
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
        assert_eq!(tx.chain_id(), Some(1));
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
        assert_eq!(decoded.nonce_seq, tx.nonce_seq);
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

    fn make_frame_tx_with_gas_limits(limits: Vec<u64>) -> FrameTransaction {
        let frames = limits
            .into_iter()
            .map(|gl| Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x00,
                target: Some(Address::from_low_u64_be(0x1234)),
                gas_limit: gl,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            })
            .collect();
        FrameTransaction {
            chain_id: 1,
            nonce_keys: vec![],
            nonce_seq: 0,
            sender: Address::from_low_u64_be(0xABCD),
            frames,
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
            stripped_proofs: Default::default(),
        }
    }

    #[test]
    fn per_frame_gas_limit_above_i64_max_is_rejected() {
        let tx = make_frame_tx_with_gas_limits(vec![(i64::MAX as u64) + 1]);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("exceeds 2**63-1"), "unexpected error: {err}");
    }

    #[test]
    fn cumulative_frame_gas_limit_above_i64_max_is_rejected() {
        let half = (i64::MAX as u64) / 2 + 1;
        let tx = make_frame_tx_with_gas_limits(vec![half, half]);
        let err = tx.validate_static_constraints().unwrap_err();
        assert!(err.contains("cumulative"), "unexpected error: {err}");
    }

    #[test]
    fn cumulative_frame_gas_limit_equal_to_i64_max_is_accepted() {
        let a = (i64::MAX as u64) / 2;
        let b = i64::MAX as u64 - a;
        let tx = make_frame_tx_with_gas_limits(vec![a, b]);
        tx.validate_static_constraints()
            .expect("exact i64::MAX total should be accepted");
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
            chain_id: 1,
            nonce_keys: vec![],
            nonce_seq: 0,
            sender: Address::from_low_u64_be(0xABCD),
            frames,
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
            stripped_proofs: Default::default(),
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
            target: Some(frame_tx_expiry_verifier()),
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
            target: Some(frame_tx_expiry_verifier()),
            gas_limit: 100_000,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from(vec![0u8; FRAME_TX_EXPIRY_DATA_LENGTH]),
        }]);
        assert!(ok.validate_static_constraints().is_ok());
    }

    #[test]
    fn validate_static_constraints_sums_both_gas_dimensions() {
        // A state budget drives the cumulative overflow exactly as an execution
        // budget does. Accumulating only execution gas would let this through to
        // execution, where it surfaces as a block gas-allowance failure rather
        // than the format violation it is.
        let state_heavy = frame_tx_with(vec![Frame {
            mode: FrameMode::Default as u8,
            flags: 0,
            target: None,
            gas_limit: 100_000,
            state_gas_limit: u64::MAX,
            value: U256::zero(),
            data: Bytes::new(),
        }]);
        let err = state_heavy.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("state_gas_limit") && err.contains("exceeds 2**63-1"),
            "unexpected error: {err}"
        );

        // Neither dimension exceeds the per-frame bound on its own, but together
        // across frames they cross it, so only a cross-dimension sum catches this.
        let half = (i64::MAX as u64) / 2 + 1;
        let cross = frame_tx_with(vec![
            Frame {
                mode: FrameMode::Default as u8,
                flags: 0,
                target: None,
                gas_limit: half,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
            Frame {
                mode: FrameMode::Default as u8,
                flags: 0,
                target: None,
                gas_limit: 0,
                state_gas_limit: half,
                value: U256::zero(),
                data: Bytes::new(),
            },
        ]);
        let err = cross.validate_static_constraints().unwrap_err();
        assert!(
            err.contains("cumulative frame gas") && err.contains("exceeds 2**63-1"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_static_constraints_rejects_nonzero_value_on_non_sender_frames() {
        // VERIFY frame with non-zero value must be rejected.
        let verify_tx = FrameTransaction {
            chain_id: 1,
            nonce_keys: vec![],
            nonce_seq: 0,
            sender: Address::from_low_u64_be(0xABCD),
            frames: vec![Frame {
                mode: FrameMode::Verify as u8,
                flags: 0x01,
                target: None,
                gas_limit: 50_000,
                state_gas_limit: 0,
                value: U256::from(1u64),
                data: Bytes::new(),
            }],
            max_fee: U256::from(10_000_000_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![],
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
            stripped_proofs: Default::default(),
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
                target: Some(Address::from_low_u64_be(0x1234)),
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
                target: Some(Address::from_low_u64_be(0x1234)),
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
        assert_eq!(decoded.nonce_seq, tx.nonce_seq);
        assert_eq!(decoded.sender, tx.sender);
    }

    // ── EIP-8141 expiry verifier frame tests ──

    fn expiry_frame(deadline: u64) -> Frame {
        Frame {
            mode: FrameMode::Verify as u8,
            flags: 0x00,
            target: Some(frame_tx_expiry_verifier()),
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

    /// A proof frame claiming that the key `0xABCD` authorizes the canonical
    /// signature hash, with a 65-byte proof for the secp256k1 verifier.
    fn make_test_proof_frame() -> Frame {
        let mut data = vec![0u8; 12];
        data.extend_from_slice(Address::from_low_u64_be(0xABCD).as_bytes());
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(&[0x01u8; 65]);
        Frame {
            mode: FrameMode::Proof as u8,
            flags: 0,
            target: Some(FRAME_TX_SECP256K1_VERIFIER),
            gas_limit: 3_100,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from(data),
        }
    }

    /// `make_test_frame_tx` behind a leading proof frame.
    fn make_test_frame_tx_with_proof() -> FrameTransaction {
        let mut tx = make_test_frame_tx();
        tx.frames.insert(0, make_test_proof_frame());
        tx
    }

    /// Replace the `msg` of the proof frame at index 0.
    fn set_proof_msg(tx: &mut FrameTransaction, msg: [u8; 32]) {
        let mut data = tx.frames[0].data.to_vec();
        data[32..64].copy_from_slice(&msg);
        tx.frames[0].data = Bytes::from(data);
    }

    /// Replace the proof of the proof frame at index 0.
    fn set_proof(tx: &mut FrameTransaction, proof: &[u8]) {
        let mut data = tx.frames[0].proof_claim().to_vec();
        data.extend_from_slice(proof);
        tx.frames[0].data = Bytes::from(data);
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
        assert_eq!(decoded.nonce_seq, tx.nonce_seq);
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
    fn proof_frame_accessors_split_the_claim_from_the_proof() {
        let frame = make_test_proof_frame();
        assert!(frame.is_proof());
        assert_eq!(
            frame.proof_key(),
            H256::from(Address::from_low_u64_be(0xABCD))
        );
        assert!(frame.proof_msg().is_zero());
        assert_eq!(frame.proof_claim().len(), PROOF_CLAIM_LENGTH);
        assert_eq!(frame.proof_bytes(), &[0x01u8; 65]);
        assert!(!frame.commits_proof());
        assert!(!frame.proof_is_readable());
    }

    #[test]
    fn static_validation_accepts_leading_proof_frames() {
        let mut tx = make_test_frame_tx_with_proof();
        assert!(tx.validate_static_constraints().is_ok());
        // Any number of them, as long as they all come first.
        tx.frames.insert(0, make_test_proof_frame());
        assert!(tx.validate_static_constraints().is_ok());
        assert_eq!(tx.proof_frame_count(), 2);
        // Either or both proof flags, the commitment given an explicit `msg`.
        set_proof_msg(&mut tx, [7u8; 32]);
        for flags in [
            PROOF_READ_FLAG,
            PROOF_COMMIT_FLAG,
            PROOF_COMMIT_FLAG | PROOF_READ_FLAG,
        ] {
            tx.frames[0].flags = flags;
            assert!(tx.validate_static_constraints().is_ok(), "flags {flags:#x}");
        }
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
        tx.frames[0].data = Bytes::from(vec![1u8; PROOF_CLAIM_LENGTH - 1]);
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("must hold a 64-byte claim"),
        );
        // A claim with an empty proof is well formed: whether it holds is up to
        // its verifier.
        tx.frames[0].data = Bytes::from(vec![1u8; PROOF_CLAIM_LENGTH]);
        assert!(tx.validate_static_constraints().is_ok());
    }

    #[test]
    fn static_validation_rejects_a_zero_proof_key() {
        let mut tx = make_test_frame_tx_with_proof();
        let mut data = tx.frames[0].data.to_vec();
        data[..32].fill(0);
        tx.frames[0].data = Bytes::from(data);
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("proof frame key must not be zero"),
        );
    }

    #[test]
    fn static_validation_rejects_a_committed_proof_over_the_signature_hash() {
        // A proof over the canonical signature hash cannot commit to itself.
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[0].flags = PROOF_COMMIT_FLAG;
        assert!(
            tx.validate_static_constraints()
                .unwrap_err()
                .contains("PROOF_COMMIT_FLAG requires an explicit msg"),
        );
    }

    #[test]
    fn static_validation_rejects_a_flag_under_the_wrong_mode() {
        // Approval scope and the atomic batch flag are not valid on a proof frame.
        for flags in [APPROVE_PAYMENT, APPROVE_EXECUTION, ATOMIC_BATCH_FLAG, 0x20] {
            let mut tx = make_test_frame_tx_with_proof();
            tx.frames[0].flags = flags;
            assert!(
                tx.validate_static_constraints()
                    .unwrap_err()
                    .contains("reserved flag bits must be zero"),
                "proof frame flags {flags:#x}"
            );
        }
        // The proof flags are not valid on any other frame.
        for flags in [PROOF_COMMIT_FLAG, PROOF_READ_FLAG] {
            let mut tx = make_test_frame_tx_with_proof();
            tx.frames[2].flags = flags;
            assert!(
                tx.validate_static_constraints()
                    .unwrap_err()
                    .contains("reserved flag bits must be zero"),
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
        set_proof_msg(&mut a, [9u8; 32]);
        set_proof_msg(&mut b, [9u8; 32]);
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
        set_proof_msg(&mut other_msg, [9u8; 32]);
        assert_ne!(base.compute_sig_hash(), other_msg.compute_sig_hash());

        let mut other_key = base.clone();
        let mut data = other_key.frames[0].data.to_vec();
        data[31] ^= 1;
        other_key.frames[0].data = Bytes::from(data);
        assert_ne!(base.compute_sig_hash(), other_key.compute_sig_hash());

        // Setting `PROOF_READ_FLAG` changes the hash without committing to the proof.
        let mut readable = base.clone();
        readable.frames[0].flags = PROOF_READ_FLAG;
        assert_ne!(base.compute_sig_hash(), readable.compute_sig_hash());
        let mut readable_other_proof = readable.clone();
        set_proof(&mut readable_other_proof, &[2u8; 65]);
        assert_eq!(
            readable.compute_sig_hash(),
            readable_other_proof.compute_sig_hash()
        );
    }

    #[test]
    fn sig_hash_covers_a_committed_proof() {
        let mut a = make_test_frame_tx_with_proof();
        set_proof_msg(&mut a, [9u8; 32]);
        a.frames[0].flags = PROOF_COMMIT_FLAG;
        let mut b = a.clone();
        set_proof(&mut a, &[1u8; 65]);
        set_proof(&mut b, &[2u8; 65]);
        // The commitment is to the proof's digest, so replacing it changes the hash.
        assert_ne!(a.compute_sig_hash(), b.compute_sig_hash());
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

        // The claim is priced like any other data: 4 per zero byte, 16 per non-zero.
        let without_proof_frame = make_test_frame_tx().data_cost();
        let claim_cost = (12 + 32 + 18) * 4 + 2 * 16;
        assert_eq!(ones.data_cost(), without_proof_frame + claim_cost + 65 * 16);

        // The floor counts every byte once, the proof's included.
        assert_eq!(
            ones.calldata_tokens(),
            make_test_frame_tx().calldata_tokens() + (64 + 65) * 4
        );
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

    #[test]
    fn validation_prefix_looks_past_the_proof_frames() {
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[1].target = None;
        let prefix = tx.validation_prefix().unwrap();
        assert_eq!(prefix.shape, PrefixShape::SelfVerify);
        // The proof frame belongs to the prefix but is not one of its shape frames.
        assert_eq!(prefix.frame_indices, vec![1]);

        // Its execution limit counts toward MAX_VERIFY_GAS all the same.
        let prefix_gas = tx.frames[0].gas_limit + tx.frames[1].gas_limit;
        assert!(tx.validate_prefix_structure(&prefix, prefix_gas).is_ok());
        assert_eq!(
            tx.validate_prefix_structure(&prefix, prefix_gas - 1),
            Err(FrameValidationError::VerifyGasBudgetExceeded {
                actual: prefix_gas,
                limit: prefix_gas - 1,
            })
        );
    }

    #[test]
    fn expiry_verifier_frame_follows_the_proof_frames() {
        // An expiry verifier frame may appear only as the first frame after the
        // proof frames.
        let mut tx = make_test_frame_tx_with_proof();
        tx.frames[1].target = None;
        tx.frames.insert(1, expiry_frame(1_000));
        let prefix = tx.validation_prefix().unwrap();
        assert_eq!(prefix.frame_indices, vec![2]);
        assert!(
            tx.validate_prefix_structure(&prefix, FRAME_TX_MAX_VERIFY_GAS * 10)
                .is_ok()
        );

        let mut misplaced = make_test_frame_tx_with_proof();
        misplaced.frames[1].target = None;
        misplaced.frames.insert(3, expiry_frame(1_000));
        let prefix = misplaced.validation_prefix().unwrap();
        assert_eq!(
            misplaced.validate_prefix_structure(&prefix, FRAME_TX_MAX_VERIFY_GAS * 10),
            Err(FrameValidationError::ExpiryFrameNotFirst { frame_index: 3 })
        );
    }

    /// The transaction the golden values below were derived for, independently of
    /// this crate, from the pseudocode of EIP-8141.
    fn golden_frame_tx(proof_flags: u8, msg: [u8; 32], proof: &[u8]) -> FrameTransaction {
        let mut proof_data = vec![0u8; 12];
        proof_data.extend_from_slice(Address::from_low_u64_be(0xABCD).as_bytes());
        proof_data.extend_from_slice(&msg);
        proof_data.extend_from_slice(proof);
        FrameTransaction {
            chain_id: 1,
            nonce_keys: vec![U256::zero()],
            nonce_seq: 7,
            sender: Address::from_low_u64_be(0xABCD),
            frames: vec![
                Frame {
                    mode: FrameMode::Proof as u8,
                    flags: proof_flags,
                    target: Some(FRAME_TX_SECP256K1_VERIFIER),
                    gas_limit: 3_100,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::from(proof_data),
                },
                Frame {
                    mode: 1,
                    flags: 3,
                    target: None,
                    gas_limit: 0x5208,
                    state_gas_limit: 0x1e8480,
                    value: U256::zero(),
                    data: Bytes::from_static(&[0x00]),
                },
                Frame {
                    mode: 2,
                    flags: 0,
                    target: Some(Address::from_low_u64_be(0x1234)),
                    gas_limit: 0x9c40,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::new(),
                },
            ],
            max_fee: U256::from(0x6fc23ac00u64),
            max_priority_fee_per_gas: U256::from(0x3b9aca00u64),
            blob_versioned_hashes: vec![],
            inner_hash: OnceCell::new(),
            cached_canonical: OnceCell::new(),
            stripped_proofs: Default::default(),
        }
    }

    #[test]
    fn golden_frame_tx_rlp_and_sig_hash() {
        // Regression lock for the EIP-8141 wire format: the `limits = [execution,
        // state]` frame tuple, the nested `fees` list, no signature list, and a
        // proof frame carrying its claim and proof in its data. The bytes and the
        // hashes were computed outside this crate with a few lines of Python
        // written from the EIP's pseudocode, and must only change with a
        // deliberate, reviewed format change.
        let tx = golden_frame_tx(0, [0u8; 32], &[0x01u8; 65]);

        let mut buf = Vec::new();
        tx.encode(&mut buf);
        // GOLDEN_RLP: EIP-8250 layout, `nonce_keys = [0]` (`c180`) then `nonce_seq`,
        // the three frames, and `fees = [max_fee, max_priority_fee_per_gas]`.
        assert_eq!(
            hex::encode(&buf),
            "f8f701c1800794000000000000000000000000000000000000abcdf8cff8a00380940000000000000000000000000000000000000012c4820c1c8080b881000000000000000000000000000000000000000000000000000000000000abcd00000000000000000000000000000000000000000000000000000000000000000101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101cd010380c7825208831e84808000de0280940000000000000000000000000000000000001234c4829c40808080cb8506fc23ac00843b9aca00c0"
        );

        // Round-trips losslessly.
        let (decoded, rest) = FrameTransaction::decode_unfinished(&buf).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, tx);

        // GOLDEN_SIG_HASH: the proof frame's data is replaced by the list
        // `[claim, len(proof)]`.
        assert_eq!(
            format!("{:#x}", tx.compute_sig_hash()),
            "0x7773eb9611d99e2f10113df015f18b6763ef10dab4004ec3d36102cd4fddda32",
        );
        // Elision invariant: other proof bytes of the same length, same hash.
        assert_eq!(
            golden_frame_tx(0, [0u8; 32], &[0x02u8; 65]).compute_sig_hash(),
            tx.compute_sig_hash(),
            "sig_hash must be independent of the proof bytes",
        );
        // ...but it commits to their length, which fixes what the payer is charged.
        assert_eq!(
            format!(
                "{:#x}",
                golden_frame_tx(0, [0u8; 32], &[0x01u8; 66]).compute_sig_hash()
            ),
            "0x7797b5a8bf0c9509da3c64c57ee6f19c2beb521e19941807422935f9f9be13e5",
        );
        // The flags are covered unchanged.
        assert_eq!(
            format!(
                "{:#x}",
                golden_frame_tx(PROOF_READ_FLAG, [0u8; 32], &[0x01u8; 65]).compute_sig_hash()
            ),
            "0x9414048d003b81fdc21fab7cb2acc567cd1c171be2a7147db6c958f0b0f22748",
        );
        // A committed proof adds its keccak256 digest to the list.
        assert_eq!(
            format!(
                "{:#x}",
                golden_frame_tx(PROOF_COMMIT_FLAG, [0x09u8; 32], &[0x01u8; 65]).compute_sig_hash()
            ),
            "0x134881e897bbf6b3596fcf0e37ade4325acfd2012a3873bab43950b8b604684f",
        );
        assert_eq!(
            format!(
                "{:#x}",
                golden_frame_tx(PROOF_COMMIT_FLAG, [0x09u8; 32], &[0x02u8; 65]).compute_sig_hash()
            ),
            "0x85491419534ff4a654a8110b88b5fecdca27905a9edff95e70842cee62c6af27",
        );
    }

    /// A stripped proof frame keeps no digest of its proof, so a stripped
    /// transaction is hashed by its encoding, not by the EIP-8141 rule.
    #[test]
    fn stripped_frame_tx_hashes_its_encoding() {
        let mut frame_tx = golden_frame_tx(0, [0u8; 32], &[0x01u8; 65]);
        frame_tx.frames[0].data.truncate(PROOF_CLAIM_LENGTH);
        frame_tx.stripped_proofs.insert(0, 65);
        let tx = Transaction::FrameTransaction(frame_tx.clone());
        let encoding_hash = keccak(tx.encode_canonical_to_vec());
        assert_eq!(tx.hash(&NativeCrypto), encoding_hash);
        assert_ne!(frame_tx.compute_tx_hash(), encoding_hash);
    }

    /// The transaction hash vectors of EIP-8250
    /// (`assets/eip-8250/transaction-hash-vectors.json`), whose payload carries
    /// `nonce_keys` and `nonce_seq`: name, raw transaction, signature hash and
    /// transaction hash.
    #[test]
    fn frame_tx_hash_matches_the_eip_vectors() {
        let vectors = [
            (
                "legacy-domain-no-proofs",
                "06f85b01c007941111111111111111111111111111111111111111f2cf010380c58301388080808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00c0",
                "0xafa279cff409f933fc1c7551c08bf7ec5f7cc35124f6d8ac62ccb7aa8578aa8d",
                "0x4a9d8f6d79d68cce3718e08df2317e39e5422098d54fbd4faa4fa37102d415a0",
            ),
            (
                "single-key-empty-proof",
                "06f8c101c18080941111111111111111111111111111111111111111f896f85f0380942222222222222222222222222222222222222222c4821f408080b84000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000d2010380c88301388083030d40808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00c0",
                "0xe7b84d0a615813ac5d4ca299b29082184f81ff739c44d4116268c90804ec3072",
                "0x93a8ede615cb8a257722c3a3e6ce51e587c196d579e41c47c266acfa1b81a568",
            ),
            (
                "mixed",
                "06f9016901e38180a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80941111111111111111111111111111111111111111f8fbf8610380942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000001f8610308942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000030002d2010380c88301388083030d40808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00e1a0010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014",
                "0xd48ef7b3f3422020bebc450d5be1d502d64b51cece9a60d1e8e3b35741b92a10",
                "0xb3a14f3d9732521eb4cf7471baa3253154b404b7b8fcb053a80bcf54aab339e5",
            ),
            (
                "different-keys",
                "06f9016801e27fa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80941111111111111111111111111111111111111111f8fbf8610380942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000001f8610308942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000030002d2010380c88301388083030d40808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00e1a0010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014",
                "0xecb4881ca0fea1e55d00ab6348a58bfe67578c3db7842535bf6a01c04e73dde5",
                "0xe853c63415eec8afbe57c1574d6ab7ee03e47522f378c55d2492f3cd208a38ab",
            ),
            (
                "single-use",
                "06f9017101e38180a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff88ffffffffffffffff941111111111111111111111111111111111111111f8fbf8610380942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000001f8610308942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000030002d2010380c88301388083030d40808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00e1a0010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014",
                "0xd3aa8e1b7190ffd358c2abc23e7c6dfff6b0b52a00f675757fdc5caa52e2ae30",
                "0xfe2a9fd39e26c6797ee8c26564628f11f27cc64e63aa5fefea791b283f9cb208",
            ),
            (
                "replace-uncommitted",
                "06f9016901e38180a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80941111111111111111111111111111111111111111f8fbf8610380942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000002f8610308942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000030002d2010380c88301388083030d40808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00e1a0010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014",
                "0xd48ef7b3f3422020bebc450d5be1d502d64b51cece9a60d1e8e3b35741b92a10",
                "0x64c77e34a5d719f697a6af8861db67871bce473c134e2af225a7345f0685cccd",
            ),
            (
                "replace-committed",
                "06f9016901e38180a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80941111111111111111111111111111111111111111f8fbf8610380942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000001f8610308942222222222222222222222222222222222222222c4821f408080b842000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000030001d2010380c88301388083030d40808412345678e10280943333333333333333333333333333333333333333c48275308080830080ffce880de0b6b3a7640000843b9aca00e1a0010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014",
                "0x9d307b03eb9dd06358d46cf8fdfb9dd3bb3f97f70b87c722f8cb3677ad7c1a30",
                "0x2b4ab7bd6e8363cc689fc1c30bc4ed7fa104bd14423d6a07c1de6d8cf1b34801",
            ),
        ];
        for (name, raw, sig_hash, tx_hash) in vectors {
            let tx = Transaction::decode_canonical(&hex::decode(raw).unwrap()).unwrap();
            let Transaction::FrameTransaction(frame_tx) = &tx else {
                panic!("{name}: not a frame transaction");
            };
            assert_eq!(
                format!("{:#x}", frame_tx.compute_sig_hash()),
                sig_hash,
                "{name}"
            );
            assert_eq!(format!("{:#x}", tx.hash(&NativeCrypto)), tx_hash, "{name}");
        }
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
}
