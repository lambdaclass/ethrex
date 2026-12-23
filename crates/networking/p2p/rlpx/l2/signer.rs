use bytes::Bytes;
use ethrex_common::{Address, Signature};
use std::{fmt::Debug, future::Future, pin::Pin};

pub type L2P2pSignFuture<'a> = Pin<Box<dyn Future<Output = Result<Signature, String>> + Send + 'a>>;

pub trait L2P2pSigner: Debug + Send + Sync {
    fn address(&self) -> Address;

    /// Signs `keccak(data)`, returning a 65-byte signature whose last byte is the recovery id
    /// (`0` or `1`).
    fn sign(&self, data: Bytes) -> L2P2pSignFuture<'_>;
}
