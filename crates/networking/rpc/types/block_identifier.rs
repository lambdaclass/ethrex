use std::{fmt::Display, str::FromStr, sync::Arc};

use ethrex_common::types::{BlockHash, BlockHeader, BlockNumber};
use ethrex_storage::{Store, error::StoreError};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::utils::RpcErr;

/// Longest raw JSON accepted for a block identifier param: a tag, a hex number, or an
/// EIP-1898 object with a hash and `requireCanonical`, with ample room for whitespace.
/// Anything longer is rejected before being turned into a `Value`.
const MAX_BLOCK_IDENTIFIER_PARAM_LEN: usize = 1024;

fn check_block_identifier_param_len(param: &RawValue, arg_index: u64) -> Result<(), RpcErr> {
    if param.get().len() > MAX_BLOCK_IDENTIFIER_PARAM_LEN {
        return Err(RpcErr::BadParams(format!(
            "block identifier param {arg_index} is too long"
        )));
    }
    Ok(())
}

fn block_identifier_param_value(param: &RawValue, arg_index: u64) -> Result<Value, RpcErr> {
    check_block_identifier_param_len(param, arg_index)?;
    Ok(serde_json::from_str(param.get())?)
}

/// The contents of a JSON string param without escape sequences, the form a tag, a hex
/// number or a hash takes, read in place. `None` for any other param, which is then
/// parsed through a `Value` as usual. The param is valid JSON, so a string without a
/// backslash holds no quote or control character either.
fn plain_json_string(param: &RawValue) -> Option<&str> {
    let contents = param.get().strip_prefix('"')?.strip_suffix('"')?;
    (!contents.contains('\\')).then_some(contents)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BlockIdentifier {
    Number(BlockNumber),
    Tag(BlockTag),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BlockIdentifierOrHash {
    /// The block with this hash, canonical or not.
    Hash(BlockHash),
    /// The block with this hash, which must be canonical (EIP-1898 `requireCanonical: true`).
    CanonicalHash(BlockHash),
    Identifier(BlockIdentifier),
}

#[derive(Deserialize, Default, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum BlockTag {
    Earliest,
    Finalized,
    Safe,
    #[default]
    Latest,
    Pending,
}

impl BlockIdentifier {
    /// Like [`Self::resolve_block_header`], returning a shared `Arc<BlockHeader>` without
    /// cloning the 550+ byte header on the `"latest"` fast path.
    pub async fn resolve_block_header_arc(
        &self,
        storage: &Store,
    ) -> Result<Option<Arc<BlockHeader>>, StoreError> {
        if matches!(self, BlockIdentifier::Tag(BlockTag::Latest)) {
            return Ok(Some(storage.try_get_latest_block_header()?));
        }
        Ok(self.resolve_block_header(storage).await?.map(Arc::new))
    }

    pub async fn resolve_block_number(
        &self,
        storage: &Store,
    ) -> Result<Option<BlockNumber>, StoreError> {
        match self {
            BlockIdentifier::Number(num) => Ok(Some(*num)),
            BlockIdentifier::Tag(tag) => match tag {
                BlockTag::Earliest => Ok(Some(storage.get_earliest_block_number().await?)),
                BlockTag::Finalized => storage.get_finalized_block_number().await,
                BlockTag::Safe => storage.get_safe_block_number().await,
                BlockTag::Latest => Ok(Some(storage.get_latest_block_number()?)),
                BlockTag::Pending => {
                    // TODO(#1112): We need to check individual intrincacies of the pending tag for
                    // each RPC method that uses it.
                    if let Some(pending_block_number) = storage.get_pending_block_number().await? {
                        Ok(Some(pending_block_number))
                    } else {
                        // If there are no pending blocks, we return the latest block number
                        Ok(Some(storage.get_latest_block_number()?))
                    }
                }
            },
        }
    }

    /// [`Self::resolve_block_number`], read on the calling thread.
    fn resolve_block_number_sync(
        &self,
        storage: &Store,
    ) -> Result<Option<BlockNumber>, StoreError> {
        match self {
            BlockIdentifier::Number(num) => Ok(Some(*num)),
            BlockIdentifier::Tag(tag) => match tag {
                BlockTag::Earliest => storage.get_earliest_block_number_sync().map(Some),
                BlockTag::Finalized => storage.get_finalized_block_number_sync(),
                BlockTag::Safe => storage.get_safe_block_number_sync(),
                BlockTag::Latest => storage.get_latest_block_number().map(Some),
                BlockTag::Pending => match storage.get_pending_block_number_sync()? {
                    Some(number) => Ok(Some(number)),
                    None => storage.get_latest_block_number().map(Some),
                },
            },
        }
    }

    /// The number [`Self::resolve_block_number`] gives, when known without reading the
    /// database: a number's own, or the latest block's.
    pub fn number_in_memory(&self, storage: &Store) -> Option<BlockNumber> {
        match self {
            BlockIdentifier::Number(number) => Some(*number),
            BlockIdentifier::Tag(BlockTag::Latest) => storage.get_latest_block_number().ok(),
            BlockIdentifier::Tag(_) => None,
        }
    }

    /// Parses the raw JSON-RPC param at `arg_index`.
    pub fn parse_param(param: &RawValue, arg_index: u64) -> Result<Self, RpcErr> {
        check_block_identifier_param_len(param, arg_index)?;
        if let Some(text) = plain_json_string(param) {
            return Self::parse_str(text, arg_index);
        }
        Self::parse(block_identifier_param_value(param, arg_index)?, arg_index)
    }

    /// [`Self::parse`] of a JSON string, read without building a `Value`.
    fn parse_str(text: &str, arg_index: u64) -> Result<Self, RpcErr> {
        let tag = match text {
            "earliest" => Some(BlockTag::Earliest),
            "finalized" => Some(BlockTag::Finalized),
            "safe" => Some(BlockTag::Safe),
            "latest" => Some(BlockTag::Latest),
            "pending" => Some(BlockTag::Pending),
            _ => None,
        };
        if let Some(tag) = tag {
            return Ok(BlockIdentifier::Tag(tag));
        }
        // Check that the BlockNumber is 0x prefixed
        let Some(hex_str) = text.strip_prefix("0x") else {
            return Err(RpcErr::BadHexFormat(arg_index));
        };
        // Parse hex string
        let Ok(block_number) = u64::from_str_radix(hex_str, 16) else {
            return Err(RpcErr::BadHexFormat(arg_index));
        };
        Ok(BlockIdentifier::Number(block_number))
    }

    pub fn parse(serde_value: Value, arg_index: u64) -> Result<Self, RpcErr> {
        // Check if it is a BlockTag
        if let Ok(tag) = serde_json::from_value::<BlockTag>(serde_value.clone()) {
            return Ok(BlockIdentifier::Tag(tag));
        };
        // Parse BlockNumber
        let hex_str = match serde_json::from_value::<String>(serde_value) {
            Ok(hex_str) => hex_str,
            Err(error) => return Err(RpcErr::BadParams(error.to_string())),
        };
        // Check that the BlockNumber is 0x prefixed
        let Some(hex_str) = hex_str.strip_prefix("0x") else {
            return Err(RpcErr::BadHexFormat(arg_index));
        };

        // Parse hex string
        let Ok(block_number) = u64::from_str_radix(hex_str, 16) else {
            return Err(RpcErr::BadHexFormat(arg_index));
        };
        Ok(BlockIdentifier::Number(block_number))
    }

    pub async fn resolve_block_header(
        &self,
        storage: &Store,
    ) -> Result<Option<BlockHeader>, StoreError> {
        match self.resolve_block_number(storage).await? {
            Some(block_number) => storage.get_block_header(block_number),
            _ => Ok(None),
        }
    }
}

/// Fails with `-32000` unless `hash`, a known block at `number`, is on the canonical chain.
fn ensure_canonical(storage: &Store, number: BlockNumber, hash: BlockHash) -> Result<(), RpcErr> {
    if storage.get_canonical_block_hash_sync(number)? == Some(hash) {
        return Ok(());
    }
    Err(RpcErr::ServerError(format!(
        "block {hash:#x} is not part of the canonical chain"
    )))
}

/// The header of block `hash`, `None` if unknown, or an error if it is not canonical.
fn canonical_header_by_hash(
    storage: &Store,
    hash: BlockHash,
) -> Result<Option<BlockHeader>, RpcErr> {
    let Some(header) = storage.get_block_header_by_hash(hash)? else {
        return Ok(None);
    };
    ensure_canonical(storage, header.number, hash)?;
    Ok(Some(header))
}

impl BlockIdentifierOrHash {
    /// The header of the block this names. A hash names its own block and is read directly
    /// rather than through the number it is stored under. A known block that is not canonical
    /// is an error for [`Self::CanonicalHash`], here and in the other `resolve_*` methods.
    pub async fn resolve_block_header(
        &self,
        storage: &Store,
    ) -> Result<Option<BlockHeader>, RpcErr> {
        match self {
            BlockIdentifierOrHash::Hash(block_hash) => {
                Ok(storage.get_block_header_by_hash(*block_hash)?)
            }
            BlockIdentifierOrHash::CanonicalHash(block_hash) => {
                canonical_header_by_hash(storage, *block_hash)
            }
            BlockIdentifierOrHash::Identifier(id) => Ok(id.resolve_block_header(storage).await?),
        }
    }

    /// Like [`Self::resolve_block_header`], returning a shared `Arc<BlockHeader>` without
    /// cloning the 550+ byte header on the `"latest"` fast path.
    pub async fn resolve_block_header_arc(
        &self,
        storage: &Store,
    ) -> Result<Option<Arc<BlockHeader>>, RpcErr> {
        if matches!(
            self,
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Latest))
        ) {
            return Ok(Some(storage.try_get_latest_block_header()?));
        }
        Ok(self.resolve_block_header(storage).await?.map(Arc::new))
    }

    /// [`Self::resolve_block_header_arc`], read on the calling thread, which may wait for the
    /// database or for a forkchoice update being committed. The number a tag stands for and the
    /// header at that number are read as of one forkchoice update, so a reorg between the two
    /// cannot give a block the tag never stood for.
    pub fn resolve_block_header_sync(
        &self,
        storage: &Store,
    ) -> Result<Option<Arc<BlockHeader>>, RpcErr> {
        let header = match self {
            BlockIdentifierOrHash::Hash(hash) => storage.get_block_header_by_hash(*hash)?,
            BlockIdentifierOrHash::CanonicalHash(hash) => canonical_header_by_hash(storage, *hash)?,
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Latest)) => {
                return Ok(Some(storage.try_get_latest_block_header()?));
            }
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(number)) => {
                storage.get_block_header(*number)?
            }
            BlockIdentifierOrHash::Identifier(tag) => {
                storage.read_canonical_sync(|| match tag.resolve_block_number_sync(storage)? {
                    Some(number) => storage.get_block_header(number),
                    None => Ok(None),
                })?
            }
        };
        Ok(header.map(Arc::new))
    }

    pub async fn resolve_block_number(
        &self,
        storage: &Store,
    ) -> Result<Option<BlockNumber>, RpcErr> {
        match self {
            BlockIdentifierOrHash::Identifier(id) => Ok(id.resolve_block_number(storage).await?),
            BlockIdentifierOrHash::Hash(block_hash) => {
                Ok(storage.get_block_number(*block_hash).await?)
            }
            BlockIdentifierOrHash::CanonicalHash(block_hash) => {
                let Some(number) = storage.get_block_number(*block_hash).await? else {
                    return Ok(None);
                };
                ensure_canonical(storage, number, *block_hash)?;
                Ok(Some(number))
            }
        }
    }

    /// The `-32001` error for a block this node does not know, e.g. one above its
    /// head, or a hash it has not seen.
    pub fn not_found(&self) -> RpcErr {
        let block = match self {
            BlockIdentifierOrHash::Hash(hash) | BlockIdentifierOrHash::CanonicalHash(hash) => {
                format!("{hash:#x}")
            }
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(number)) => {
                format!("{number:#x}")
            }
            BlockIdentifierOrHash::Identifier(id) => id.to_string(),
        };
        RpcErr::ResourceNotFound(format!("block not found: {block}"))
    }

    /// Parses the raw JSON-RPC param at `arg_index`.
    pub fn parse_param(param: &RawValue, arg_index: u64) -> Result<Self, RpcErr> {
        check_block_identifier_param_len(param, arg_index)?;
        if let Some(text) = plain_json_string(param) {
            // As `parse` does for a string: a hash, or else a tag or a number.
            return match BlockHash::from_str(text) {
                Ok(block_hash) => Ok(BlockIdentifierOrHash::Hash(block_hash)),
                Err(_) => BlockIdentifier::parse_str(text, arg_index)
                    .map(BlockIdentifierOrHash::Identifier),
            };
        }
        Self::parse(block_identifier_param_value(param, arg_index)?, arg_index)
    }

    pub fn parse(serde_value: Value, arg_index: u64) -> Result<BlockIdentifierOrHash, RpcErr> {
        // EIP-1898 object form: {"blockHash": "0x.."} or {"blockNumber": "0x.." | tag}.
        // With `requireCanonical: true` a hash must name a canonical block, which resolving it
        // checks. As in geth, `null` is the default, `false`, and the field has no effect next
        // to `blockNumber`, where it must still be a boolean.
        if let Value::Object(map) = &serde_value {
            if map.contains_key("blockHash") && map.contains_key("blockNumber") {
                return Err(RpcErr::BadParams(
                    "EIP-1898 block identifier cannot specify both `blockHash` and `blockNumber`"
                        .to_string(),
                ));
            }
            let require_canonical = match map.get("requireCanonical") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(require_canonical)) => *require_canonical,
                Some(_) => {
                    return Err(RpcErr::BadParams(
                        "EIP-1898 `requireCanonical` must be a boolean".to_string(),
                    ));
                }
            };
            if let Some(hash_value) = map.get("blockHash") {
                let hex_str = serde_json::from_value::<String>(hash_value.clone())
                    .map_err(|e| RpcErr::BadParams(e.to_string()))?;
                let block_hash =
                    BlockHash::from_str(&hex_str).map_err(|_| RpcErr::BadHexFormat(arg_index))?;
                return Ok(if require_canonical {
                    BlockIdentifierOrHash::CanonicalHash(block_hash)
                } else {
                    BlockIdentifierOrHash::Hash(block_hash)
                });
            }
            if let Some(number_value) = map.get("blockNumber") {
                return BlockIdentifier::parse(number_value.clone(), arg_index)
                    .map(BlockIdentifierOrHash::Identifier);
            }
            return Err(RpcErr::BadParams(
                "EIP-1898 block identifier requires `blockHash` or `blockNumber`".to_string(),
            ));
        }

        // Parse as BlockHash
        if let Some(block_hash) = serde_json::from_value::<String>(serde_value.clone())
            .ok()
            .and_then(|hex_str| BlockHash::from_str(&hex_str).ok())
        {
            Ok(BlockIdentifierOrHash::Hash(block_hash))
        } else {
            // Parse as BlockIdentifier
            BlockIdentifier::parse(serde_value, arg_index).map(BlockIdentifierOrHash::Identifier)
        }
    }

    #[allow(unused)]
    pub async fn is_latest(&self, storage: &Store) -> Result<bool, RpcErr> {
        if self == &BlockTag::Latest {
            return Ok(true);
        }

        let result = self.resolve_block_number(storage).await?;
        let latest = storage.get_latest_block_number()?;

        Ok(result.is_some_and(|res| res == latest))
    }
}

