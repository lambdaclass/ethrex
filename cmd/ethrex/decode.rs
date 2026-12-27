use anyhow::Error;
use bytes::Bytes;
use ethrex_common::types::Block;
use ethrex_rlp::decode::{RLPDecode as _, get_item_with_prefix};
use std::{
    fs::File,
    io::{BufReader, Read as _},
};
pub fn jwtsecret_file(file: &mut File) -> Bytes {
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .expect("Failed to read jwt secret file");
    contents = contents
        .strip_prefix("0x")
        .unwrap_or(&contents)
        .trim_end_matches('\n')
        .to_string();
    let secret = hex::decode(contents).expect("Secret should be hex encoded");
    // The Engine API spec fixes the secret at 256 bits. A shorter one, down to an
    // empty file, would be accepted as an HMAC key that is weak or empty.
    assert!(
        secret.len() == JWT_SECRET_LEN,
        "JWT secret must be {JWT_SECRET_LEN} bytes ({} hex characters), got {} bytes",
        JWT_SECRET_LEN * 2,
        secret.len()
    );
    secret.into()
}

/// Length in bytes of the Engine API JWT secret.
pub const JWT_SECRET_LEN: usize = 32;
pub fn chain_file(file: File) -> Result<Vec<Block>, Error> {
    let file_len = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
    let mut chain_rlp_reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(file_len);
    chain_rlp_reader.read_to_end(&mut buf)?;
    let mut remaining = buf.as_slice();
    let mut blocks = Vec::new();
    #[cfg(feature = "rayon")]
    {
        use rayon::prelude::*;
        const DECODE_CHUNK: usize = 256;
        let mut chunk = Vec::with_capacity(DECODE_CHUNK);
        while !remaining.is_empty() {
            chunk.clear();
            while !remaining.is_empty() && chunk.len() < DECODE_CHUNK {
                let (item, rest) = get_item_with_prefix(remaining)?;
                chunk.push(item);
                remaining = rest;
            }
            let decoded: Vec<Block> = chunk
                .par_iter()
                .map(|slice| Block::decode(slice).map_err(Error::from))
                .collect::<Result<_, _>>()?;
            blocks.extend(decoded);
        }
    }
    #[cfg(not(feature = "rayon"))]
    {
        while !remaining.is_empty() {
            let (item, rest) = get_item_with_prefix(remaining)?;
            blocks.push(Block::decode(item)?);
            remaining = rest;
        }
    }
    Ok(blocks)
}
