#![forbid(unsafe_code)]

use std::fmt;

use ethrex_common::{Address, H256, U256};
use ethrex_crypto::keccak::keccak_hash;
use hmac::{Hmac, Mac};
use k256::ecdsa::SigningKey;
use k256::elliptic_curve::ops::Reduce;
use k256::{Scalar, U256 as K256U256};
use sha2::Sha512;
use zeroize::Zeroize;

use crate::error::ForkError;

/// Default mnemonic matching Hardhat and Foundry Anvil bit-for-bit.
pub const DEFAULT_MNEMONIC: &str = "test test test test test test test test test test test junk";

/// Standard Ethereum BIP-44 derivation prefix (`m/44'/60'/0'/0/{index}`).
pub const DEFAULT_DERIVATION_PATH_PREFIX: &str = "m/44'/60'/0'/0/";

/// Maximum nesting depth for EIP-712 struct/array hashing (prevents stack-overflow DoS).
const MAX_EIP712_DEPTH: usize = 32;
/// Maximum elements per EIP-712 array (prevents memory/CPU amplification DoS).
const MAX_EIP712_ARRAY_LEN: usize = 10_000;
/// Maximum number of type definitions or fields per EIP-712 struct.
const MAX_EIP712_TYPES: usize = 256;
const MAX_EIP712_FIELDS_PER_TYPE: usize = 256;
/// Maximum dev accounts allowed to be derived on startup.
pub const MAX_DEV_ACCOUNTS: usize = 10_000;

/// A derived local development account (NEVER exposed in production `ethrex` node).
///
/// Implements redacting `Debug` and zeroizes `private_key` memory on drop.
#[derive(Clone)]
pub struct DevAccount {
    pub address: Address,
    pub private_key: [u8; 32],
}

impl fmt::Debug for DevAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DevAccount")
            .field("address", &self.address)
            .field("private_key", &"[REDACTED]")
            .finish()
    }
}

impl Drop for DevAccount {
    fn drop(&mut self) {
        self.private_key.zeroize();
    }
}

impl DevAccount {
    pub fn from_private_key(private_key: [u8; 32]) -> Result<Self, ForkError> {
        let sk = SigningKey::from_bytes((&private_key).into())
            .map_err(|e| ForkError::InvalidParams(format!("invalid secp256k1 key: {e}")))?;
        let vk = sk.verifying_key();
        let uncompressed = vk.to_encoded_point(false);
        let pubkey_bytes = &uncompressed.as_bytes()[1..]; // 64 bytes (X || Y)
        let hash = keccak_hash(pubkey_bytes);
        let address = Address::from_slice(&hash[12..]);
        Ok(Self {
            address,
            private_key,
        })
    }

    /// Sign a 32-byte prehashed digest returning `(r, s, recovery_id_0_or_1)`.
    pub fn sign_prehash(&self, digest: H256) -> Result<(U256, U256, u8), ForkError> {
        let sk = SigningKey::from_bytes((&self.private_key).into())
            .map_err(|e| ForkError::Internal(format!("signing key error: {e}")))?;
        let (sig, recid) = sk
            .sign_prehash_recoverable(digest.as_bytes())
            .map_err(|e| ForkError::Internal(format!("ecdsa sign error: {e}")))?;
        let raw = sig.to_bytes();
        let r = U256::from_big_endian(&raw[..32]);
        let s = U256::from_big_endian(&raw[32..64]);
        Ok((r, s, recid.to_byte() & 1))
    }

    /// EIP-191 `personal_sign` / `eth_sign` returning 65-byte `r || s || (27 + v)`.
    pub fn sign_eth_message(&self, message: &[u8]) -> Result<[u8; 65], ForkError> {
        let prefix = format!("\x19Ethereum Signed Message:\n{}", message.len());
        let mut buf = Vec::with_capacity(prefix.len() + message.len());
        buf.extend_from_slice(prefix.as_bytes());
        buf.extend_from_slice(message);
        let digest = H256(keccak_hash(&buf));
        let (r, s, v) = self.sign_prehash(digest)?;
        let mut out = [0u8; 65];
        out[..32].copy_from_slice(&r.to_big_endian());
        out[32..64].copy_from_slice(&s.to_big_endian());
        out[64] = 27 + v;
        Ok(out)
    }