impl From<BlockIdentifier> for Value {
    fn from(value: BlockIdentifier) -> Self {
        match value {
            BlockIdentifier::Number(n) => json!(format!("{n:#x}")),
            BlockIdentifier::Tag(tag) => match tag {
                BlockTag::Earliest => json!("earliest"),
                BlockTag::Finalized => json!("finalized"),
                BlockTag::Safe => json!("safe"),
                BlockTag::Latest => json!("latest"),
                BlockTag::Pending => json!("pending"),
            },
        }
    }
}

impl From<BlockIdentifierOrHash> for Value {
    fn from(value: BlockIdentifierOrHash) -> Self {
        match value {
            // The object form of EIP-1898: methods that only take a number or a tag as a string
            // would take a hash for a number.
            BlockIdentifierOrHash::Hash(hash) => json!({"blockHash": format!("{hash:#x}")}),
            BlockIdentifierOrHash::CanonicalHash(hash) => {
                json!({"blockHash": format!("{hash:#x}"), "requireCanonical": true})
            }
            BlockIdentifierOrHash::Identifier(id) => id.into(),
        }
    }
}

impl Display for BlockIdentifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockIdentifier::Number(num) => num.fmt(f),
            BlockIdentifier::Tag(tag) => match tag {
                BlockTag::Earliest => "earliest".fmt(f),
                BlockTag::Finalized => "finalized".fmt(f),
                BlockTag::Safe => "safe".fmt(f),
                BlockTag::Latest => "latest".fmt(f),
                BlockTag::Pending => "pending".fmt(f),
            },
        }
    }
}

