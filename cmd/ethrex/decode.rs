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
    let mut block_slices = Vec::new();
    while !remaining.is_empty() {
        let (item, rest) = get_item_with_prefix(remaining)?;
        block_slices.push(item);
        remaining = rest;
    }
    #[cfg(feature = "rayon")]
    {
        use rayon::prelude::*;
        block_slices
            .par_iter()
            .map(|slice| Block::decode(slice).map_err(Error::from))
            .collect()
    }
    #[cfg(not(feature = "rayon"))]
    {
        block_slices
            .into_iter()
            .map(|slice| Block::decode(slice).map_err(Error::from))
            .collect()
    }
}
