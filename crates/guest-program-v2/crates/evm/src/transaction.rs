//! Transactions as `transactions.py` reads them: `decode_transaction`, the chain id of
//! `chain_id` and the sender of `recover_sender`.
//!
//! The type byte picks the dataclass, and `ethereum-rlp` 0.1.6 decodes it strictly, field by
//! field, with each field's width. Fee fields are `Uint` and decode at any width; whether a value
//! fits is for the checks that use it. A strict decode round-trips, so the encodings of the
//! fields before the signature, as they lie in the transaction, are exactly what the signing
//! hashes re-encode: the pre-image is hashed in place, behind a list header held inline.

use crypto::Crypto;
use primitives::rlp::{self, DecodeError, Decoder, Item};
use primitives::uint::Uint;
use primitives::{Address, B256, U256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxType {
    Legacy,
    AccessList,
    FeeMarket,
    Blob,
    SetCode,
}

impl TxType {
    /// The EIP-2718 type byte; a legacy transaction has none.
    pub fn type_byte(self) -> Option<u8> {
        match self {
            Self::Legacy => None,
            Self::AccessList => Some(1),
            Self::FeeMarket => Some(2),
            Self::Blob => Some(3),
            Self::SetCode => Some(4),
        }
    }

    /// `FeeMarketCapableTransaction`: a priority fee and a fee cap instead of a gas price.
    pub fn has_fee_market(self) -> bool {
        matches!(self, Self::FeeMarket | Self::Blob | Self::SetCode)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionError {
    /// No bytes: the payload check refuses these before any decode
    /// (`execution_engine/new_payload.py:execute_new_payload_request`).
    Empty,
    /// A first byte that is no transaction type and no RLP list, or `0xff`.
    UnknownType(u8),
    Rlp(DecodeError),
}

impl From<DecodeError> for TransactionError {
    fn from(error: DecodeError) -> Self {
        Self::Rlp(error)
    }
}

/// One decoded transaction; fields a type does not have are zero or empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transaction<'a> {
    pub tx_type: TxType,
    /// Typed transactions only: a legacy transaction's chain id comes from `v`.
    pub chain_id: Option<u64>,
    /// A `U64` in set-code transactions, a `U256` in the others.
    pub nonce: U256,
    /// `gas_price` in legacy and access-list transactions.
    pub max_priority_fee_per_gas: Uint<'a>,
    /// `gas_price` in legacy and access-list transactions.
    pub max_fee_per_gas: Uint<'a>,
    pub gas: Uint<'a>,
    /// `None` creates a contract; blob and set-code transactions always name a target.
    pub to: Option<Address>,
    pub value: U256,
    pub data: &'a [u8],
    /// `[[address, [slot, ...]], ...]`, every entry checked.
    pub access_list: CheckedList<'a>,
    pub max_fee_per_blob_gas: U256,
    /// `[hash, ...]` of 32-byte hashes, checked.
    pub blob_versioned_hashes: CheckedList<'a>,
    /// `[[chain_id, address, nonce, y_parity, r, s], ...]`, every entry checked.
    pub authorizations: CheckedList<'a>,
    /// `v` in legacy transactions, `y_parity` in the others.
    pub v: U256,
    pub r: U256,
    pub s: U256,
    /// The encodings of every field before the signature, as they lie in the transaction.
    pub unsigned: &'a [u8],
}

/// The payload of an RLP list whose items were all checked when the transaction decoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckedList<'a> {
    payload: &'a [u8],
    len: usize,
}

impl<'a> CheckedList<'a> {
    pub const EMPTY: Self = Self {
        payload: &[],
        len: 0,
    };

    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// The items of a list of 32-byte strings, in order.
    pub fn hashes(&self) -> impl Iterator<Item = &'a [u8; 32]> + use<'a> {
        let mut items = Decoder::new(self.payload);
        core::iter::from_fn(move || {
            if items.is_empty() {
                None
            } else {
                items.fixed_bytes::<32>().ok()
            }
        })
    }

    /// Item `index` of a list of 32-byte strings, found without reading the items before it:
    /// a checked 32-byte string is 33 bytes, its header 0xa0 and the string.
    pub fn hash_at(&self, index: usize) -> Option<&'a [u8; 32]> {
        if index >= self.len {
            return None;
        }
        let start = index.checked_mul(33)?.checked_add(1)?;
        self.payload
            .get(start..start.checked_add(32)?)?
            .try_into()
            .ok()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// One access-list entry: an address and its storage keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access<'a> {
    pub address: Address,
    /// `[slot, ...]` of 32-byte keys, checked.
    pub keys: CheckedList<'a>,
}

impl<'a> Access<'a> {
    pub fn keys(&self) -> impl Iterator<Item = B256> + use<'a> {
        let mut items = Decoder::new(self.keys.payload);
        core::iter::from_fn(move || {
            if items.is_empty() {
                None
            } else {
                items.fixed_bytes::<32>().ok().map(|key| B256(*key))
            }
        })
    }
}

