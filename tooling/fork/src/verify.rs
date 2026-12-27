#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::AccountState,
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::decode::RLPDecode;
use ethrex_trie::{Node, Trie};

use crate::error::ForkError;

/// Cryptographically verify an `eth_getProof` account proof against `state_root`.
///
/// Returns `Ok(Some(AccountState))` if proven present, `Ok(None)` if proven absent, or
/// `Err(ForkError::RpcIntegrity(_))` if the proof is malformed, incomplete, or disagrees with
/// `state_root`.
pub fn verify_account_proof(
    state_root: H256,
    address: Address,
    account_proof_nodes: &[Bytes],
) -> Result<Option<AccountState>, ForkError> {
    let key = H256(keccak_hash(address.as_bytes()));
    let value_rlp = verify_mpt_proof(state_root, key, account_proof_nodes, "account")?;
    match value_rlp {
        None => Ok(None),
        Some(rlp) => {
            let state = AccountState::decode(&rlp).map_err(|e| {
                ForkError::RpcIntegrity(format!(
                    "proven account RLP for {address:#x} failed decode: {e}"
                ))
            })?;
            Ok(Some(state))
        }
    }
}

/// Cryptographically verify an `eth_getProof` storage slot proof against `storage_root`.
///
/// Returns the proven `U256` value (`U256::zero()` when proven absent) or fails closed with
/// `ForkError::RpcIntegrity`.
pub fn verify_storage_proof(
    storage_root: H256,
    slot: H256,
    storage_proof_nodes: &[Bytes],
) -> Result<U256, ForkError> {
    if storage_root == *EMPTY_TRIE_HASH {
        // Empty trie root proves every slot is 0 without needing nodes.
        return Ok(U256::zero());
    }
    let key = H256(keccak_hash(slot.as_bytes()));
    let value_rlp = verify_mpt_proof(storage_root, key, storage_proof_nodes, "storage")?;
    match value_rlp {
        None => Ok(U256::zero()),
        Some(rlp) => {
            let val = U256::decode(&rlp).map_err(|e| {
                ForkError::RpcIntegrity(format!(
                    "proven storage RLP for slot {slot:#x} failed decode: {e}"
                ))
            })?;
            Ok(val)
        }
    }
}

/// Cryptographically verify that fetched contract bytecode hashes to `expected_code_hash`.
pub fn verify_bytecode(expected_code_hash: H256, bytecode: &[u8]) -> Result<(), ForkError> {
    if expected_code_hash == *EMPTY_KECCAK_HASH {
        if bytecode.is_empty() {
            return Ok(());
        }
        return Err(ForkError::RpcIntegrity(format!(
            "expected empty bytecode for EMPTY_KECCAK_HASH, got {} bytes",
            bytecode.len()
        )));
    }
    let actual = H256(keccak_hash(bytecode));
    if actual != expected_code_hash {
        return Err(ForkError::RpcIntegrity(format!(
            "bytecode keccak mismatch: expected {expected_code_hash:#x}, got {actual:#x}"
        )));
    }
    Ok(())
}

/// Maximum MPT proof nodes accepted from an untrusted upstream RPC (64-nibble key => <= 65 nodes).
pub const MAX_MPT_PROOF_NODES: usize = 128;
/// Maximum byte length of a single RLP-encoded MPT node (branch with 16x32B hashes + overhead < 1 KiB).
pub const MAX_MPT_NODE_BYTES: usize = 4096;