    /// EIP-712 `eth_signTypedData_v4` structured data signing returning 65-byte `r || s || (27 + v)`.
    pub fn sign_typed_data_v4(
        &self,
        typed_data: &serde_json::Value,
    ) -> Result<[u8; 65], ForkError> {
        let digest = eip712_hash_typed_data(typed_data)?;
        let (r, s, v) = self.sign_prehash(digest)?;
        let mut out = [0u8; 65];
        out[..32].copy_from_slice(&r.to_big_endian());
        out[32..64].copy_from_slice(&s.to_big_endian());
        out[64] = 27 + v;
        Ok(out)
    }

    pub fn private_key_hex(&self) -> String {
        format!("0x{}", hex::encode(self.private_key))
    }
}

/// Derive `count` Ethereum accounts from a BIP-39 mnemonic via PBKDF2-HMAC-SHA512 + BIP-32.
///
/// Zeroizes all intermediate seed/key/chain-code buffers before returning.
pub fn derive_dev_accounts(
    mnemonic: &str,
    passphrase: &str,
    derivation_prefix: &str,
    count: usize,
) -> Result<Vec<DevAccount>, ForkError> {
    if count > MAX_DEV_ACCOUNTS {
        return Err(ForkError::ResourceLimit(format!(
            "requested {count} dev accounts exceeds maximum {MAX_DEV_ACCOUNTS}"
        )));
    }
    let mut salt = format!("mnemonic{passphrase}");
    let mut seed = [0u8; 64];
    pbkdf2::pbkdf2::<Hmac<Sha512>>(mnemonic.as_bytes(), salt.as_bytes(), 2048, &mut seed);
    salt.zeroize();

    let (mut base_key, mut base_chain) = bip32_master_from_seed(&seed)?;
    seed.zeroize();

    let base_indices = parse_derivation_prefix(derivation_prefix)?;
    for child in base_indices {
        let (next_key, next_chain) = bip32_derive_child(&base_key, &base_chain, child)?;
        base_key.zeroize();
        base_chain.zeroize();
        base_key = next_key;
        base_chain = next_chain;
    }

    let mut accounts = Vec::with_capacity(count);
    for i in 0..count {
        let idx = u32::try_from(i)
            .map_err(|_| ForkError::InvalidParams("account index overflow".into()))?;
        let (mut child_key, mut child_chain) = bip32_derive_child(&base_key, &base_chain, idx)?;
        child_chain.zeroize();
        let acct = DevAccount::from_private_key(child_key)?;
        child_key.zeroize();
        accounts.push(acct);
    }
    base_key.zeroize();
    base_chain.zeroize();
    Ok(accounts)
}

fn bip32_master_from_seed(seed: &[u8; 64]) -> Result<([u8; 32], [u8; 32]), ForkError> {
    type HmacSha512 = Hmac<Sha512>;
    let mut mac = HmacSha512::new_from_slice(b"Bitcoin seed")
        .map_err(|e| ForkError::Internal(format!("hmac init: {e}")))?;
    mac.update(seed);
    let mut out = mac.finalize().into_bytes();
    let mut key = [0u8; 32];
    let mut chain = [0u8; 32];
    key.copy_from_slice(&out[..32]);
    chain.copy_from_slice(&out[32..64]);
    out.as_mut_slice().zeroize();
    Ok((key, chain))
}