/// One EIP-7702 authorization tuple (`fork_types.py:Authorization`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Authorization<'a> {
    pub chain_id: U256,
    pub address: Address,
    pub nonce: u64,
    pub y_parity: u8,
    pub r: U256,
    pub s: U256,
    /// The encodings of `chain_id`, `address` and `nonce`: the signed message's list items.
    pub unsigned: &'a [u8],
}

impl<'a> Transaction<'a> {
    /// The blob versioned hashes, in order; empty for every other type.
    pub fn blob_hashes(&self) -> impl Iterator<Item = &'a [u8; 32]> + use<'a> {
        self.blob_versioned_hashes.hashes()
    }

    /// The access-list entries, in order; empty for a legacy transaction.
    pub fn access_list(&self) -> impl Iterator<Item = Access<'a>> + use<'a> {
        let mut entries = Decoder::new(self.access_list.payload);
        core::iter::from_fn(move || {
            if entries.is_empty() {
                return None;
            }
            let mut entry = entries.list().ok()?;
            let address = Address(*entry.fixed_bytes::<20>().ok()?);
            let keys = entry.item().ok()?;
            let Item::List(payload) = keys else {
                return None;
            };
            let len = count_items(payload);
            Some(Access {
                address,
                keys: CheckedList { payload, len },
            })
        })
    }

    /// The authorization tuples, in order; empty for every type but set-code.
    pub fn authorization_list(&self) -> impl Iterator<Item = Authorization<'a>> + use<'a> {
        let mut entries = Decoder::new(self.authorizations.payload);
        core::iter::from_fn(move || {
            if entries.is_empty() {
                return None;
            }
            let mut entry = entries.list().ok()?;
            let all = entry.remaining();
            let chain_id = entry.u256().ok()?;
            let address = Address(*entry.fixed_bytes::<20>().ok()?);
            let nonce = entry.u64().ok()?;
            let unsigned = all.get(..all.len().saturating_sub(entry.remaining().len()))?;
            let y_parity = u8::try_from(entry.u64().ok()?).ok()?;
            let r = entry.u256().ok()?;
            let s = entry.u256().ok()?;
            Some(Authorization {
                chain_id,
                address,
                nonce,
                y_parity,
                r,
                s,
                unsigned,
            })
        })
    }
}

/// The items of a list payload that decoding already checked.
fn count_items(payload: &[u8]) -> usize {
    let mut items = Decoder::new(payload);
    let mut count = 0;
    while !items.is_empty() && items.skip().is_ok() {
        count += 1;
    }
    count
}

/// `decode_transaction(raw)`.
#[inline(never)]
pub fn decode_transaction(raw: &[u8]) -> Result<Transaction<'_>, TransactionError> {
    decode(raw)
}

/// The blob versioned hashes of `raw` (empty for every type but blob) when [`decode_transaction`]
/// accepts it, and its error when it does not: both run [`decode`], so they accept and refuse
/// the same bytes. The payload check only needs this much, so the fields it does not read are
/// never built.
pub fn decode_blob_hashes(raw: &[u8]) -> Result<CheckedList<'_>, TransactionError> {
    decode(raw).map(|tx| tx.blob_versioned_hashes)
}

