use crate::discv5::messages::{Packet, PacketCodecError};

use bytes::BytesMut;
use ethrex_common::H256;
use std::io::{Error, ErrorKind};
use tokio_util::codec::{Decoder, Encoder};

#[derive(Debug)]
pub struct Discv5Codec {
    local_node_id: H256,
}

impl Discv5Codec {
    pub fn new(local_node_id: H256) -> Self {
        Self { local_node_id }
    }
}

impl Decoder for Discv5Codec {
    type Item = Packet;
    type Error = PacketCodecError;

    /// Decodes the datagram in place and always consumes it, valid or not, so the
    /// receive buffer is reused for the next datagram instead of being split off.
    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if buf.is_empty() {
            return Ok(None);
        }
        let decoded = Packet::decode(&self.local_node_id, buf.as_ref());
        buf.clear();
        decoded.map(Some)
    }
}

impl Encoder<Packet> for Discv5Codec {
    type Error = PacketCodecError;

    fn encode(&mut self, _packet: Packet, _buf: &mut BytesMut) -> Result<(), Self::Error> {
        Err(Error::new(
            ErrorKind::Unsupported,
            "Discv5Codec is receive-only; the server handles its own encoding",
        )
        .into())
    }
}
