//! Bounded UDP ingress for the shared discv4/discv5 socket.
//!
//! The decoder admits a datagram only when it fits the discovery packet size range
//! and an ingress permit is available. Each admitted datagram is copied into its own
//! tightly sized buffer, so retaining it never pins the 64 KiB receive buffer that
//! `UdpFramed` reuses, and it carries its permit until the discovery actor has
//! finished handling it. At most [`MAX_BUFFERED_DISCOVERY_PACKETS`] datagrams of at
//! most [`MAX_DISCOVERY_PACKET_SIZE`] bytes are therefore outstanding at any time,
//! whatever the arrival rate; everything beyond that is dropped before allocating.
//!
//! Protocol discrimination happens later, in the discovery server, based on the
//! keccak hash check.

use bytes::{Bytes, BytesMut};
use std::io::{Error, ErrorKind};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::codec::{Decoder, Encoder};

use super::{MAX_DISCOVERY_PACKET_SIZE, MIN_DISCOVERY_PACKET_SIZE};

/// Maximum number of received discovery datagrams that may be queued for, or under,
/// processing by the discovery actor at once.
pub const MAX_BUFFERED_DISCOVERY_PACKETS: usize = 256;

/// One admitted datagram, owning both its payload and its ingress permit.
///
/// Dropping it, at any point and for any reason (handled, cancelled, actor gone),
/// returns the permit.
#[derive(Debug)]
pub struct IngressDatagram {
    data: Bytes,
    permit: OwnedSemaphorePermit,
}

impl IngressDatagram {
    pub fn data(&self) -> &Bytes {
        &self.data
    }

    /// Splits the datagram into its payload and the permit that bounds it.
    pub fn into_parts(self) -> (Bytes, OwnedSemaphorePermit) {
        (self.data, self.permit)
    }
}

/// A receive-only codec admitting a bounded number of discovery datagrams.
#[derive(Debug, Clone)]
pub struct DiscriminatingCodec {
    permits: Arc<Semaphore>,
}

impl DiscriminatingCodec {
    /// A codec with its own pool of [`MAX_BUFFERED_DISCOVERY_PACKETS`] permits.
    pub fn new() -> Self {
        Self::with_permits(Arc::new(Semaphore::new(MAX_BUFFERED_DISCOVERY_PACKETS)))
    }

    /// A codec drawing on an existing permit pool.
    pub fn with_permits(permits: Arc<Semaphore>) -> Self {
        Self { permits }
    }

    /// Permits currently free, that is, datagrams that may still be admitted.
    pub fn available_permits(&self) -> usize {
        self.permits.available_permits()
    }

    /// Decodes one received datagram, as [`Decoder::decode`] does.
    ///
    /// The input is always consumed: rejected and admitted datagrams alike leave
    /// `src` empty, so the next datagram starts from a clean buffer.
    pub fn decode_datagram(&mut self, src: &mut BytesMut) -> Option<IngressDatagram> {
        Decoder::decode(self, src).unwrap_or(None)
    }
}

impl Default for DiscriminatingCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder for DiscriminatingCodec {
    type Item = IngressDatagram;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let len = src.len();

        if !(MIN_DISCOVERY_PACKET_SIZE..=MAX_DISCOVERY_PACKET_SIZE).contains(&len) {
            src.clear();
            return Ok(None);
        }

        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            src.clear();
            return Ok(None);
        };

        let data = Bytes::copy_from_slice(src.as_ref());
        src.clear();

        Ok(Some(IngressDatagram { data, permit }))
    }
}

impl Encoder<BytesMut> for DiscriminatingCodec {
    type Error = std::io::Error;