/// The one decoder behind [`decode_transaction`] and [`decode_blob_hashes`], inlined into each so
/// a caller that drops fields does not build them; every check runs in both.
#[inline(always)]
fn decode(raw: &[u8]) -> Result<Transaction<'_>, TransactionError> {
    crypto::profile_scope!(TransactionDecode);
    let (&first, rest) = raw.split_first().ok_or(TransactionError::Empty)?;
    let (tx_type, encoded) = match first {
        1 => (TxType::AccessList, rest),
        2 => (TxType::FeeMarket, rest),
        3 => (TxType::Blob, rest),
        4 => (TxType::SetCode, rest),
        // A legacy transaction is the RLP list itself; the spec asserts `0xff` away.
        0xc0..=0xfe => (TxType::Legacy, raw),
        other => return Err(TransactionError::UnknownType(other)),
    };
    let mut outer = Decoder::new(encoded);
    let mut fields = outer.list()?;
    outer.finish()?;
    let all_fields = fields.remaining();
    let typed = tx_type != TxType::Legacy;
    let chain_id = if typed { Some(fields.u64()?) } else { None };
    let nonce = match tx_type {
        TxType::SetCode => U256::from_u64(fields.u64()?),
        _ => fields.u256()?,
    };
    let (max_priority_fee_per_gas, max_fee_per_gas) = match tx_type {
        TxType::Legacy | TxType::AccessList => {
            let gas_price = Uint::decode(&mut fields)?;
            (gas_price, gas_price)
        }
        _ => (Uint::decode(&mut fields)?, Uint::decode(&mut fields)?),
    };
    let gas = Uint::decode(&mut fields)?;
    let to = match tx_type {
        TxType::Blob | TxType::SetCode => Some(Address(*fields.fixed_bytes::<20>()?)),
        _ => destination(&mut fields)?,
    };
    let value = fields.u256()?;
    let data = fields.bytes()?;
    let access_list = if typed {
        access_list(&mut fields)?
    } else {
        CheckedList::default()
    };
    let (max_fee_per_blob_gas, blob_versioned_hashes) = if tx_type == TxType::Blob {
        (fields.u256()?, hashes(&mut fields)?)
    } else {
        (U256::ZERO, CheckedList::default())
    };
    let authorizations = if tx_type == TxType::SetCode {
        authorizations(&mut fields)?
    } else {
        CheckedList::default()
    };
    let unsigned = all_fields
        .get(..all_fields.len().saturating_sub(fields.remaining().len()))
        .ok_or(DecodeError::Truncated)?;
    let v = fields.u256()?;
    let r = fields.u256()?;
    let s = fields.u256()?;
    fields.finish()?;
    Ok(Transaction {
        tx_type,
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
        authorizations,
        v,
        r,
        s,
        unsigned,
    })
}

/// `to: Bytes0 | Address`: exactly one variant must match, so the empty string or 20 bytes.
#[inline(always)]
fn destination(fields: &mut Decoder<'_>) -> Result<Option<Address>, DecodeError> {
    let bytes = fields.bytes()?;
    if bytes.is_empty() {
        return Ok(None);
    }
    Address::from_slice(bytes)
        .map(Some)
        .ok_or(DecodeError::WrongLength)
}

#[inline(always)]
fn list_payload<'a>(fields: &mut Decoder<'a>) -> Result<&'a [u8], DecodeError> {
    match fields.item()? {
        Item::List(payload) => Ok(payload),
        Item::Bytes(_) => Err(DecodeError::ExpectedList),
    }
}

/// `Tuple[Access, ...]`, `Access = [account: Address, slots: Tuple[Bytes32, ...]]`.
#[inline(always)]
fn access_list<'a>(fields: &mut Decoder<'a>) -> Result<CheckedList<'a>, DecodeError> {
    let payload = list_payload(fields)?;
    let mut entries = Decoder::new(payload);
    let mut len = 0;
    while !entries.is_empty() {
        let mut entry = entries.list()?;
        entry.fixed_bytes::<20>()?;
        let mut slots = entry.list()?;
        while !slots.is_empty() {
            slots.fixed_bytes::<32>()?;
        }
        entry.finish()?;
        len += 1;
    }
    Ok(CheckedList { payload, len })
}

/// `Tuple[VersionedHash, ...]`.
fn hashes<'a>(fields: &mut Decoder<'a>) -> Result<CheckedList<'a>, DecodeError> {
    let payload = list_payload(fields)?;
    let mut items = Decoder::new(payload);
    let mut len = 0;
    while !items.is_empty() {
        items.fixed_bytes::<32>()?;
        len += 1;
    }
    Ok(CheckedList { payload, len })
}

/// `Tuple[Authorization, ...]`, `Authorization = [chain_id: U256, address: Address,
/// nonce: U64, y_parity: U8, r: U256, s: U256]` (`fork_types.py`).
fn authorizations<'a>(fields: &mut Decoder<'a>) -> Result<CheckedList<'a>, DecodeError> {
    let payload = list_payload(fields)?;
    let mut entries = Decoder::new(payload);
    let mut len = 0;
    while !entries.is_empty() {
        let mut entry = entries.list()?;
        entry.u256()?;
        entry.fixed_bytes::<20>()?;
        entry.u64()?;
        // A canonical integer of at most one byte is exactly a value below 256.
        if entry.u64()? > u64::from(u8::MAX) {
            return Err(DecodeError::IntegerTooWide);
        }
        entry.u256()?;
        entry.u256()?;
        entry.finish()?;
        len += 1;
    }
    Ok(CheckedList { payload, len })
}