impl Default for BlockIdentifier {
    fn default() -> BlockIdentifier {
        BlockIdentifier::Tag(BlockTag::default())
    }
}

impl Default for BlockIdentifierOrHash {
    /// Defaults to the latest block, used when an optional block parameter is
    /// omitted from a request (per execution-apis: default 'latest').
    fn default() -> BlockIdentifierOrHash {
        BlockIdentifierOrHash::Identifier(BlockIdentifier::default())
    }
}

impl Display for BlockIdentifierOrHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockIdentifierOrHash::Identifier(id) => id.fmt(f),
            BlockIdentifierOrHash::Hash(hash) | BlockIdentifierOrHash::CanonicalHash(hash) => {
                hash.fmt(f)
            }
        }
    }
}

impl PartialEq<BlockTag> for BlockIdentifierOrHash {
    fn eq(&self, other: &BlockTag) -> bool {
        match self {
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(tag)) => tag == other,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identifiers_are_parsed_back_from_what_is_sent() {
        let hash = BlockHash::repeat_byte(0x42);
        let sent = Value::from(BlockIdentifierOrHash::Hash(hash));
        assert_eq!(sent, json!({"blockHash": format!("{hash:#x}")}));
        assert!(matches!(
            BlockIdentifierOrHash::parse(sent, 0),
            Ok(BlockIdentifierOrHash::Hash(parsed)) if parsed == hash
        ));

        let sent = Value::from(BlockIdentifierOrHash::CanonicalHash(hash));
        assert!(matches!(
            BlockIdentifierOrHash::parse(sent, 0),
            Ok(BlockIdentifierOrHash::CanonicalHash(parsed)) if parsed == hash
        ));

        let sent = Value::from(BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(
            26,
        )));
        assert_eq!(sent, json!("0x1a"));
    }

