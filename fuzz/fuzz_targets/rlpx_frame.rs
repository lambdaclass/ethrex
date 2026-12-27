#![no_main]
//! The RLPx frame decoder of an established session, fed what a peer writes to the socket.
//!
//! The session keys are fixed (`FrameHarness`), and the harness seals the fuzzer's frames
//! as the peer would, so header parsing, the frame-size bound, body decryption, the
//! message id and the message decoders all run on fuzzer-chosen plaintext instead of
//! stopping at the MAC check.
//!
//! Input: `eth selector || snap selector || read size || record*`, where each record is
//! `kind || u16 length || bytes`:
//! - kind 0: `message id || payload`; the payload is snappy-compressed and the frame body
//!   is `rlp(message id) || compressed`, a well-formed eth/snap message;
//! - kind 1: the frame body as is, under a header carrying its true size;
//! - kind 2: `header (16 bytes) || body`, sealed without checking the header's frame size;
//! - kind 3: raw bytes appended to the wire unsealed (bad MACs, truncation).
//!
//! The wire is then delivered to the decoder `read size` bytes at a time, as TCP reads
//! arrive, until it errors (the connection would drop) or runs out of bytes.

use bytes::BytesMut;
use ethrex_fuzz::{take, take_record};
use ethrex_p2p::rlpx::{
    connection::fuzzing::FrameHarness, message::Message, utils::snappy_compress,
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let [eth, snap, read_size, rest @ ..] = data else {
        return;
    };
    let mut data: &[u8] = rest;
    let (eth, snap) = (
        ethrex_fuzz::eth_version(*eth),
        ethrex_fuzz::snap_version(*snap),
    );
    let mut harness = FrameHarness::new(eth, snap);
    let mut wire = Vec::new();

    while let Some((kind, rest)) = data.split_first() {
        data = rest;
        let record = take_record(&mut data);
        let body = match kind % 4 {
            0 => {
                let [msg_id, payload @ ..] = record else {
                    continue;
                };
                let Ok(compressed) = snappy_compress(payload.to_vec()) else {
                    continue;
                };
                let mut body = msg_id.encode_to_vec();
                body.extend_from_slice(&compressed);
                body
            }
            1 => record.to_vec(),
            2 => {
                let mut record = record;
                let header = take(&mut record, 16);
                let mut header_bytes = [0; 16];
                header_bytes[..header.len()].copy_from_slice(header);
                wire.extend(harness.seal(header_bytes, record.to_vec()));
                continue;
            }
            _ => {
                wire.extend_from_slice(record);
                continue;
            }
        };
        // A response to a request the node never sent is dropped unread; mark it as awaited
        // so the response decoders are reached too.
        if let Ok((msg_id, payload)) = u8::decode_unfinished(&body)
            && let Ok(Some(id)) = Message::routed_response_id(msg_id, payload, eth, snap)
        {
            harness.expect_response(id);
        }
        let header =
            FrameHarness::header_for(body.len(), [0xc2, 0x80, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        wire.extend(harness.seal(header, body));
    }

    let read_size = usize::from(*read_size).max(1) * 16;
    let mut buffer = BytesMut::new();
    for chunk in wire.chunks(read_size) {
        buffer.extend_from_slice(chunk);
        loop {
            match harness.decode(&mut buffer) {
                Ok(Some(message)) => {
                    let mut out = Vec::new();
                    let _ = message.encode(&mut out, eth);
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
});
