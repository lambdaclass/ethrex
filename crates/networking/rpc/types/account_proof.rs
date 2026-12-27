use ethrex_common::{Address, H256, U256, serde_utils};
use serde::{Serialize, Serializer, ser::SerializeSeq};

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

    /// The capacity to write this proof's JSON with, so it is written into one buffer sized up
    /// front rather than one grown from empty: [`Self::json_len_bound`], capped so that a
    /// bound no allocation can hold is not asked for. A longer JSON grows the buffer.
    pub fn json_capacity(&self) -> usize {
        self.json_len_bound().min(Self::MAX_JSON_CAPACITY)
    }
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
