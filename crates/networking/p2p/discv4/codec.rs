use crate::{
    discovery::MAX_DISCOVERY_PACKET_SIZE,
    discv4::messages::{Message, Packet, PacketDecodeErr},
};

use bytes::BytesMut;
use secp256k1::SecretKey;
use tokio_util::codec::{Decoder, Encoder};

#[derive(Debug)]
pub struct Discv4Codec {
    signer: SecretKey,
}

impl Discv4Codec {
    pub fn new(signer: SecretKey) -> Self {
        Self { signer }
    }
}

impl Decoder for Discv4Codec {
    type Item = Packet;
    type Error = PacketDecodeErr;

    /// Decodes the datagram in place and always consumes it, valid or not, so the
    /// receive buffer is reused for the next datagram instead of being split off.
    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if buf.is_empty() {
            return Ok(None);
        }
        let decoded = Packet::decode(buf.as_ref());
        buf.clear();
        decoded.map(Some)
    }
}

impl Encoder<Message> for Discv4Codec {
    type Error = PacketDecodeErr;

    /// Encodes `message` as one datagram, or leaves `buf` untouched if it would exceed the
    /// size every discv4 peer accepts.
    fn encode(&mut self, message: Message, buf: &mut BytesMut) -> Result<(), Self::Error> {
        let mut packet = BytesMut::new();
        message.encode_with_header(&mut packet, &self.signer);
        if packet.len() > MAX_DISCOVERY_PACKET_SIZE {
            return Err(PacketDecodeErr::InvalidSize);
        }
        buf.extend_from_slice(&packet);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discv4::messages::NeighborsMessage, types::Node, utils::public_key_from_signing_key,
    };

    #[test]
    fn an_oversized_message_is_refused_and_leaves_the_buffer_alone() {
        let signer = SecretKey::from_slice(&[5u8; 32]).unwrap();
        let node = Node::new(
            "2001:db8::1".parse().unwrap(),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        let neighbors = |count| {
            let nodes = vec![node.clone(); count];
            Message::Neighbors(NeighborsMessage::new(nodes, u64::from(u32::MAX)))
        };
        let mut codec = Discv4Codec::new(signer);
        let mut buf = BytesMut::new();
        codec.encode(neighbors(12), &mut buf).unwrap();
        assert!(buf.len() <= MAX_DISCOVERY_PACKET_SIZE);
        let before = buf.clone();
        assert!(matches!(
            codec.encode(neighbors(16), &mut buf),
            Err(PacketDecodeErr::InvalidSize)
        ));
        assert_eq!(buf, before);
    }
}