fn verify_mpt_proof(
    root: H256,
    hashed_key: H256,
    encoded_nodes: &[Bytes],
    kind: &str,
) -> Result<Option<Vec<u8>>, ForkError> {
    if encoded_nodes.len() > MAX_MPT_PROOF_NODES {
        return Err(ForkError::RpcIntegrity(format!(
            "{kind} MPT proof has {} nodes (exceeds hard limit {MAX_MPT_PROOF_NODES})",
            encoded_nodes.len()
        )));
    }
    if encoded_nodes.is_empty() {
        if root == *EMPTY_TRIE_HASH {
            return Ok(None);
        }
        return Err(ForkError::RpcIntegrity(format!(
            "empty {kind} proof for non-empty root {root:#x}"
        )));
    }

    let mut nodes = BTreeMap::new();
    for raw in encoded_nodes {
        if raw.len() > MAX_MPT_NODE_BYTES {
            return Err(ForkError::RpcIntegrity(format!(
                "{kind} MPT node size {} exceeds hard limit {MAX_MPT_NODE_BYTES}",
                raw.len()
            )));
        }
        let node = Node::decode(raw)
            .map_err(|e| ForkError::RpcIntegrity(format!("malformed {kind} MPT node RLP: {e}")))?;
        let hash = H256(keccak_hash(raw));
        nodes.insert(hash, node);
    }

    let trie = Trie::from_nodes(root, &nodes).map_err(|e| {
        ForkError::RpcIntegrity(format!(
            "{kind} MPT proof does not anchor to root {root:#x}: {e}"
        ))
    })?;

    trie.get(hashed_key.as_bytes()).map_err(|e| {
        ForkError::RpcIntegrity(format!(
            "{kind} MPT proof missing path for key {hashed_key:#x} under root {root:#x}: {e}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_crypto::NativeCrypto;
    use ethrex_rlp::encode::RLPEncode;

    #[test]
    fn verifies_valid_account_and_storage_proofs_and_rejects_tampering() {
        let addr = Address::from_low_u64_be(0xBEEF);
        let slot = H256::from_low_u64_be(42);
        let val = U256::from(123_456_789u64);

        let mut storage_trie = Trie::empty_in_memory();
        let slot_key = keccak_hash(slot.as_bytes()).to_vec();
        storage_trie
            .insert(slot_key.clone(), val.encode_to_vec())
            .expect("insert slot");
        let storage_root = storage_trie.hash(&NativeCrypto).expect("storage root");
        let storage_proof: Vec<Bytes> = storage_trie
            .get_proof(&slot_key)
            .expect("storage proof")
            .into_iter()
            .map(Bytes::from)
            .collect();

        let code_bytes: &[u8] = &[0x60, 0x00, 0x60, 0x00, 0xf3];
        let code_hash = H256(keccak_hash(code_bytes));
        let acct = AccountState {
            nonce: 9,
            balance: U256::from(777_000u64),
            storage_root,
            code_hash,
        };

        let mut state_trie = Trie::empty_in_memory();
        let addr_key = keccak_hash(addr.as_bytes()).to_vec();
        state_trie
            .insert(addr_key.clone(), acct.encode_to_vec())
            .expect("insert acct");
        let state_root = state_trie.hash(&NativeCrypto).expect("state root");
        let acct_proof: Vec<Bytes> = state_trie
            .get_proof(&addr_key)
            .expect("acct proof")
            .into_iter()
            .map(Bytes::from)
            .collect();

        // Valid proofs pass
        let proven_acct = verify_account_proof(state_root, addr, &acct_proof)
            .expect("verify acct")
            .expect("acct exists");
        assert_eq!(proven_acct, acct);

        let proven_val =
            verify_storage_proof(proven_acct.storage_root, slot, &storage_proof).expect("slot");
        assert_eq!(proven_val, val);

        verify_bytecode(code_hash, code_bytes).expect("code verified");

        // Tampered state_root fails closed
        let bad_root = H256::from_low_u64_be(0xDEAD);
        assert!(matches!(
            verify_account_proof(bad_root, addr, &acct_proof),
            Err(ForkError::RpcIntegrity(_))
        ));

        // Tampered proof bytes fail closed
        let mut bad_proof = storage_proof;
        let mut flipped = bad_proof[0].to_vec();
        flipped[0] ^= 0xFF;
        bad_proof[0] = Bytes::from(flipped);
        assert!(matches!(
            verify_storage_proof(storage_root, slot, &bad_proof),
            Err(ForkError::RpcIntegrity(_))
        ));

        // Tampered bytecode fails closed
        assert!(matches!(
            verify_bytecode(code_hash, &[0x60, 0x01, 0x60, 0x00, 0xf3]),
            Err(ForkError::RpcIntegrity(_))
        ));
    }

    #[test]
    fn rejects_oversized_mpt_proof_count_and_node_bytes() {
        let root = H256::from_low_u64_be(1);
        let addr = Address::from_low_u64_be(2);
        let many: Vec<Bytes> = (0..=MAX_MPT_PROOF_NODES)
            .map(|_| Bytes::from_static(&[0xc0]))
            .collect();
        assert!(matches!(
            verify_account_proof(root, addr, &many),
            Err(ForkError::RpcIntegrity(_))
        ));
        let giant = vec![Bytes::from(vec![0xaa; MAX_MPT_NODE_BYTES + 1])];
        assert!(matches!(
            verify_account_proof(root, addr, &giant),
            Err(ForkError::RpcIntegrity(_))
        ));
    }
}