/// `crypto/elliptic_curve.py:SECP256K1N`, the order of the curve.
pub const SECP256K1N: U256 = U256([
    0xbfd2_5e8c_d036_4141,
    0xbaae_dce6_af48_a03b,
    0xffff_ffff_ffff_fffe,
    0xffff_ffff_ffff_ffff,
]);

/// `SECP256K1N // 2`, the largest `s` a transaction or an authorization may carry.
pub const SECP256K1N_HALF: U256 = U256([
    0xdfe9_2f46_681b_20a0,
    0x5d57_6e73_57a4_501d,
    0xffff_ffff_ffff_ffff,
    0x7fff_ffff_ffff_ffff,
]);

/// The signature is invalid: `chain_id` and `recover_sender` raise `InvalidSignatureError`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSignature;

/// `chain_id(tx)`: a legacy transaction's from `v` (none for 27 and 28, `(v - 35) >> 1` from
/// 35 on), a typed one's field. A `v` below 35 other than 27 and 28 is an invalid signature, and
/// so is an EIP-155 chain id past `U64`, which the spec's `U64(...)` refuses.
pub fn chain_id(tx: &Transaction<'_>) -> Result<Option<u64>, InvalidSignature> {
    if tx.tx_type != TxType::Legacy {
        return Ok(tx.chain_id);
    }
    if tx.v == U256::from_u64(27) || tx.v == U256::from_u64(28) {
        return Ok(None);
    }
    let offset =
        tx.v.checked_sub(U256::from_u64(35))
            .ok_or(InvalidSignature)?;
    offset
        .shift_right(U256::ONE)
        .to_u64()
        .map(Some)
        .ok_or(InvalidSignature)
}

/// `0 < r < n` and `0 < s <= n / 2`: low `s` is required of transactions and authorizations
/// (the ECRECOVER precompile allows a high one, so the crypto layer leaves it to callers).
fn signature_in_range(r: &U256, s: &U256) -> bool {
    !r.is_zero() && *r < SECP256K1N && !s.is_zero() && *s <= SECP256K1N_HALF
}

fn signature_bytes(r: &U256, s: &U256) -> [u8; 64] {
    let mut signature = [0u8; 64];
    let (r_bytes, s_bytes) = signature.split_at_mut(32);
    r_bytes.copy_from_slice(&r.to_be_bytes());
    s_bytes.copy_from_slice(&s.to_be_bytes());
    signature
}

/// `recover_sender(tx)`: the address whose key signed the transaction's signing hash
/// (`signing_hash_pre155`, `_155`, `_2930`, `_1559`, `_4844`, `_7702`), or `None` where the
/// spec raises `InvalidSignatureError`. A legacy transaction's `v` must already have passed
/// [`chain_id`].
pub fn recover_sender<C: Crypto>(tx: &Transaction<'_>, crypto: &C) -> Option<Address> {
    crypto::profile_scope!(TransactionDecode);
    if !signature_in_range(&tx.r, &tx.s) {
        return None;
    }
    let header = |payload_len: usize| rlp::list_header(payload_len);
    let (recovery_id, hash) = match tx.tx_type.type_byte() {
        None => match chain_id(tx).ok()? {
            None => {
                let recovery_id = tx.v.wrapping_sub(U256::from_u64(27)).to_u64()?;
                let head = header(tx.unsigned.len());
                (
                    recovery_id,
                    crypto.keccak256_parts(&[head.as_slice(), tx.unsigned]),
                )
            }
            Some(chain_id) => {
                let recovery_id = tx.v.wrapping_sub(U256::from_u64(35)).0[0] & 1;
                let chain_id = rlp::encode_u64(chain_id);
                // `chain_id, Uint(0), Uint(0)` after the six fields.
                let zeros: &[u8] = &[0x80, 0x80];
                let head = header(tx.unsigned.len() + chain_id.as_slice().len() + zeros.len());
                (
                    recovery_id,
                    crypto.keccak256_parts(&[
                        head.as_slice(),
                        tx.unsigned,
                        chain_id.as_slice(),
                        zeros,
                    ]),
                )
            }
        },
        Some(type_byte) => {
            let recovery_id = tx.v.to_u64().filter(|parity| *parity <= 1)?;
            let head = header(tx.unsigned.len());
            (
                recovery_id,
                crypto.keccak256_parts(&[&[type_byte], head.as_slice(), tx.unsigned]),
            )
        }
    };
    let signature = signature_bytes(&tx.r, &tx.s);
    crypto.secp256k1_recover(&hash, &signature, u8::try_from(recovery_id).ok()?)
}