fn bip32_derive_child(
    parent_key: &[u8; 32],
    parent_chain: &[u8; 32],
    index: u32,
) -> Result<([u8; 32], [u8; 32]), ForkError> {
    type HmacSha512 = Hmac<Sha512>;
    let mut mac = HmacSha512::new_from_slice(parent_chain)
        .map_err(|e| ForkError::Internal(format!("hmac init: {e}")))?;

    if index & 0x8000_0000 != 0 {
        mac.update(&[0u8]);
        mac.update(parent_key);
    } else {
        let sk = SigningKey::from_bytes(parent_key.into())
            .map_err(|e| ForkError::Internal(format!("invalid parent key: {e}")))?;
        let compressed = sk.verifying_key().to_encoded_point(true);
        mac.update(compressed.as_bytes());
    }
    mac.update(&index.to_be_bytes());

    let mut out = mac.finalize().into_bytes();
    let il = K256U256::from_be_slice(&out[..32]);
    let parent_scalar = <Scalar as Reduce<K256U256>>::reduce(K256U256::from_be_slice(parent_key));
    let il_scalar = <Scalar as Reduce<K256U256>>::reduce(il);
    let child_scalar = parent_scalar + il_scalar;
    if bool::from(child_scalar.is_zero()) {
        out.as_mut_slice().zeroize();
        return Err(ForkError::Internal("degenerate BIP-32 child key".into()));
    }

    let child_bytes = child_scalar.to_bytes();
    let mut child_key = [0u8; 32];
    let mut child_chain = [0u8; 32];
    child_key.copy_from_slice(&child_bytes);
    child_chain.copy_from_slice(&out[32..64]);
    out.as_mut_slice().zeroize();
    Ok((child_key, child_chain))
}

fn parse_derivation_prefix(prefix: &str) -> Result<Vec<u32>, ForkError> {
    let trimmed = prefix.trim().trim_end_matches('/');
    let mut out = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "m" || part == "M" {
            continue;
        }
        let hardened = part.ends_with('\'') || part.ends_with('h') || part.ends_with('H');
        let num_str = if hardened {
            &part[..part.len() - 1]
        } else {
            part
        };
        let n: u32 = num_str
            .parse()
            .map_err(|_| ForkError::InvalidParams(format!("invalid derivation segment: {part}")))?;
        if hardened {
            out.push(n | 0x8000_0000);
        } else {
            out.push(n);
        }
    }
    Ok(out)
}

/// Compute the EIP-712 signing digest (`keccak256("\x19\x01" || domainSeparator || messageHash)`).
pub fn eip712_hash_typed_data(typed_data: &serde_json::Value) -> Result<H256, ForkError> {
    let types = typed_data
        .get("types")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ForkError::InvalidParams("EIP-712 missing 'types' object".into()))?;
    if types.len() > MAX_EIP712_TYPES {
        return Err(ForkError::ResourceLimit(format!(
            "EIP-712 types count {} exceeds limit {MAX_EIP712_TYPES}",
            types.len()
        )));
    }
    for (tname, tval) in types {
        if let Some(arr) = tval.as_array()
            && arr.len() > MAX_EIP712_FIELDS_PER_TYPE
        {
            return Err(ForkError::ResourceLimit(format!(
                "EIP-712 type '{tname}' field count {} exceeds limit {MAX_EIP712_FIELDS_PER_TYPE}",
                arr.len()
            )));
        }
    }
    let primary_type = typed_data
        .get("primaryType")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ForkError::InvalidParams("EIP-712 missing 'primaryType'".into()))?;
    let domain = typed_data
        .get("domain")
        .ok_or_else(|| ForkError::InvalidParams("EIP-712 missing 'domain'".into()))?;
    let message = typed_data
        .get("message")
        .ok_or_else(|| ForkError::InvalidParams("EIP-712 missing 'message'".into()))?;

    let mut active = Vec::new();
    let domain_sep = eip712_hash_struct("EIP712Domain", domain, types, 0, &mut active)?;
    let msg_hash = if primary_type == "EIP712Domain" {
        domain_sep
    } else {
        active.clear();
        eip712_hash_struct(primary_type, message, types, 0, &mut active)?
    };

    let mut payload = [0u8; 66];
    payload[0] = 0x19;
    payload[1] = 0x01;
    payload[2..34].copy_from_slice(domain_sep.as_bytes());
    payload[34..66].copy_from_slice(msg_hash.as_bytes());
    Ok(H256(keccak_hash(payload)))
}

