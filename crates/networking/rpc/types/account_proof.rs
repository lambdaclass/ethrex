use ethrex_common::{Address, H256, U256, serde_utils};
use serde::{Serialize, Serializer, ser::SerializeSeq};

use crate::response::{write_hex_json, write_json_array, write_quantity_json, write_str_json};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProof {
    #[serde(serialize_with = "serialize_proofs")]
    pub account_proof: Vec<Vec<u8>>,
    pub address: Address,
    pub balance: U256,
    pub code_hash: H256,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub nonce: u64,
    pub storage_hash: H256,
    pub storage_proof: Vec<StorageProof>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageProof {
    /// The requested key in its echo form: 32 bytes when given with 63 or 64
    /// hex digits, otherwise a minimal quantity.
    pub key: String,
    #[serde(serialize_with = "serialize_proofs")]
    pub proof: Vec<Vec<u8>>,
    pub value: U256,
}

impl AccountProof {
    /// Room enough, for any proof, for the fields besides the nodes, and for those of each
    /// slot besides its key and nodes.
    const FIELDS_JSON_LEN: usize = 512;
    const SLOT_FIELDS_JSON_LEN: usize = 128;
    /// Most room [`Self::json_capacity`] asks for up front, several times what a proof of 1024
    /// slots, each under ten full branches, takes.
    const MAX_JSON_CAPACITY: usize = 64 * 1024 * 1024;

    /// The bytes this proof takes as JSON, at most: each node as quoted `0x`-prefixed hex
    /// with a comma, and room for the other fields. `usize::MAX` when they do not fit one.
    pub fn json_len_bound(&self) -> usize {
        let nodes = |proof: &[Vec<u8>]| {
            proof.iter().fold(0usize, |total, node| {
                total.saturating_add(node.len().saturating_mul(2).saturating_add(5))
            })
        };
        self.storage_proof.iter().fold(
            Self::FIELDS_JSON_LEN.saturating_add(nodes(&self.account_proof)),
            |total, slot| {
                total
                    .saturating_add(Self::SLOT_FIELDS_JSON_LEN)
                    .saturating_add(slot.key.len())
                    .saturating_add(nodes(&slot.proof))
            },
        )
    }

    /// Appends this proof to `out` as the JSON its [`Serialize`] gives, byte for byte: the nodes'
    /// hex is written in place, rather than as a `String` each that is then scanned for
    /// characters to escape.
    pub(crate) fn write_json_to(&self, out: &mut Vec<u8>) -> serde_json::Result<()> {
        out.extend_from_slice(b"{\"accountProof\":");
        write_nodes_json(out, &self.account_proof)?;
        out.extend_from_slice(b",\"address\":");
        write_hex_json(out, self.address.as_bytes());
        out.extend_from_slice(b",\"balance\":");
        write_quantity_json(out, self.balance);
        out.extend_from_slice(b",\"codeHash\":");
        write_hex_json(out, self.code_hash.as_bytes());
        out.extend_from_slice(b",\"nonce\":");
        write_quantity_json(out, self.nonce.into());
        out.extend_from_slice(b",\"storageHash\":");
        write_hex_json(out, self.storage_hash.as_bytes());
        out.extend_from_slice(b",\"storageProof\":");
        write_json_array(out, &self.storage_proof, |out, slot| {
            out.extend_from_slice(b"{\"key\":");
            write_str_json(out, &slot.key)?;
            out.extend_from_slice(b",\"proof\":");
            write_nodes_json(out, &slot.proof)?;
            out.extend_from_slice(b",\"value\":");
            write_quantity_json(out, slot.value);
            out.push(b'}');
            Ok(())
        })?;
        out.push(b'}');
        Ok(())
    }

    /// The capacity to write this proof's JSON with, so it is written into one buffer sized up
    /// front rather than one grown from empty: [`Self::json_len_bound`], capped so that a
    /// bound no allocation can hold is not asked for. A longer JSON grows the buffer.
    pub fn json_capacity(&self) -> usize {
        self.json_len_bound().min(Self::MAX_JSON_CAPACITY)
    }
}

fn write_nodes_json(out: &mut Vec<u8>, nodes: &[Vec<u8>]) -> serde_json::Result<()> {
    write_json_array(out, nodes, |out, node| {
        write_hex_json(out, node);
        Ok(())
    })
}

pub fn serialize_proofs<S>(value: &Vec<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut seq_serializer = serializer.serialize_seq(Some(value.len()))?;
    for encoded_node in value {
        seq_serializer.serialize_element(&serde_utils::encode_hex_prefixed(encoded_node))?;
    }
    seq_serializer.end()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`AccountProof::write_json_to`] SHALL append the bytes `serde_json` gives for the proof,
    /// within [`AccountProof::json_len_bound`]: absent and full accounts, extreme quantities,
    /// no slots and many, empty proofs and nodes, and a key that needs escaping.
    #[test]
    fn written_proofs_are_the_ones_serde_serializes() {
        let slot = |key: &str, proof: Vec<Vec<u8>>, value: U256| StorageProof {
            key: key.to_owned(),
            proof,
            value,
        };
        let empty = || AccountProof {
            account_proof: Vec::new(),
            address: Address::zero(),
            balance: U256::zero(),
            code_hash: H256::zero(),
            nonce: 0,
            storage_hash: H256::zero(),
            storage_proof: Vec::new(),
        };
        let every_byte: Vec<u8> = (0..=u8::MAX).collect();
        let mut proofs = vec![
            empty(),
            AccountProof {
                account_proof: vec![every_byte.clone(), vec![], vec![0x0a]],
                address: Address::from_low_u64_be(0xABCDEF),
                balance: U256::MAX,
                code_hash: H256::from_low_u64_be(1),
                nonce: u64::MAX,
                storage_hash: H256::repeat_byte(0xfe),
                storage_proof: vec![
                    slot("0x0", vec![], U256::zero()),
                    slot(
                        &format!("{:#x}", H256::repeat_byte(3)),
                        vec![every_byte, vec![0xff; 532]],
                        U256::MAX,
                    ),
                    slot("0x1a", vec![vec![]], U256::from(0x1a)),
                ],
            },
        ];
        // Quantities of every length, with a first digit in either half of its byte.
        for bits in 0..256usize {
            let value = U256::one() << bits;
            proofs.push(AccountProof {
                balance: value,
                nonce: value.low_u64(),
                storage_proof: vec![slot("0x1", vec![], value - 1)],
                ..empty()
            });
        }
        for key in ["", "\"", "a\\b", "\u{1}\n\u{1f}", "\u{7f}", "ñ\u{2028}😀"] {
            proofs.push(AccountProof {
                storage_proof: vec![slot(key, vec![vec![1]], U256::one())],
                ..empty()
            });
        }
        for proof in proofs {
            let mut written = b"before".to_vec();
            proof.write_json_to(&mut written).unwrap();
            let expected = serde_json::to_vec(&proof).unwrap();
            assert_eq!(
                String::from_utf8(written).unwrap(),
                format!("before{}", String::from_utf8(expected.clone()).unwrap())
            );
            assert!(expected.len() <= proof.json_len_bound());
        }
    }
}