    fn encode(&mut self, _item: BytesMut, _dst: &mut BytesMut) -> Result<(), Self::Error> {
        Err(Error::new(
            ErrorKind::Unsupported,
            "DiscriminatingCodec is receive-only; each protocol handles its own encoding",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn datagram(len: usize, fill: u8) -> BytesMut {
        BytesMut::from(vec![fill; len].as_slice())
    }

    /// A reusable receive buffer like the one `UdpFramed` keeps.
    fn receive_buffer() -> BytesMut {
        BytesMut::with_capacity(64 * 1024)
    }

    fn load(buffer: &mut BytesMut, len: usize, fill: u8) {
        buffer.clear();
        buffer.extend_from_slice(&vec![fill; len]);
    }

    #[test]
    fn size_boundaries_have_the_intended_outcomes() {
        let mut codec = DiscriminatingCodec::new();
        for (len, admitted) in [(62, false), (63, true), (1280, true), (1281, false)] {
            let mut src = datagram(len, 0xab);
            let decoded = codec.decode_datagram(&mut src);
            assert_eq!(
                decoded.is_some(),
                admitted,
                "DISCOVERY_SIZE_BOUND: a {len}-byte datagram must be {}",
                if admitted { "admitted" } else { "rejected" }
            );
            assert!(src.is_empty(), "every outcome must consume the input");
            if let Some(datagram) = decoded {
                assert_eq!(datagram.data().len(), len);
            }
        }
    }

    #[test]
    fn the_smallest_signed_discv4_message_is_admitted() {
        use crate::discv4::messages::{ENRRequestMessage, Message, Packet};
        // ENRRequest holds nothing but an expiration. Hash, signature and type alone take
        // the 98 bytes below which a datagram is never discv4.
        let signer = secp256k1::SecretKey::from_slice(&[6u8; 32]).unwrap();
        let mut src = BytesMut::new();
        Message::ENRRequest(ENRRequestMessage::new(1)).encode_with_header(&mut src, &signer);
        assert!(src.len() > 98 && src.len() < 110);

        let admitted = DiscriminatingCodec::new()
            .decode_datagram(&mut src)
            .expect("a valid discv4 packet must be admitted");
        assert!(crate::discovery::is_discv4_packet(admitted.data()));
        let packet = Packet::decode(admitted.data()).unwrap();
        assert!(matches!(packet.get_message(), Message::ENRRequest(_)));
    }

    #[test]
    fn ingress_owns_tight_payload() {
        let mut codec = DiscriminatingCodec::new();
        let mut buffer = receive_buffer();
        let buffer_start = buffer.as_ptr();
        let buffer_capacity = buffer.capacity();

        let mut retained = Vec::new();
        for fill in 0..4u8 {
            load(&mut buffer, MAX_DISCOVERY_PACKET_SIZE, fill);
            let datagram = codec
                .decode_datagram(&mut buffer)
                .expect("INGRESS_STORAGE_ALIAS: a maximum-sized datagram must be admitted");
            let payload = datagram.data();
            let payload_range = payload.as_ptr_range();
            let buffer_range = buffer_start..buffer_start.wrapping_add(buffer_capacity);
            assert!(
                !buffer_range.contains(&payload_range.start),
                "INGRESS_STORAGE_ALIAS: the admitted payload must not alias the receive buffer"
            );
            assert_eq!(
                payload.as_ref(),
                vec![fill; MAX_DISCOVERY_PACKET_SIZE].as_slice(),
                "INGRESS_STORAGE_ALIAS: the payload must equal the received bytes"
            );
            retained.push(datagram);
        }

        // Reusing the receive buffer must neither reallocate it nor alter what was kept.
        load(&mut buffer, MAX_DISCOVERY_PACKET_SIZE, 0xff);
        assert_eq!(
            buffer.as_ptr(),
            buffer_start,
            "INGRESS_STORAGE_ALIAS: the receive buffer must stay in place"
        );
        assert!(
            buffer.capacity() >= buffer_capacity / 2,
            "INGRESS_STORAGE_ALIAS: the receive buffer must keep its allocation"
        );
        for (fill, datagram) in retained.iter().enumerate() {
            let fill = u8::try_from(fill).expect("small index");
            assert!(
                datagram.data().iter().all(|byte| *byte == fill),
                "INGRESS_STORAGE_ALIAS: reusing the receive buffer changed a retained packet"
            );
        }
    }

    #[test]
    fn saturation_drops_without_admitting_and_recovers() {
        let mut codec = DiscriminatingCodec::new();
        let mut held = Vec::new();
        for _ in 0..MAX_BUFFERED_DISCOVERY_PACKETS {
            let mut src = datagram(100, 7);
            held.push(
                codec
                    .decode_datagram(&mut src)
                    .expect("capacity must admit the first datagrams"),
            );
        }
        assert_eq!(codec.available_permits(), 0);

        let mut src = datagram(100, 8);
        assert!(
            codec.decode_datagram(&mut src).is_none(),
            "a saturated codec must not admit more datagrams"
        );
        assert!(src.is_empty(), "a dropped datagram must still be consumed");

        held.pop();
        assert_eq!(codec.available_permits(), 1);
        let mut src = datagram(100, 9);
        assert!(
            codec.decode_datagram(&mut src).is_some(),
            "releasing a permit must restore admission"
        );
    }

    #[test]
    fn oversized_input_is_cleared_and_the_next_packet_decodes() {
        let mut codec = DiscriminatingCodec::new();
        let mut buffer = receive_buffer();
        load(&mut buffer, 4096, 1);
        assert!(codec.decode_datagram(&mut buffer).is_none());
        assert!(buffer.is_empty());
        load(&mut buffer, 200, 2);
        let next = codec
            .decode_datagram(&mut buffer)
            .expect("the next legitimate datagram must decode");
        assert_eq!(next.data().len(), 200);
    }
}