fn eip712_encode_type(
    primary: &str,
    types: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, ForkError> {
    use std::collections::BTreeSet;
    let mut deps: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![primary.to_string()];
    while let Some(cur) = stack.pop() {
        let Some(fields) = types.get(&cur).and_then(|v| v.as_array()) else {
            continue;
        };
        for f in fields {
            if let Some(ft) = f.get("type").and_then(|v| v.as_str()) {
                let base = ft.split('[').next().unwrap_or(ft);
                if base != primary && types.contains_key(base) && deps.insert(base.to_string()) {
                    stack.push(base.to_string());
                }
            }
        }
    }

    let mut out = String::new();
    let mut order = Vec::with_capacity(1 + deps.len());
    order.push(primary.to_string());
    order.extend(deps);

    for name in order {
        let fields = types
            .get(&name)
            .and_then(|v| v.as_array())
            .ok_or_else(|| ForkError::InvalidParams(format!("EIP-712 unknown type '{name}'")))?;
        out.push_str(&name);
        out.push('(');
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let ft = f
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ForkError::InvalidParams("EIP-712 field missing 'type'".into()))?;
            let fnm = f
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ForkError::InvalidParams("EIP-712 field missing 'name'".into()))?;
            out.push_str(ft);
            out.push(' ');
            out.push_str(fnm);
        }
        out.push(')');
    }
    Ok(out)
}

fn eip712_hash_struct<'a>(
    type_name: &'a str,
    data: &serde_json::Value,
    types: &'a serde_json::Map<String, serde_json::Value>,
    depth: usize,
    active_types: &mut Vec<&'a str>,
) -> Result<H256, ForkError> {
    if depth >= MAX_EIP712_DEPTH {
        return Err(ForkError::ResourceLimit(format!(
            "EIP-712 nesting depth exceeds limit {MAX_EIP712_DEPTH}"
        )));
    }
    if active_types.contains(&type_name) {
        return Err(ForkError::InvalidParams(format!(
            "cyclic EIP-712 struct type definition involving '{type_name}'"
        )));
    }
    active_types.push(type_name);

    let res =
        (|| {
            let encoded_type = eip712_encode_type(type_name, types)?;
            let type_hash = keccak_hash(encoded_type.as_bytes());
            let fields = types
                .get(type_name)
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    ForkError::InvalidParams(format!("EIP-712 unknown struct '{type_name}'"))
                })?;

            let mut buf = Vec::with_capacity(32 * (1 + fields.len()));
            buf.extend_from_slice(&type_hash);
            for f in fields {
                let ft = f.get("type").and_then(|v| v.as_str()).ok_or_else(|| {
                    ForkError::InvalidParams("EIP-712 field missing 'type'".into())
                })?;
                let fnm = f.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
                    ForkError::InvalidParams("EIP-712 field missing 'name'".into())
                })?;
                let val = data.get(fnm).unwrap_or(&serde_json::Value::Null);
                let word = eip712_encode_value(ft, val, types, depth + 1, active_types)?;
                buf.extend_from_slice(&word);
            }
            Ok(H256(keccak_hash(&buf)))
        })();

    active_types.pop();
    res
}