/// `vm/eoa_delegation.py:recover_authority`: the signer of `keccak256(0x05 ||
/// rlp([chain_id, address, nonce]))`, or `None` where the spec raises `InvalidSignatureError`.
pub fn recover_authority<C: Crypto>(
    authorization: &Authorization<'_>,
    crypto: &C,
) -> Option<Address> {
    crypto::profile_scope!(TransactionDecode);
    if authorization.y_parity > 1 || !signature_in_range(&authorization.r, &authorization.s) {
        return None;
    }
    let head = rlp::list_header(authorization.unsigned.len());
    let hash = crypto.keccak256_parts(&[&[0x05], head.as_slice(), authorization.unsigned]);
    let signature = signature_bytes(&authorization.r, &authorization.s);
    crypto.secp256k1_recover(&hash, &signature, authorization.y_parity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use primitives::hex;

    #[test]
    fn hash_at_reads_the_item_that_hashes_reads() {
        for count in [0usize, 1, 2, 6, 9] {
            let mut payload = Vec::new();
            for item in 0..count {
                let hash: Vec<u8> = (0..32u8).map(|byte| byte ^ item as u8).collect();
                primitives::rlp::write_bytes(&mut payload, &hash);
            }
            let mut encoded = Vec::new();
            primitives::rlp::write_list_header(&mut encoded, payload.len());
            encoded.extend_from_slice(&payload);
            let list = hashes(&mut Decoder::new(&encoded)).unwrap();
            assert_eq!(list.len(), count);
            for index in 0..count + 3 {
                let read = list.hashes().nth(index);
                assert_eq!(list.hash_at(index), read, "{count} {index}");
            }
            assert_eq!(list.hash_at(usize::MAX), None);
        }
    }

    /// Signed transactions of `tests@v21.0.0` state tests (`post.Amsterdam[*].txbytes`), all
    /// sent by the fixtures' `transaction.sender`.
    const SENDER: &str = "f6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff";
    const SIGNED: [(&str, &str); 6] = [
        (
            "legacy, unprotected (eip7976 test_eip_7976 type_0_unprotected)",
            "f85f800a823ad894c0f6dc9e5836f54caadbf59cc69346c508e1992b80001ba09d0a6bd98ac5d46503edd\
             dcc5496aca6ebadc3a32be5b7cdab71ac0f5840b72ca02ae4e0603bef4f3d52ff1d4739afc3cd755ab0\
             6736d3da1a99de2481cfb0820e",
        ),
        (
            "legacy, EIP-155 (test_recipient_new_account_refilled_on_dispatch_halt_with_reservoir)",
            "f861800a8401039080940000000000000000000000000000000000000008010026a036ac30f1b8de2e8d\
             199a18010fc0de232d14649d02e667f66238d3f5a82109e2a06ffe01fd1fbf74c297d1dab889d3a06c87\
             3e9f4d72614d2ddd428de7c05cf3ff",
        ),
        (
            "access list (test_intrinsic_decomposition_across_tx_types tx_type_1)",
            "01f86101800a82520894f36afef4dcb45e52f80cb039335952f77cec89600180c001a0eb0e841c47f5ea\
             439262342842b25c0e8163ef8e547693ece5eac3236e8a43b0a002dfafe5c1fbbd7c939e8f0abb0b1b5a\
             a374a6abbed4574bde94cbe1c651aeab",
        ),
        (
            "fee market (tx_type_2)",
            "02f8620180800782520894f36afef4dcb45e52f80cb039335952f77cec89600180c001a0494e5d1866ce\
             c90a74d35f1a1434f114567e4a3474abc0743f2b79e0dbb11c87a00ea6d48074d11f94cecb1dde95fec6\
             a57b1f4fdbd6c360f211084e420934220e",
        ),
        (
            "blob (tx_type_3)",
            "03f8850180800782520894f36afef4dcb45e52f80cb039335952f77cec89600180c001e1a00100000000\
             00000000000000000000000000000000000000000000000000000180a0149b02641431e8ab11447f0707\
             4fa6ba3a75a60d221449b0413142076da5d781a0722c7f0680b30968fbdc6d9658540657d85906f0e6cb\
             249b2c256de70c26feb5",
        ),
        (
            "set code (test_account_write_authority_is_recipient non-zero_value)",
            "04f8c101808007830105be94ffc67f2969f9d462fd69c1d08c291c85e3cc6f510180c0f85cf85a809437\
             f536464af59c8d7358cae965f92cbeadd58dcb8080a098fdfb9ec8c8c8623b69ddab7200807c162d96f3\
             aea8bbc90efde835d3124b45a016c9583c90239b89125630a90c376019ee41b115a9f1a06f1da9f9cbb0\
             7a5d9080a08a010c9f3cddefbef1b7831e76506d634524dd5e494d4a777a9514d4e46d62fba038ed6b80\
             1db29c32e8a07874bf2b70889a0a3c92912bdf020eb65606ceab7591",
        ),
    ];

    fn sender() -> Address {
        Address::from_slice(&hex::decode(SENDER).unwrap()).unwrap()
    }

    fn signed(index: usize) -> Vec<u8> {
        hex::decode(SIGNED[index].1).unwrap()
    }

    #[test]
    fn every_type_recovers_the_fixture_sender() {
        for (index, (name, _)) in SIGNED.iter().enumerate() {
            let raw = signed(index);
            let tx = decode_transaction(&raw).unwrap();
            assert_eq!(recover_sender(&tx, &HostCrypto), Some(sender()), "{name}");
        }
    }

    #[test]
    fn the_unsigned_fields_are_the_encodings_before_the_signature() {
        // Legacy: after the two-byte list header, up to `v` (0x1b), `r` and `s`.
        let raw = signed(0);
        let tx = decode_transaction(&raw).unwrap();
        assert_eq!(tx.unsigned, &raw[2..raw.len() - 1 - 2 * 33]);
        // Typed: after the type byte and the list header, up to `y_parity`, `r` and `s`.
        let raw = signed(3);
        let tx = decode_transaction(&raw).unwrap();
        assert_eq!(tx.unsigned, &raw[3..raw.len() - 1 - 2 * 33]);
    }

    #[test]
    fn chain_ids_come_from_v_or_the_field() {
        let unprotected = signed(0);
        let unprotected = decode_transaction(&unprotected).unwrap();
        assert_eq!(chain_id(&unprotected), Ok(None));
        let protected = signed(1);
        let protected = decode_transaction(&protected).unwrap();
        // v = 0x26 = 38: (38 - 35) >> 1.
        assert_eq!(chain_id(&protected), Ok(Some(1)));
        let typed = signed(2);
        assert_eq!(chain_id(&decode_transaction(&typed).unwrap()), Ok(Some(1)));
        // Below 35 and not 27 or 28; and an EIP-155 chain id past U64.
        for v in [U256::ZERO, U256::from_u64(29), U256::from_u64(34)] {
            let tx = Transaction { v, ..unprotected };
            assert_eq!(chain_id(&tx), Err(InvalidSignature), "{v:?}");
        }
        let wide = U256::from_u64(35).wrapping_add(U256([0, 2, 0, 0]));
        assert_eq!(
            chain_id(&Transaction {
                v: wide,
                ..unprotected
            }),
            Err(InvalidSignature)
        );
    }

    #[test]
    fn a_high_s_is_refused_though_it_recovers() {
        assert_eq!(SECP256K1N_HALF, SECP256K1N.shift_right(U256::ONE));
        for index in [0, 3] {
            let raw = signed(index);
            let tx = decode_transaction(&raw).unwrap();
            // (r, n - s) with the other parity signs the same hash with the same key.
            let high_s = SECP256K1N.wrapping_sub(tx.s);
            let flipped = if tx.tx_type == TxType::Legacy {
                U256::from_u64(27 + 28).wrapping_sub(tx.v)
            } else {
                U256::ONE.wrapping_sub(tx.v)
            };
            let malleated = Transaction {
                s: high_s,
                v: flipped,
                ..tx
            };
            let digest = crypto_signing_hash(&tx);
            let recovery_id = if tx.tx_type == TxType::Legacy {
                flipped.0[0] - 27
            } else {
                flipped.0[0]
            };
            assert_eq!(
                HostCrypto.secp256k1_recover(
                    &digest,
                    &signature_bytes(&tx.r, &high_s),
                    recovery_id as u8
                ),
                Some(sender()),
                "the curve accepts the malleated signature"
            );
            assert_eq!(recover_sender(&malleated, &HostCrypto), None);
            // The boundary itself is low.
            assert!(signature_in_range(&tx.r, &SECP256K1N_HALF));
            assert!(!signature_in_range(
                &tx.r,
                &SECP256K1N_HALF.wrapping_add(U256::ONE)
            ));
        }
    }

    /// The signing hash of the two test transactions without a chain id in `v`.
    fn crypto_signing_hash(tx: &Transaction<'_>) -> B256 {
        let head = rlp::list_header(tx.unsigned.len());
        match tx.tx_type.type_byte() {
            None => HostCrypto.keccak256_parts(&[head.as_slice(), tx.unsigned]),
            Some(byte) => HostCrypto.keccak256_parts(&[&[byte], head.as_slice(), tx.unsigned]),
        }
    }

    #[test]
    fn signatures_out_of_range_are_refused() {
        let raw = signed(3);
        let tx = decode_transaction(&raw).unwrap();
        for (r, s, v) in [
            (U256::ZERO, tx.s, tx.v),
            (SECP256K1N, tx.s, tx.v),
            (tx.r, U256::ZERO, tx.v),
            (tx.r, tx.s, U256::from_u64(2)),
        ] {
            assert_eq!(
                recover_sender(&Transaction { r, s, v, ..tx }, &HostCrypto),
                None
            );
        }
    }

    #[test]
    fn the_authority_is_the_fixture_signer() {
        let raw = signed(5);
        let tx = decode_transaction(&raw).unwrap();
        let authorizations: Vec<Authorization<'_>> = tx.authorization_list().collect();
        assert_eq!(authorizations.len(), 1);
        let authorization = authorizations[0];
        assert_eq!(authorization.chain_id, U256::ZERO);
        assert_eq!(authorization.nonce, 0);
        assert_eq!(authorization.y_parity, 0);
        // `signer` of the fixture's authorization list.
        let signer = hex::decode("ffc67f2969f9d462fd69c1d08c291c85e3cc6f51").unwrap();
        assert_eq!(
            recover_authority(&authorization, &HostCrypto),
            Address::from_slice(&signer)
        );
        let high_s = Authorization {
            s: SECP256K1N.wrapping_sub(authorization.s),
            y_parity: 1,
            ..authorization
        };
        assert_eq!(recover_authority(&high_s, &HostCrypto), None);
        let bad_parity = Authorization {
            y_parity: 2,
            ..authorization
        };
        assert_eq!(recover_authority(&bad_parity, &HostCrypto), None);
    }

    #[test]
    fn access_lists_iterate_their_addresses_and_keys() {
        // [[0x01.., [0x11.., 0x22..]], [0x01.., []]] from the decoder's own vectors.
        let raw = hex::decode(
            "01f89601010a825208940102030405060708090a0b0c0d0e0f101112131405820102f872f859940102\
             030405060708090a0b0c0d0e0f1011121314f842a0111111111111111111111111111111111111111111\
             1111111111111111111111a022222222222222222222222222222222222222222222222222222222222222\
             22d6940102030405060708090a0b0c0d0e0f1011121314c0010102",
        )
        .unwrap();
        let tx = decode_transaction(&raw).unwrap();
        let entries: Vec<(Address, Vec<B256>)> = tx
            .access_list()
            .map(|access| (access.address, access.keys().collect()))
            .collect();
        let address = Address([
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
        ]);
        assert_eq!(
            entries,
            vec![
                (address, vec![B256([0x11; 32]), B256([0x22; 32])]),
                (address, vec![])
            ]
        );
        assert_eq!(
            tx.access_list()
                .map(|access| access.keys.len())
                .sum::<usize>(),
            2
        );
    }

    /// A xorshift generator, so the differential below is the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    /// An integer field of 0 to 33 digits: mostly canonical, sometimes with a leading zero.
    fn integer(rng: &mut Rng, out: &mut Vec<u8>, max_digits: usize) {
        let len = rng.below(max_digits + 2);
        let mut digits = rng.bytes(len);
        if let Some(first) = digits.first_mut()
            && *first == 0
            && rng.below(4) != 0
        {
            *first = 1;
        }
        rlp::write_bytes(out, &digits);
    }

    fn list(out: &mut Vec<u8>, payload: &[u8]) {
        rlp::write_list_header(out, payload.len());
        out.extend_from_slice(payload);
    }

    /// `[address, [key, ...]]` entries, or `[chain_id, address, nonce, y_parity, r, s]` tuples
    /// for a set-code list; each item's width is drawn so some are off by one.
    fn entries(rng: &mut Rng, out: &mut Vec<u8>, set_code: bool) {
        let mut payload = Vec::new();
        for _ in 0..rng.below(3) {
            let mut entry = Vec::new();
            if set_code {
                integer(rng, &mut entry, 32);
            }
            let width = [20, 20, 20, 19, 21][rng.below(5)];
            rlp::write_bytes(&mut entry, &rng.bytes(width));
            if set_code {
                integer(rng, &mut entry, 8);
                integer(rng, &mut entry, 1);
                integer(rng, &mut entry, 32);
                integer(rng, &mut entry, 32);
            } else {
                let mut keys = Vec::new();
                for _ in 0..rng.below(3) {
                    let width = [32, 32, 32, 31, 33][rng.below(5)];
                    rlp::write_bytes(&mut keys, &rng.bytes(width));
                }
                list(&mut entry, &keys);
            }
            list(&mut payload, &entry);
        }
        list(out, &payload);
    }

    /// A transaction of a random type whose fields are mostly well formed.
    fn random_transaction(rng: &mut Rng) -> Vec<u8> {
        let type_byte = rng.below(5) as u8;
        let mut fields = Vec::new();
        if type_byte != 0 {
            integer(rng, &mut fields, 8);
        }
        integer(rng, &mut fields, if type_byte == 4 { 8 } else { 32 });
        integer(rng, &mut fields, 32);
        if type_byte >= 2 {
            integer(rng, &mut fields, 32);
        }
        integer(rng, &mut fields, 32);
        let to = match (type_byte, rng.below(4)) {
            (0..=2, 0) => 0,
            (_, 3) => 19,
            _ => 20,
        };
        rlp::write_bytes(&mut fields, &rng.bytes(to));
        integer(rng, &mut fields, 32);
        let data_len = rng.below(70);
        rlp::write_bytes(&mut fields, &rng.bytes(data_len));
        if type_byte != 0 {
            entries(rng, &mut fields, false);
        }
        if type_byte == 3 {
            integer(rng, &mut fields, 32);
            let mut hashes = Vec::new();
            for _ in 0..rng.below(4) {
                let width = [32, 32, 32, 31][rng.below(4)];
                rlp::write_bytes(&mut hashes, &rng.bytes(width));
            }
            list(&mut fields, &hashes);
        }
        if type_byte == 4 {
            entries(rng, &mut fields, true);
        }
        integer(rng, &mut fields, if type_byte == 0 { 32 } else { 1 });
        integer(rng, &mut fields, 32);
        integer(rng, &mut fields, 32);
        let mut raw = Vec::new();
        if type_byte != 0 {
            raw.push(type_byte);
        }
        list(&mut raw, &fields);
        raw
    }

    /// One random edit: a byte changed, inserted or removed, the input cut short or extended,
    /// or a field count changed by a trailing item.
    fn mutate(rng: &mut Rng, raw: &mut Vec<u8>) {
        if raw.is_empty() {
            return;
        }
        let at = rng.below(raw.len());
        match rng.below(6) {
            0 => raw[at] = rng.next() as u8,
            1 => raw[at] = raw[at].wrapping_add(1),
            2 => raw.insert(at, [0x00, 0x80, 0x81, 0xc0][rng.below(4)]),
            3 => {
                raw.remove(at);
            }
            4 => raw.truncate(at),
            _ => raw.push(rng.next() as u8),
        }
    }

    #[test]
    fn the_blob_hash_pass_decides_every_input_as_decode_transaction_does() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut accepted, mut refused, mut with_hashes) = (0, 0, 0);
        for round in 0..200_000 {
            let mut raw = random_transaction(&mut rng);
            for _ in 0..round % 3 {
                mutate(&mut rng, &mut raw);
            }
            let full = decode_transaction(&raw).map(|tx| tx.blob_versioned_hashes);
            assert_eq!(decode_blob_hashes(&raw), full, "{}", hex::encode(&raw));
            match full {
                Ok(hashes) => {
                    accepted += 1;
                    with_hashes += usize::from(!hashes.is_empty());
                }
                Err(_) => refused += 1,
            }
        }
        // The generator reaches both verdicts, and blob lists that are not empty.
        assert!(accepted > 20_000 && refused > 20_000 && with_hashes > 1_000);
    }
}