    /// Params read in place give what the `Value`-based parser gives, errors included.
    #[test]
    fn in_place_parsing_matches_value_parsing() {
        let hash = "32a2b8016bfefb8a25030cbc6636a833584bd6ae0db2e2db7176f27a431c5563";
        let params = [
            r#""latest""#.to_string(),
            r#""earliest""#.to_string(),
            r#""pending""#.to_string(),
            r#""safe""#.to_string(),
            r#""finalized""#.to_string(),
            r#""Latest""#.to_string(),
            r#""0x0""#.to_string(),
            r#""0x1a""#.to_string(),
            r#""0x""#.to_string(),
            r#""1a""#.to_string(),
            r#""0xzz""#.to_string(),
            r#""0x+1""#.to_string(),
            r#""0x10000000000000000""#.to_string(),
            r#""\u0030x1""#.to_string(),
            format!(r#""0x{hash}""#),
            format!(r#""{hash}""#),
            format!(r#""0x{}""#, &hash[1..]),
            "1".to_string(),
            "null".to_string(),
            r#"{"blockNumber":"0x1"}"#.to_string(),
            format!(r#"{{"blockHash":"0x{hash}"}}"#),
        ];
        for param in params {
            let raw = RawValue::from_string(param.clone()).unwrap();
            let value: Value = serde_json::from_str(&param).unwrap();
            assert_eq!(
                format!("{:?}", BlockIdentifier::parse_param(&raw, 1)),
                format!("{:?}", BlockIdentifier::parse(value.clone(), 1)),
                "BlockIdentifier for {param}"
            );
            assert_eq!(
                format!("{:?}", BlockIdentifierOrHash::parse_param(&raw, 1)),
                format!("{:?}", BlockIdentifierOrHash::parse(value, 1)),
                "BlockIdentifierOrHash for {param}"
            );
        }
    }

    #[test]
    fn parse_eip1898_block_hash_object() {
        let hash = "0x32a2b8016bfefb8a25030cbc6636a833584bd6ae0db2e2db7176f27a431c5563";
        let parsed = BlockIdentifierOrHash::parse(json!({"blockHash": hash}), 0).unwrap();
        match parsed {
            BlockIdentifierOrHash::Hash(h) => assert_eq!(format!("{h:#x}"), hash),
            other => panic!("expected Hash, got {other:?}"),
        }
    }

    #[test]
    fn parse_eip1898_block_hash_object_with_require_canonical() {
        let hash = "0x32a2b8016bfefb8a25030cbc6636a833584bd6ae0db2e2db7176f27a431c5563";
        let parsed =
            BlockIdentifierOrHash::parse(json!({"blockHash": hash, "requireCanonical": true}), 0)
                .unwrap();
        assert!(matches!(parsed, BlockIdentifierOrHash::CanonicalHash(_)));
    }

    #[test]
    fn parse_eip1898_block_number_object_hex() {
        let parsed = BlockIdentifierOrHash::parse(json!({"blockNumber": "0x10"}), 0).unwrap();
        match parsed {
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(n)) => assert_eq!(n, 16),
            other => panic!("expected Number(16), got {other:?}"),
        }
    }

    #[test]
    fn parse_eip1898_block_number_object_tag() {
        let parsed = BlockIdentifierOrHash::parse(json!({"blockNumber": "latest"}), 0).unwrap();
        assert_eq!(parsed, BlockTag::Latest);
    }

    #[test]
    fn parse_eip1898_object_missing_keys_fails() {
        let err = BlockIdentifierOrHash::parse(json!({}), 0).unwrap_err();
        assert!(matches!(err, RpcErr::BadParams(_)));
    }

    #[test]
    fn parse_eip1898_object_both_keys_fails() {
        let value = json!({
            "blockHash": "0x32a2b8016bfefb8a25030cbc6636a833584bd6ae0db2e2db7176f27a431c5563",
            "blockNumber": "0x10",
        });
        let err = BlockIdentifierOrHash::parse(value, 0).unwrap_err();
        assert!(matches!(err, RpcErr::BadParams(_)));
    }

    #[test]
    fn parse_string_forms_still_work() {
        let hash = "0x32a2b8016bfefb8a25030cbc6636a833584bd6ae0db2e2db7176f27a431c5563";
        assert!(matches!(
            BlockIdentifierOrHash::parse(json!(hash), 0).unwrap(),
            BlockIdentifierOrHash::Hash(_)
        ));
        assert!(matches!(
            BlockIdentifierOrHash::parse(json!("0x10"), 0).unwrap(),
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(16))
        ));
        assert_eq!(
            BlockIdentifierOrHash::parse(json!("latest"), 0).unwrap(),
            BlockTag::Latest
        );
    }
}