fn eip712_encode_value<'a>(
    ty: &'a str,
    val: &serde_json::Value,
    types: &'a serde_json::Map<String, serde_json::Value>,
    depth: usize,
    active_types: &mut Vec<&'a str>,
) -> Result<[u8; 32], ForkError> {
    if depth >= MAX_EIP712_DEPTH {
        return Err(ForkError::ResourceLimit(format!(
            "EIP-712 nesting depth exceeds limit {MAX_EIP712_DEPTH}"
        )));
    }

    // Array types: T[] or T[N]
    if let Some(bracket) = ty.rfind('[') {
        let close = ty
            .ends_with(']')
            .then_some(ty.len() - 1)
            .filter(|&end| end > bracket)
            .ok_or_else(|| {
                ForkError::InvalidParams(format!("malformed EIP-712 array type '{ty}'"))
            })?;
        let len_spec = &ty[bracket + 1..close];
        let elem_ty = &ty[..bracket];
        let arr = val.as_array().ok_or_else(|| {
            ForkError::InvalidParams(format!("EIP-712 expected array for '{ty}'"))
        })?;
        if arr.len() > MAX_EIP712_ARRAY_LEN {
            return Err(ForkError::ResourceLimit(format!(
                "EIP-712 array length {} exceeds limit {MAX_EIP712_ARRAY_LEN}",
                arr.len()
            )));
        }
        if !len_spec.is_empty() {
            let expected_len: usize = len_spec.parse().map_err(|_| {
                ForkError::InvalidParams(format!("invalid EIP-712 fixed array length in '{ty}'"))
            })?;
            if arr.len() != expected_len {
                return Err(ForkError::InvalidParams(format!(
                    "EIP-712 fixed array '{ty}' expected {expected_len} elements, got {}",
                    arr.len()
                )));
            }
        }
        let mut concat = Vec::with_capacity(arr.len() * 32);
        for item in arr {
            concat.extend_from_slice(&eip712_encode_value(
                elem_ty,
                item,
                types,
                depth + 1,
                active_types,
            )?);
        }
        return Ok(keccak_hash(&concat));
    }

    if let Some((canonical_key, _)) = types.get_key_value(ty) {
        return Ok(eip712_hash_struct(canonical_key, val, types, depth + 1, active_types)?.0);
    }

    match ty {
        "string" => {
            let s = val.as_str().unwrap_or("");
            Ok(keccak_hash(s.as_bytes()))
        }
        "bytes" => {
            let b = match val.as_str() {
                Some(s) => crate::backend::parse_hex_bytes(s)?,
                None => bytes::Bytes::new(),
            };
            Ok(keccak_hash(&b))
        }
        "bool" => {
            let b = val.as_bool().unwrap_or(false);
            let mut w = [0u8; 32];
            if b {
                w[31] = 1;
            }
            Ok(w)
        }
        "address" => {
            let s = val
                .as_str()
                .ok_or_else(|| ForkError::InvalidParams("EIP-712 address must be string".into()))?;
            let addr = crate::backend::parse_hex_address(s)?;
            let mut w = [0u8; 32];
            w[12..32].copy_from_slice(addr.as_bytes());
            Ok(w)
        }
        t if t.starts_with("bytes") => {
            let n: usize = t[5..]
                .parse()
                .map_err(|_| ForkError::InvalidParams(format!("invalid EIP-712 type '{t}'")))?;
            if n == 0 || n > 32 {
                return Err(ForkError::InvalidParams(format!(
                    "invalid EIP-712 type '{t}'"
                )));
            }
            let b = match val.as_str() {
                Some(s) => crate::backend::parse_hex_bytes(s)?,
                None => bytes::Bytes::new(),
            };
            if b.len() > n {
                return Err(ForkError::InvalidParams(format!(
                    "EIP-712 '{t}' value has {} bytes (max {n})",
                    b.len()
                )));
            }
            let mut w = [0u8; 32];
            w[..b.len()].copy_from_slice(&b);
            Ok(w)
        }
        t if t.starts_with("uint") || t.starts_with("int") => {
            let (is_signed, bits_str) = if let Some(rest) = t.strip_prefix("uint") {
                (false, rest)
            } else {
                (true, &t[3..])
            };
            let bits: u32 = if bits_str.is_empty() {
                256
            } else {
                bits_str
                    .parse()
                    .map_err(|_| ForkError::InvalidParams(format!("invalid EIP-712 type '{t}'")))?
            };
            if bits == 0 || bits > 256 || bits % 8 != 0 {
                return Err(ForkError::InvalidParams(format!(
                    "invalid EIP-712 integer width '{t}'"
                )));
            }
            let u = match val {
                serde_json::Value::Number(num) => {
                    if let Some(u) = num.as_u64() {
                        let v = U256::from(u);
                        if !is_signed && bits < 256 && v >= (U256::one() << bits) {
                            return Err(ForkError::InvalidParams(format!(
                                "EIP-712 '{t}' value {u} overflows {bits}-bit unsigned range"
                            )));
                        }
                        if is_signed && v >= (U256::one() << (bits - 1)) {
                            return Err(ForkError::InvalidParams(format!(
                                "EIP-712 '{t}' value {u} overflows {bits}-bit signed range"
                            )));
                        }
                        v
                    } else if let Some(i) = num.as_i64() {
                        if i < 0 {
                            if !is_signed {
                                return Err(ForkError::InvalidParams(format!(
                                    "negative value {i} invalid for unsigned EIP-712 type '{t}'"
                                )));
                            }
                            let mag = U256::from(i.unsigned_abs());
                            let max_neg_mag = U256::one() << (bits - 1);
                            if mag > max_neg_mag {
                                return Err(ForkError::InvalidParams(format!(
                                    "EIP-712 '{t}' value {i} underflows {bits}-bit signed range"
                                )));
                            }
                            twos_complement_neg(mag)
                        } else {
                            let v = U256::from(i as u64);
                            if is_signed && v >= (U256::one() << (bits - 1)) {
                                return Err(ForkError::InvalidParams(format!(
                                    "EIP-712 '{t}' value {i} overflows {bits}-bit signed range"
                                )));
                            }
                            v
                        }
                    } else {
                        return Err(ForkError::InvalidParams(format!(
                            "floating-point number invalid for EIP-712 integer '{t}'"
                        )));
                    }
                }
                serde_json::Value::String(s) => {
                    if s.starts_with("0x") || s.starts_with("0X") {
                        crate::backend::parse_hex_u256(s)?
                    } else if let Some(neg) = s.strip_prefix('-') {
                        if !is_signed {
                            return Err(ForkError::InvalidParams(format!(
                                "negative value '{s}' invalid for unsigned EIP-712 type '{t}'"
                            )));
                        }
                        let mag = U256::from_dec_str(neg).map_err(|e| {
                            ForkError::InvalidParams(format!("invalid EIP-712 int '{s}': {e}"))
                        })?;
                        let max_neg_mag = U256::one() << (bits - 1);
                        if mag > max_neg_mag {
                            return Err(ForkError::InvalidParams(format!(
                                "EIP-712 '{t}' value '{s}' underflows {bits}-bit signed range"
                            )));
                        }
                        twos_complement_neg(mag)
                    } else {
                        let v = U256::from_dec_str(s).map_err(|e| {
                            ForkError::InvalidParams(format!("invalid EIP-712 uint '{s}': {e}"))
                        })?;
                        if !is_signed && bits < 256 && v >= (U256::one() << bits) {
                            return Err(ForkError::InvalidParams(format!(
                                "EIP-712 '{t}' value '{s}' overflows {bits}-bit unsigned range"
                            )));
                        }
                        if is_signed && v >= (U256::one() << (bits - 1)) {
                            return Err(ForkError::InvalidParams(format!(
                                "EIP-712 '{t}' value '{s}' overflows {bits}-bit signed range"
                            )));
                        }
                        v
                    }
                }
                serde_json::Value::Null => U256::zero(),
                _ => {
                    return Err(ForkError::InvalidParams(format!(
                        "invalid value for EIP-712 integer type '{t}'"
                    )));
                }
            };
            Ok(u.to_big_endian())
        }
        other => Err(ForkError::InvalidParams(format!(
            "unsupported EIP-712 type '{other}'"
        ))),
    }
}

#[inline]
fn twos_complement_neg(mag: U256) -> U256 {
    if mag.is_zero() {
        U256::zero()
    } else {
        (!mag).overflowing_add(U256::one()).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mnemonic_matches_anvil_and_hardhat_exact_keys() {
        let accounts = derive_dev_accounts(DEFAULT_MNEMONIC, "", DEFAULT_DERIVATION_PATH_PREFIX, 3)
            .expect("derive accounts");
        assert_eq!(
            format!("{:#x}", accounts[0].address),
            "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
        );
        assert_eq!(
            accounts[0].private_key_hex(),
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
        );
        assert_eq!(
            format!("{:#x}", accounts[1].address),
            "0x70997970c51812dc3a010c7d01b50e0d17dc79c8"
        );
        assert_eq!(
            format!("{:#x}", accounts[2].address),
            "0x3c44cdddb6a900fa2b585dd299e03d12fa4293bc"
        );
        // Debug redaction
        let dbg = format!("{:?}", accounts[0]);
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("ac0974"));
    }

    #[test]
    fn eip712_sign_typed_data_v4_recovers_exact_signer() {
        let acct = derive_dev_accounts(DEFAULT_MNEMONIC, "", DEFAULT_DERIVATION_PATH_PREFIX, 1)
            .expect("derive")[0]
            .clone();
        let typed = serde_json::json!({
            "types": {
                "EIP712Domain": [
                    {"name": "name", "type": "string"},
                    {"name": "version", "type": "string"},
                    {"name": "chainId", "type": "uint256"},
                    {"name": "verifyingContract", "type": "address"}
                ],
                "Permit": [
                    {"name": "owner", "type": "address"},
                    {"name": "spender", "type": "address"},
                    {"name": "value", "type": "uint256"},
                    {"name": "nonce", "type": "uint256"},
                    {"name": "deadline", "type": "uint256"}
                ]
            },
            "primaryType": "Permit",
            "domain": {
                "name": "USD Coin",
                "version": "2",
                "chainId": 1,
                "verifyingContract": "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
            },
            "message": {
                "owner": "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
                "spender": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
                "value": "1000000",
                "nonce": 0,
                "deadline": 1999999999
            }
        });
        let sig = acct.sign_typed_data_v4(&typed).expect("sign typed data");
        assert!(sig[64] == 27 || sig[64] == 28);
        let digest = eip712_hash_typed_data(&typed).expect("digest");
        let recid = k256::ecdsa::RecoveryId::from_byte(sig[64] - 27).expect("recid");
        let signature = k256::ecdsa::Signature::from_slice(&sig[..64]).expect("sig");
        let vk =
            k256::ecdsa::VerifyingKey::recover_from_prehash(digest.as_bytes(), &signature, recid)
                .expect("recover");
        let pub_uncompressed = vk.to_encoded_point(false);
        let recovered = Address::from_slice(&keccak_hash(&pub_uncompressed.as_bytes()[1..])[12..]);
        assert_eq!(recovered, acct.address);
    }

    #[test]
    fn eip712_blocks_cycles_negative_zero_panic_and_bad_types() {
        // Cyclic struct definition MUST fail with InvalidParams (NOT stack-overflow!)
        let cyclic = serde_json::json!({
            "types": {
                "EIP712Domain": [],
                "Loop": [{"name": "next", "type": "Loop"}]
            },
            "primaryType": "Loop",
            "domain": {},
            "message": {"next": {}}
        });
        assert!(matches!(
            eip712_hash_typed_data(&cyclic),
            Err(ForkError::InvalidParams(_))
        ));

        // "-0" on int256 MUST NOT panic!
        let neg_zero = serde_json::json!({
            "types": {
                "EIP712Domain": [],
                "M": [{"name": "x", "type": "int256"}]
            },
            "primaryType": "M",
            "domain": {},
            "message": {"x": "-0"}
        });
        assert!(eip712_hash_typed_data(&neg_zero).is_ok());

        // Negative value on uint256 MUST be rejected!
        let neg_uint = serde_json::json!({
            "types": {
                "EIP712Domain": [],
                "M": [{"name": "x", "type": "uint256"}]
            },
            "primaryType": "M",
            "domain": {},
            "message": {"x": "-1"}
        });
        assert!(matches!(
            eip712_hash_typed_data(&neg_uint),
            Err(ForkError::InvalidParams(_))
        ));

        // Fixed-size array length mismatch MUST be rejected!
        let bad_arr = serde_json::json!({
            "types": {
                "EIP712Domain": [],
                "M": [{"name": "xs", "type": "uint256[2]"}]
            },
            "primaryType": "M",
            "domain": {},
            "message": {"xs": [1]}
        });
        assert!(matches!(
            eip712_hash_typed_data(&bad_arr),
            Err(ForkError::InvalidParams(_))
        ));

        // JSON number overflow on uint8 / int8 MUST be rejected!
        let bad_u8 = serde_json::json!({
            "types": {"EIP712Domain": [], "M": [{"name": "x", "type": "uint8"}]},
            "primaryType": "M", "domain": {}, "message": {"x": 256}
        });
        assert!(matches!(
            eip712_hash_typed_data(&bad_u8),
            Err(ForkError::InvalidParams(_))
        ));
        let bad_i8 = serde_json::json!({
            "types": {"EIP712Domain": [], "M": [{"name": "x", "type": "int8"}]},
            "primaryType": "M", "domain": {}, "message": {"x": -129}
        });
        assert!(matches!(
            eip712_hash_typed_data(&bad_i8),
            Err(ForkError::InvalidParams(_))
        ));
    }
}
