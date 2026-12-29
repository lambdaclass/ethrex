use std::{
    collections::VecDeque,
    sync::{Arc, RwLock},
};

use crate::rlpx::{
    error::PeerConnectionError,
    message::{self as rlpx, EthCapVersion, SnapCapVersion},
    utils::ecdh_xchng,
};

use super::handshake::{LocalState, RemoteState};
use crate::snap::telemetry::{WIRE_BYTES, WireKind};
use aes::{
    Aes256Enc,
    cipher::{BlockEncrypt as _, KeyInit as _, KeyIvInit, StreamCipher as _},
};
use bytes::{Buf, BytesMut};
use ethrex_common::{
    H128, H256,
    utils::{keccak, truncate_array},
};
use ethrex_crypto::keccak::{Keccak256, keccak_hash};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode as _};
use hmac::digest::{CtOutput, OutputSizeUser, consts::U16};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Decoder, Encoder, Framed};

// max RLPx Message size
// Taken from https://github.com/ethereum/go-ethereum/blob/82e963e5c981e36dc4b607dd0685c64cf4aabea8/p2p/rlpx/rlpx.go#L152
const MAX_MESSAGE_SIZE: u32 = 0xFFFFFF;

/// Cap incremental buffer reservation per `Decoder::decode` call so a 32-byte header
/// advertising a 16 MiB frame cannot eagerly allocate 16 MiB before payload bytes arrive.
const MAX_DECODE_RESERVE_STEP: usize = 64 * 1024;

/// Once the read buffer drains after a frame, replace it if its retained capacity exceeds
/// this threshold so a single large frame does not permanently pin megabytes on an idle peer.
const MAX_IDLE_BUFFER_CAPACITY: usize = 256 * 1024;

/// AES-256 in CTR mode, the whole IV being the counter (NIST SP 800-38A).
type Aes256Ctr128BE = ctr::Ctr128BE<aes::Aes256>;

/// The output size of a frame's header and body MACs, for [`CtOutput`].
struct FrameMac;

impl OutputSizeUser for FrameMac {
    type OutputSize = U16;
}

/// Compares MACs in constant time, so the time a frame takes to be rejected does not tell a
/// peer how much of a forged MAC is right.
fn macs_match(received: &[u8], expected: [u8; 16]) -> bool {
    <[u8; 16]>::try_from(received).is_ok_and(|received| {
        CtOutput::<FrameMac>::new(received.into()) == CtOutput::new(expected.into())
    })
}

/// A request id is forgotten once this many newer requests were sent: requests are answered
/// or time out long before that many more go out on one connection.
const MAX_AWAITED_RESPONSES: usize = 1024;

/// Resolution of a routed response ID checked BEFORE decompressing/decoding the payload.
#[derive(Debug)]
struct BudgetRegistration {
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    expected_kind: Option<crate::rlpx::message::ExpectedResponseKind>,
}

/// A request whose response has not arrived yet.
#[derive(Debug)]
struct AwaitedRequest {
    budget: Option<BudgetRegistration>,
    /// See [`rlpx::Message::max_receipts_lists`].
    max_receipts_lists: usize,
}

#[derive(Debug)]
enum AwaitedStatus {
    /// Request is still live and awaited by a caller holding an optional shared response-budget
    /// registration (including expected response variant) transferred into the decoder +
    /// `IncomingMessage` (P1-2).
    Active(AwaitedRequest),
    /// Request timed out or was cancelled (e.g. hedge winner); drop response unread without
    /// decompressing, decoding, or disconnecting the peer (P1-2).
    Cancelled,
    /// Response ID was never requested by this connection (unsolicited protocol violation).
    Unknown,
}

/// Ids of the requests sent on this connection whose responses are matched by id
/// ([`rlpx::Message::routed_request_id`]) and have not arrived yet. Shared with `PeerConnection`
/// and `Established` so:
/// 1. Cancellation/timeout removes an id synchronously BEFORE the worker drops its response
///    memory reservation, preventing late/cancelled responses from decompressing or decoding.
/// 2. If decoding already claimed an active id concurrently with cancellation, the decoder and
///    `IncomingMessage` retain a shared `Arc<OwnedSemaphorePermit>` until the decoded message is
///    consumed or dropped (P1-2).
#[derive(Debug, Default)]
pub(crate) struct AwaitedResponses {
    ids: FxHashMap<u64, AwaitedRequest>,
    order: VecDeque<u64>,
    cancelled_ids: FxHashSet<u64>,
    cancelled_order: VecDeque<u64>,
    decoded_budgets: FxHashMap<u64, Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl AwaitedResponses {
    /// Register an active request id together with its expected response variant and shared
    /// response-budget reservation BEFORE sending the request (P1-2).
    pub(crate) fn register_budget(
        &mut self,
        id: u64,
        expected_kind: Option<crate::rlpx::message::ExpectedResponseKind>,
        permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    ) {
        if self.cancelled_ids.contains(&id) {
            return;
        }
        let is_new = !self.ids.contains_key(&id);
        self.ids.insert(
            id,
            AwaitedRequest {
                budget: Some(BudgetRegistration {
                    permit,
                    expected_kind,
                }),
                // Set by `insert` when the request is sent.
                max_receipts_lists: 0,
            },
        );
        if is_new {
            self.order.push_back(id);
            if self.order.len() > MAX_AWAITED_RESPONSES
                && let Some(oldest) = self.order.pop_front()
            {
                self.ids.remove(&oldest);
            }
        }
    }

    pub(crate) fn insert(&mut self, id: u64, max_receipts_lists: usize) {
        // If the caller already cancelled/timed out before the outbound writer encoded this
        // request, keep it in `cancelled_ids` so the late reply is still dropped unread.
        if self.cancelled_ids.contains(&id) {
            return;
        }
        if let Some(request) = self.ids.get_mut(&id) {
            request.max_receipts_lists = max_receipts_lists;
            return;
        }
        self.ids.insert(
            id,
            AwaitedRequest {
                budget: None,
                max_receipts_lists,
            },
        );
        self.order.push_back(id);
        if self.order.len() > MAX_AWAITED_RESPONSES
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
    }

    /// Synchronously mark `id` as cancelled/timed out (releasing any unclaimed budget hold) so any
    /// late response is dropped at the codec boundary BEFORE decompression or RLP decoding.
    pub(crate) fn cancel(&mut self, id: u64) {
        self.ids.remove(&id);
        if self.cancelled_ids.insert(id) {
            self.cancelled_order.push_back(id);
            if self.cancelled_order.len() > MAX_AWAITED_RESPONSES
                && let Some(oldest) = self.cancelled_order.pop_front()
            {
                self.cancelled_ids.remove(&oldest);
            }
        }
    }

    /// Consumes `id`, returning its shared budget reservation if active, or Cancelled/Unknown.
    fn take(&mut self, id: u64) -> AwaitedStatus {
        if let Some(request) = self.ids.remove(&id) {
            AwaitedStatus::Active(request)
        } else if self.cancelled_ids.remove(&id) {
            AwaitedStatus::Cancelled
        } else {
            AwaitedStatus::Unknown
        }
    }

    fn push_decoded_budget(&mut self, id: u64, budget: Arc<tokio::sync::OwnedSemaphorePermit>) {
        self.decoded_budgets.insert(id, budget);
    }

    pub(crate) fn take_decoded_budget(
        &mut self,
        id: u64,
    ) -> Option<Arc<tokio::sync::OwnedSemaphorePermit>> {
        self.decoded_budgets.remove(&id)
    }

    /// Releases all retained response-budget permits on connection teardown so a closed
    /// `PeerConnection` handle can never strand permits even if it outlives the socket.
    pub(crate) fn clear_budgets(&mut self) {
        self.decoded_budgets.clear();
        for request in self.ids.values_mut() {
            request.budget = None;
        }
    }
}

pub struct RLPxCodec {
    pub(crate) mac_key: H256,
    pub(crate) ingress_mac: Keccak256,
    pub(crate) egress_mac: Keccak256,
    pub(crate) ingress_aes: Aes256Ctr128BE,
    pub(crate) egress_aes: Aes256Ctr128BE,
    pub(crate) eth_version: Arc<RwLock<EthCapVersion>>,
    pub(crate) snap_version: Arc<RwLock<Option<SnapCapVersion>>>,
    awaited_responses: Arc<std::sync::Mutex<AwaitedResponses>>,
}

impl RLPxCodec {
    pub(crate) fn new(
        local_state: &LocalState,
        remote_state: &RemoteState,
        hashed_nonces: [u8; 32],
        eth_version: Arc<RwLock<EthCapVersion>>,
        snap_version: Arc<RwLock<Option<SnapCapVersion>>>,
    ) -> Result<Self, PeerConnectionError> {
        let ephemeral_key_secret =
            ecdh_xchng(&local_state.ephemeral_key, &remote_state.ephemeral_key).map_err(
                |error| {
                    PeerConnectionError::CryptographyError(format!(
                        "Invalid generated ephemeral key secret: {error}"
                    ))
                },
            )?;

        // shared-secret = keccak256(ephemeral-key || keccak256(nonce || initiator-nonce))
        let shared_secret = keccak_hash([ephemeral_key_secret, hashed_nonces].concat());
        // aes-secret = keccak256(ephemeral-key || shared-secret)
        let aes_key = keccak([ephemeral_key_secret, shared_secret].concat());
        // mac-secret = keccak256(ephemeral-key || aes-secret)
        let mac_key = keccak([ephemeral_key_secret, aes_key.0].concat());

        // egress-mac = keccak256.init((mac-secret ^ remote-nonce) || auth)
        let egress_mac = Keccak256::default()
            .update(mac_key ^ remote_state.nonce)
            .update(&local_state.init_message);

        // ingress-mac = keccak256.init((mac-secret ^ initiator-nonce) || ack)
        let ingress_mac = Keccak256::default()
            .update(mac_key ^ local_state.nonce)
            .update(&remote_state.init_message);

        let ingress_aes = <Aes256Ctr128BE as KeyIvInit>::new(&aes_key.0.into(), &[0; 16].into());
        let egress_aes = ingress_aes.clone();
        Ok(Self {
            mac_key,
            ingress_mac,
            egress_mac,
            ingress_aes,
            egress_aes,
            eth_version,
            snap_version,
            awaited_responses: Arc::new(std::sync::Mutex::new(AwaitedResponses::default())),
        })
    }

    pub(crate) fn with_awaited_responses(
        mut self,
        awaited_responses: Arc<std::sync::Mutex<AwaitedResponses>>,
    ) -> Self {
        self.awaited_responses = awaited_responses;
        self
    }
}

// Manual implementation as Aes256Ctr128BE does not implement Debug traits
impl std::fmt::Debug for RLPxCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RLPxCodec")
            .field("mac_key", &self.mac_key)
            .field("ingress_mac", &"ingress_mac")
            .field("egress_mac", &"egress_mac")
            .field("ingress_aes", &"Aes256Ctr128BE")
            .field("egress_aes", &"Aes256Ctr128BE")
            .field("eth_version", &self.eth_version)
            .field("snap_version", &self.snap_version)
            .finish()
    }
}

impl Decoder for RLPxCodec {
    type Item = rlpx::Message;

    type Error = PeerConnectionError;

    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let mac_aes_cipher = Aes256Enc::new_from_slice(&self.mac_key.0)?;

        loop {
            // Receive the message's frame header
            if src.len() < 32 {
                // Not enough data to read the frame header.
                return Ok(None);
            }
            let mut frame_header = [0; 32];
            frame_header.copy_from_slice(&src[..32]);

            // Both are padded to the block's size (16 bytes)
            let (header_ciphertext, header_mac) =
                frame_header.split_at_mut_checked(16).ok_or_else(|| {
                    PeerConnectionError::CryptographyError("Invalid frame header length".to_owned())
                })?;

            // Validate MAC header
            // header-mac-seed = aes(mac-secret, keccak256.digest(egress-mac)[:16]) ^ header-ciphertext
            let header_mac_seed = {
                let mac_digest: [u8; 16] = truncate_array(self.ingress_mac.clone().finalize());
                let mut seed = mac_digest.into();
                mac_aes_cipher.encrypt_block(&mut seed);
                (H128(seed.into())
                    ^ H128(header_ciphertext.try_into().map_err(|_| {
                        PeerConnectionError::CryptographyError(
                            "Invalid header ciphertext length".to_owned(),
                        )
                    })?))
                .0
            };

            // ingress-mac = keccak256.update(ingress-mac, header-mac-seed)
            // Use temporary value as it can be discarded if the buffer does not contain yet the full message
            let mut temp_ingress_mac = self.ingress_mac.clone();
            temp_ingress_mac.update(header_mac_seed);

            // header-mac = keccak256.digest(egress-mac)[:16]
            let expected_header_mac = H128(truncate_array(temp_ingress_mac.clone().finalize()));

            if !macs_match(header_mac, expected_header_mac.0) {
                return Err(PeerConnectionError::InvalidMessageFrame(
                    "Mismatched header mac".to_string(),
                ));
            }

            let header_text = header_ciphertext;
            // Use temporary value as it can be discarded if the buffer does not contain yet the full message
            let mut temp_ingress_aes = self.ingress_aes.clone();
            temp_ingress_aes.try_apply_keystream(header_text)?;

            if header_text.len() < 3 {
                return Err(PeerConnectionError::CryptographyError(
                    "Invalid header text length".to_owned(),
                ));
            }

            let frame_size =
                u32::from_be_bytes([0, header_text[0], header_text[1], header_text[2]]);

            // Check that the size is not too large to avoid a denial of
            // service attack where the server runs out of memory. The limit is on the frame
            // before its padding, which takes the largest frames past it.
            if frame_size > MAX_MESSAGE_SIZE {
                return Err(PeerConnectionError::InvalidMessageLength);
            }
            let padded_size = frame_size.next_multiple_of(16);

            let total_message_size = (32 + padded_size + 16) as usize;

            if src.len() < total_message_size {
                // The full frame has not yet arrived. Reserve at most one bounded chunk so a
                // 32-byte header declaring a 16 MiB frame cannot force an eager 16 MiB
                // allocation before payload bytes actually arrive over the socket.
                src.reserve((total_message_size - src.len()).min(MAX_DECODE_RESERVE_STEP));

                // We inform the Framed that we need more bytes to form the next
                // frame.
                return Ok(None);
            }

            // Use advance to modify src such that it no longer contains
            // this frame.
            let mut frame_data = src
                .get(32..total_message_size)
                .ok_or_else(|| {
                    PeerConnectionError::CryptographyError("Invalid frame data length".to_owned())
                })?
                .to_vec();
            src.advance(total_message_size);
            if src.is_empty() && src.capacity() > MAX_IDLE_BUFFER_CAPACITY {
                *src = BytesMut::new();
            }

            // The buffer contains the full message and will be consumed; update the ingress_mac and aes values
            self.ingress_mac = temp_ingress_mac.clone();
            self.ingress_aes = temp_ingress_aes;

            let (frame_ciphertext, frame_mac) = frame_data
                .split_at_mut_checked(padded_size as usize)
                .ok_or_else(|| {
                    PeerConnectionError::CryptographyError("Invalid frame data length".to_owned())
                })?;

            // check MAC
            self.ingress_mac.update(&frame_ciphertext);
            let frame_mac_seed = {
                let mac_digest: [u8; 16] = truncate_array(self.ingress_mac.clone().finalize());
                let mut seed = mac_digest.into();
                mac_aes_cipher.encrypt_block(&mut seed);
                (H128(seed.into()) ^ H128(mac_digest)).0
            };
            self.ingress_mac.update(frame_mac_seed);
            let expected_frame_mac: [u8; 16] = truncate_array(self.ingress_mac.clone().finalize());

            if !macs_match(frame_mac, expected_frame_mac) {
                return Err(PeerConnectionError::InvalidMessageFrame(
                    "Mismatched frame mac".to_string(),
                ));
            }

            // decrypt frame
            self.ingress_aes.try_apply_keystream(frame_ciphertext)?;

            let (frame_data, _padding) = frame_ciphertext
                .split_at_checked(frame_size as usize)
                .ok_or_else(|| {
                    PeerConnectionError::CryptographyError("Invalid frame size".to_owned())
                })?;

            let (msg_id, msg_data): (u8, _) = RLPDecode::decode_unfinished(frame_data)?;
            let eth_ver = *self
                .eth_version
                .read()
                .map_err(|err| PeerConnectionError::InternalError(err.to_string()))?;
            let snap_ver = *self
                .snap_version
                .read()
                .map_err(|err| PeerConnectionError::InternalError(err.to_string()))?;
            // The connection matches a response to its request only after decoding it, and
            // decoding can take tens of times the message's size in memory (a one-byte storage
            // key becomes a 32-byte `U256`). Unrequested responses fail the connection, while
            // responses to already-cancelled/timed-out requests are dropped unread BEFORE
            // decompression/decoding so they never escape caller response budgets (P1-2).
            let mut active_budget_hold: Option<(u64, Arc<tokio::sync::OwnedSemaphorePermit>)> =
                None;
            let mut max_receipts_lists = 0;
            if let Some((id, resp_kind)) =
                rlpx::Message::routed_response_info(msg_id, msg_data, eth_ver, snap_ver)?
            {
                let status = self
                    .awaited_responses
                    .lock()
                    .map_err(|err| PeerConnectionError::InternalError(err.to_string()))?
                    .take(id);
                match status {
                    AwaitedStatus::Active(request) => {
                        max_receipts_lists = request.max_receipts_lists;
                        if let Some(reg) = request.budget {
                            if reg.expected_kind.is_some() && reg.expected_kind != resp_kind {
                                return Err(PeerConnectionError::InvalidMessageFrame(format!(
                                    "unexpected response message id {msg_id} for budgeted request id {id}"
                                )));
                            }
                            active_budget_hold = Some((id, reg.permit));
                        }
                    }
                    AwaitedStatus::Cancelled => {
                        WIRE_BYTES.record(WireKind::Discarded, u64::from(frame_size));
                        continue;
                    }
                    AwaitedStatus::Unknown => {
                        return Err(PeerConnectionError::ExpectedRequestId(format!(
                            "unrequested response with message id {msg_id} and request id {id}"
                        )));
                    }
                }
            }
            WIRE_BYTES.record(wire_kind(msg_id, eth_ver), u64::from(frame_size));
            // Hold `active_budget_hold` on the stack across `Message::decode` so concurrent
            // caller cancellation cannot release the semaphore permits while decoding is live,
            // then transfer ownership to `IncomingMessage` via `push_decoded_budget` (P1-2)!
            let decoded = rlpx::Message::decode_with_max_receipts_lists(
                msg_id,
                msg_data,
                eth_ver,
                snap_ver,
                max_receipts_lists,
            )?;
            if let Some((id, budget)) = active_budget_hold
                && decoded.request_id() == Some(id)
            {
                self.awaited_responses
                    .lock()
                    .map_err(|err| PeerConnectionError::InternalError(err.to_string()))?
                    .push_decoded_budget(id, budget);
            }
            return Ok(Some(decoded));
        }
    }

    fn framed<S: AsyncRead + AsyncWrite + Sized>(self, io: S) -> Framed<S, Self>
    where
        Self: Sized,
    {
        Framed::new(io, self)
    }
}

fn wire_kind(msg_id: u8, eth_version: EthCapVersion) -> WireKind {
    if let Some(code) = msg_id.checked_sub(eth_version.snap_capability_offset()) {
        return match code {
            1 => WireKind::Accounts,
            3 => WireKind::Storage,
            5 => WireKind::Codes,
            _ => WireKind::OtherSnap,
        };
    }
    match msg_id.checked_sub(eth_version.eth_capability_offset()) {
        Some(0x04) => WireKind::Headers,
        Some(0x02 | 0x08 | 0x0a) => WireKind::Transactions,
        _ => WireKind::OtherEth,
    }
}

impl Encoder<rlpx::Message> for RLPxCodec {
    type Error = PeerConnectionError;

    #[allow(clippy::as_conversions)]
    fn encode(&mut self, message: rlpx::Message, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        if let Some(id) = message.routed_request_id() {
            self.awaited_responses
                .lock()
                .map_err(|err| PeerConnectionError::InternalError(err.to_string()))?
                .insert(id, message.max_receipts_lists());
        }
        let mut frame_data = vec![];
        message.encode(
            &mut frame_data,
            *self
                .eth_version
                .read()
                .map_err(|err| PeerConnectionError::InternalError(err.to_string()))?,
        )?;

        // The frame header carries the size in 3 bytes, and peers reject frames above
        // MAX_MESSAGE_SIZE: refuse to send one rather than announce a truncated size.
        if frame_data.len() > MAX_MESSAGE_SIZE as usize {
            return Err(PeerConnectionError::InvalidMessageLength);
        }

        // header = frame-size || header-data || header-padding
        let mut header = Vec::with_capacity(32);
        let frame_size = frame_data.len().to_be_bytes();
        header.extend_from_slice(frame_size.get(5..8).ok_or_else(|| {
            PeerConnectionError::CryptographyError("Invalid frame size".to_owned())
        })?);

        // header-data = [capability-id, context-id]  (both always zero)
        let header_data = (0_u8, 0_u8);
        header_data.encode(&mut header);

        header.resize(16, 0);
        self.seal_frame(header, frame_data, buffer)
    }
}

impl RLPxCodec {
    /// Marks `id` as a request this connection sent, so the decoder decodes its response
    /// instead of dropping it unread.
    #[cfg(feature = "fuzzing")]
    pub(crate) fn expect_response(&mut self, id: u64) {
        if let Ok(mut awaited) = self.awaited_responses.lock() {
            awaited.insert(id, crate::rlpx::eth::receipts::MAX_RECEIPTS_BLOCK_LISTS);
        }
    }

    /// Encrypts and MACs one frame, `header` (16 plaintext bytes, frame-size first) followed by
    /// `frame_data` (padded here to a multiple of 16), and appends it to `buffer`.
    ///
    /// Split out of [`Encoder::encode`] so the fuzz harness can seal frames whose header does
    /// not match their body, which the encoder itself never produces.
    pub(crate) fn seal_frame(
        &mut self,
        mut header: Vec<u8>,
        mut frame_data: Vec<u8>,
        buffer: &mut BytesMut,
    ) -> Result<(), PeerConnectionError> {
        let mac_aes_cipher = Aes256Enc::new_from_slice(&self.mac_key.0)?;
        header.resize(16, 0);
        self.egress_aes
            .try_apply_keystream(header.get_mut(..16).ok_or_else(|| {
                PeerConnectionError::CryptographyError("Invalid header length".to_owned())
            })?)?;

        let header_mac_seed = {
            let mac_digest: [u8; 16] = truncate_array(self.egress_mac.clone().finalize());
            let mut seed = mac_digest.into();
            mac_aes_cipher.encrypt_block(&mut seed);
            let header_data = header
                .get(..16)
                .ok_or_else(|| {
                    PeerConnectionError::CryptographyError("Invalid header length".to_owned())
                })?
                .try_into()
                .map_err(|_| {
                    PeerConnectionError::CryptographyError("Invalid header length".to_owned())
                })?;
            H128(seed.into()) ^ H128(header_data)
        };
        self.egress_mac.update(header_mac_seed);
        let header_mac = self.egress_mac.clone().finalize();
        let header_mac_data: [u8; 16] = truncate_array(header_mac);
        header.extend_from_slice(&header_mac_data);

        // Write header
        buffer.extend_from_slice(&header);

        // Pad to next multiple of 16
        frame_data.resize(frame_data.len().next_multiple_of(16), 0);
        self.egress_aes.try_apply_keystream(&mut frame_data)?;
        let frame_ciphertext = frame_data;

        // Write frame
        buffer.extend_from_slice(&frame_ciphertext);

        // Compute frame-mac
        self.egress_mac.update(&frame_ciphertext);

        // frame-mac-seed = aes(mac-secret, keccak256.digest(egress-mac)[:16]) ^ keccak256.digest(egress-mac)[:16]
        let frame_mac_seed = {
            let mac_digest: [u8; 16] = truncate_array(self.egress_mac.clone().finalize());
            let mut seed = mac_digest.into();
            mac_aes_cipher.encrypt_block(&mut seed);
            (H128(seed.into()) ^ H128(mac_digest)).0
        };
        self.egress_mac.update(frame_mac_seed);
        let frame_mac = self.egress_mac.clone().finalize();

        // Write frame-mac
        buffer.extend_from_slice(&frame_mac[..16]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::{
        eth::{
            block_access_lists::{BLOCK_ACCESS_LIST_LIMIT, BlockAccessLists, GetBlockAccessLists},
            blocks::{BlockHeaders, GetBlockBodies},
            receipts::{GetReceipts70, Receipts70},
        },
        message::{Message, RLPxMessage as _},
        p2p::PingMessage,
        snap::{Snap2BlockAccessLists, Snap2GetBlockAccessLists},
        utils::snappy_compress,
    };
    use ethrex_common::{
        H512,
        types::{
            Receipt, TxType,
            block_access_list::{AccountChanges, BlockAccessList},
        },
    };
    use ethrex_rlp::{error::RLPDecodeError, structs::Encoder as RlpEncoder};
    use secp256k1::SecretKey;

    /// Both ends of one connection, speaking eth/71 and snap/2.
    fn codec_pair() -> (RLPxCodec, RLPxCodec) {
        let key_a = SecretKey::from_byte_array(&[1; 32]).unwrap();
        let key_b = SecretKey::from_byte_array(&[2; 32]).unwrap();
        let (nonce_a, nonce_b) = (H256([3; 32]), H256([4; 32]));
        let (init_a, init_b) = (vec![5; 8], vec![6; 8]);
        let hashed_nonces = keccak_hash([nonce_b.0, nonce_a.0].concat());
        let codec = |local_key: SecretKey,
                     local_nonce,
                     local_init: &[u8],
                     remote_key: SecretKey,
                     remote_nonce,
                     remote_init: &[u8]| {
            RLPxCodec::new(
                &LocalState {
                    nonce: local_nonce,
                    ephemeral_key: local_key,
                    init_message: local_init.to_vec(),
                },
                &RemoteState {
                    public_key: H512::zero(),
                    nonce: remote_nonce,
                    ephemeral_key: remote_key.public_key(secp256k1::SECP256K1),
                    init_message: remote_init.to_vec(),
                },
                hashed_nonces,
                Arc::new(RwLock::new(EthCapVersion::V71)),
                Arc::new(RwLock::new(Some(SnapCapVersion::V2))),
            )
            .unwrap()
        };
        (
            codec(key_a, nonce_a, &init_a, key_b, nonce_b, &init_b),
            codec(key_b, nonce_b, &init_b, key_a, nonce_a, &init_a),
        )
    }

    fn deliver(
        from: &mut RLPxCodec,
        to: &mut RLPxCodec,
        message: Message,
    ) -> Result<Option<Message>, PeerConnectionError> {
        let mut wire = BytesMut::new();
        from.encode(message, &mut wire).unwrap();
        to.decode(&mut wire)
    }

    /// The counter of the frame cipher is its whole 16-byte IV, as for the handshake: a carry
    /// out of the low 8 bytes goes into the high 8. Frames start from a zero IV, so this
    /// checks the cipher itself.
    #[test]
    fn frame_cipher_carries_the_counter_into_the_high_half_of_the_iv() {
        use aes::cipher::{BlockEncrypt as _, KeyInit as _, StreamCipher as _};

        let key = [9; 32];
        let mut iv = [0xff; 16];
        iv[..8].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 7]);
        let mut keystream = [0; 64];
        Aes256Ctr128BE::new(&key.into(), &iv.into()).apply_keystream(&mut keystream);

        let block_cipher = aes::Aes256::new(&key.into());
        for (i, block) in keystream.chunks(16).enumerate() {
            let counter = u128::from_be_bytes(iv).wrapping_add(i as u128);
            let mut expected = counter.to_be_bytes().into();
            block_cipher.encrypt_block(&mut expected);
            assert_eq!(block, expected.as_slice(), "block {i}");
        }
    }

    /// The frame size field has 3 bytes, and the encoder sends frames of every size it holds.
    /// The padding of the largest ones takes them past [`MAX_MESSAGE_SIZE`], which bounds the
    /// frame alone.
    #[test]
    fn the_largest_frames_are_decoded() {
        for size in [0xFF_FFF0_u32, 0xFF_FFF1, MAX_MESSAGE_SIZE] {
            let (mut a, mut b) = codec_pair();
            // Message id 0x0e is unused, so decoding gets past the frame and stops there.
            let mut frame = vec![0; size as usize];
            frame[0] = 0x0e;
            let mut wire = BytesMut::new();
            a.seal_frame(size.to_be_bytes()[1..].to_vec(), frame, &mut wire)
                .unwrap();
            assert!(
                matches!(
                    b.decode(&mut wire),
                    Err(PeerConnectionError::RLPDecodeError(
                        RLPDecodeError::MalformedData
                    ))
                ),
                "size {size:#x}"
            );
            assert!(wire.is_empty(), "size {size:#x}");
        }
    }

    /// A frame with any bit of its header MAC or body MAC flipped is rejected.
    #[test]
    fn a_frame_with_a_wrong_mac_is_rejected() {
        let (mut a, _) = codec_pair();
        let mut wire = BytesMut::new();
        a.encode(Message::Ping(PingMessage {}), &mut wire).unwrap();
        let wire = wire.to_vec();
        assert_eq!(wire.len(), 64);
        for start in [16, 48] {
            for bit in 0..16 * 8 {
                let mut forged = wire.clone();
                forged[start + bit / 8] ^= 0x80 >> (bit % 8);
                let (_, mut b) = codec_pair();
                assert!(
                    matches!(
                        b.decode(&mut BytesMut::from(forged.as_slice())),
                        Err(PeerConnectionError::InvalidMessageFrame(_))
                    ),
                    "MAC at {start}, bit {bit}"
                );
            }
        }
        let (_, mut b) = codec_pair();
        assert!(matches!(
            b.decode(&mut BytesMut::from(wire.as_slice())),
            Ok(Some(Message::Ping(_)))
        ));
    }

    fn bals() -> Vec<Option<BlockAccessList>> {
        let account = AccountChanges::new(ethrex_common::Address::from_low_u64_be(1));
        vec![Some(BlockAccessList::from_accounts(vec![account])), None]
    }

    /// A response SHALL be decoded only if this connection sent the request it answers, and
    /// only once.
    #[test]
    fn responses_are_decoded_only_for_requests_this_connection_sent() {
        let (mut a, mut b) = codec_pair();

        let unrequested = Message::BlockAccessLists(BlockAccessLists::new(7, bals()));
        assert!(matches!(
            deliver(&mut b, &mut a, unrequested),
            Err(PeerConnectionError::ExpectedRequestId(_))
        ));

        let request = Message::GetBlockAccessLists(GetBlockAccessLists {
            id: 7,
            block_hashes: vec![H256::zero(); 2],
        });
        assert!(matches!(
            deliver(&mut a, &mut b, request),
            Ok(Some(Message::GetBlockAccessLists(_)))
        ));
        let response = || Message::BlockAccessLists(BlockAccessLists::new(7, bals()));
        match deliver(&mut b, &mut a, response()) {
            Ok(Some(Message::BlockAccessLists(message))) => {
                assert_eq!(message.id, 7);
                assert_eq!(message.block_access_lists, bals());
            }
            other => panic!("the requested response must decode, got {other:?}"),
        }
        assert!(matches!(
            deliver(&mut b, &mut a, response()),
            Err(PeerConnectionError::ExpectedRequestId(_))
        ));
    }

    /// The snap/2 response takes the same path.
    #[test]
    fn snap2_responses_are_decoded_only_when_requested() {
        let (mut a, mut b) = codec_pair();
        let response = || {
            Message::Snap2BlockAccessLists(Snap2BlockAccessLists {
                id: 9,
                bals: bals(),
            })
        };
        assert!(matches!(
            deliver(&mut b, &mut a, response()),
            Err(PeerConnectionError::ExpectedRequestId(_))
        ));
        let request = Message::Snap2GetBlockAccessLists(Snap2GetBlockAccessLists {
            id: 9,
            block_hashes: vec![H256::zero(); 2],
            response_bytes: 2 * 1024 * 1024,
        });
        deliver(&mut a, &mut b, request).unwrap();
        assert!(matches!(
            deliver(&mut b, &mut a, response()),
            Ok(Some(Message::Snap2BlockAccessLists(_)))
        ));
    }

    /// An eth/70 `Receipts` response SHALL have at most one block list for each block that its
    /// request names, so the one that continues a split block has one. A longer response SHALL be
    /// refused before its lists are decoded, and so SHALL one to a request for something else.
    #[test]
    fn receipts_are_decoded_only_for_the_blocks_requested() {
        let get_receipts = |first_index: u64, blocks: usize| {
            let hashes = vec![H256::zero(); blocks];
            Message::GetReceipts70(GetReceipts70::new(5, first_index, hashes))
        };
        let get_bodies = Message::GetBlockBodies(GetBlockBodies {
            id: 5,
            block_hashes: vec![H256::zero()],
        });
        let list = vec![Receipt::new(TxType::EIP1559, true, 21_000, Vec::new())];
        for (request, max_lists) in [
            (get_receipts(1, 1), 1),
            (get_receipts(0, 3), 3),
            (get_bodies, 0),
        ] {
            for (lists, budgeted) in [
                (max_lists, false),
                (max_lists, true),
                (max_lists + 1, false),
                (max_lists + 1, true),
            ] {
                let (mut local, mut peer) = codec_pair();
                if budgeted {
                    let budget = Arc::new(tokio::sync::Semaphore::new(1));
                    let permit = Arc::new(budget.try_acquire_owned().unwrap());
                    let mut awaited = local.awaited_responses.lock().unwrap();
                    awaited.register_budget(5, None, permit);
                }
                deliver(&mut local, &mut peer, request.clone()).unwrap();
                let receipts = Receipts70::new(5, true, vec![list.clone(); lists]);
                match deliver(&mut peer, &mut local, Message::Receipts70(receipts)) {
                    Ok(Some(Message::Receipts70(response))) => {
                        assert!(lists <= max_lists, "{lists} lists for {request}");
                        assert_eq!(response.receipts, vec![list.clone(); lists]);
                    }
                    Err(PeerConnectionError::RLPDecodeError(error)) => {
                        assert!(lists > max_lists, "{lists} lists for {request}: {error}");
                        let reason = format!("exceeded maximum {max_lists} ");
                        assert!(error.to_string().contains(&reason), "{error}");
                    }
                    other => panic!("{lists} lists for {request}: {other:?}"),
                }
            }
        }
    }

    /// Reading a response's id SHALL NOT decode its body: a body that does not decode still
    /// yields the id.
    #[test]
    fn a_response_id_is_read_without_decoding_the_body() {
        let mut encoded = Vec::new();
        RlpEncoder::new(&mut encoded)
            .encode_field(&7u64)
            .encode_field(&bytes::Bytes::from_static(
                b"not a list of block access lists",
            ))
            .finish();
        let data = snappy_compress(encoded).unwrap();
        let code = EthCapVersion::V71.eth_capability_offset() + BlockAccessLists::CODE;

        assert!(Message::decode(code, &data, EthCapVersion::V71, None).is_err());
        assert_eq!(
            Message::routed_response_id(code, &data, EthCapVersion::V71, None).unwrap(),
            Some(7)
        );
    }

    /// Only a response the negotiated capabilities can carry SHALL be read as a routed
    /// response: block access lists from eth/71, and snap/2 access lists only over snap/2.
    #[test]
    fn routed_responses_follow_the_negotiated_capabilities() {
        let mut encoded = Vec::new();
        RlpEncoder::new(&mut encoded)
            .encode_field(&7u64)
            .encode_field(&Vec::<u8>::new())
            .finish();
        let data = snappy_compress(encoded).unwrap();
        let id = |code: u8, eth: EthCapVersion, snap: Option<SnapCapVersion>| {
            Message::routed_response_id(code, &data, eth, snap).unwrap()
        };

        let headers = |eth: EthCapVersion| eth.eth_capability_offset() + BlockHeaders::CODE;
        assert_eq!(
            id(headers(EthCapVersion::V68), EthCapVersion::V68, None),
            Some(7)
        );

        let bals = |eth: EthCapVersion| eth.eth_capability_offset() + BlockAccessLists::CODE;
        assert_eq!(
            id(bals(EthCapVersion::V71), EthCapVersion::V71, None),
            Some(7)
        );
        assert_eq!(id(bals(EthCapVersion::V70), EthCapVersion::V70, None), None);

        let snap_bals = EthCapVersion::V71.snap_capability_offset() + Snap2BlockAccessLists::CODE;
        let v71 = EthCapVersion::V71;
        assert_eq!(id(snap_bals, v71, Some(SnapCapVersion::V2)), Some(7));
        assert_eq!(id(snap_bals, v71, Some(SnapCapVersion::V1)), None);
        assert_eq!(id(snap_bals, v71, None), None);
    }

    #[test]
    fn the_oldest_awaited_id_is_forgotten_past_the_limit() {
        let mut awaited = AwaitedResponses::default();
        for id in 0..=MAX_AWAITED_RESPONSES as u64 {
            awaited.insert(id, 0);
        }
        assert!(matches!(awaited.take(0), AwaitedStatus::Unknown));
        assert!(matches!(
            awaited.take(MAX_AWAITED_RESPONSES as u64),
            AwaitedStatus::Active(_)
        ));
        assert!(matches!(awaited.take(1), AwaitedStatus::Active(_)));
    }

    #[test]
    fn large_frame_header_does_not_eagerly_reserve_16mib() {
        let (mut a, mut b) = codec_pair();

        // Construct a valid encrypted+MAC'd 32-byte header declaring a ~16 MiB frame
        // (0xFFFFF0 is the largest 16-byte-aligned frame_size <= MAX_MESSAGE_SIZE).
        let advertised_size: u32 = 0xFFFFF0;
        let size_bytes = advertised_size.to_be_bytes();
        let mut header = Vec::with_capacity(16);
        header.extend_from_slice(&size_bytes[1..4]);
        (0_u8, 0_u8).encode(&mut header);
        header.resize(16, 0);

        let mut sealed = BytesMut::new();
        a.seal_frame(header, Vec::new(), &mut sealed)
            .expect("seal header");
        let mut src = BytesMut::from(&sealed[..32]);

        let decoded = b
            .decode(&mut src)
            .expect("incomplete frame should not error");
        assert!(decoded.is_none());
        assert!(
            src.capacity() <= 128 * 1024,
            "32-byte 16 MiB header must not eagerly reserve 16 MiB (capacity was {})",
            src.capacity()
        );
    }

    #[test]
    fn multi_megabyte_frame_decodes_incrementally_and_reclaims_idle_capacity() {
        let (mut a, mut b) = codec_pair();

        // Build an incompressible ~2 MiB message so the sealed wire frame exceeds
        // MAX_IDLE_BUFFER_CAPACITY (256 KiB) by a wide margin.
        let block_hashes: Vec<H256> = (0u64..65_536)
            .map(|i| H256(keccak_hash(i.to_be_bytes())))
            .collect();
        // The whole frame is received, and the request keeps the hashes that an answer serves.
        let served = block_hashes[..BLOCK_ACCESS_LIST_LIMIT].to_vec();
        let mut wire = BytesMut::new();
        a.encode(
            Message::GetBlockAccessLists(GetBlockAccessLists {
                id: 77,
                block_hashes,
            }),
            &mut wire,
        )
        .expect("encode large frame");
        assert!(
            wire.len() > 2 * 1024 * 1024,
            "test frame should be > 2 MiB, got {} bytes",
            wire.len()
        );

        // Stream the frame in 64 KiB chunks into the decoder buffer.
        let mut src = BytesMut::new();
        let chunks: Vec<&[u8]> = wire.chunks(64 * 1024).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            src.extend_from_slice(chunk);
            let res = b.decode(&mut src).expect("decode chunk");
            if idx + 1 < chunks.len() {
                assert!(
                    res.is_none(),
                    "frame should not complete before final chunk"
                );
            } else {
                match res {
                    Some(Message::GetBlockAccessLists(msg)) => {
                        assert_eq!(msg.id, 77);
                        assert_eq!(msg.block_hashes, served);
                    }
                    other => panic!("expected decoded GetBlockAccessLists, got {other:?}"),
                }
            }
        }
        assert!(src.is_empty());
        assert!(
            src.capacity() <= MAX_IDLE_BUFFER_CAPACITY,
            "idle buffer capacity must be reclaimed after large frame (capacity was {})",
            src.capacity()
        );
    }

    #[test]
    fn cancelled_request_drops_late_response_unread_and_keeps_connection_alive() {
        let (mut peer, mut local) = codec_pair();
        *peer.snap_version.write().expect("lock snap") = Some(SnapCapVersion::V1);
        *local.snap_version.write().expect("lock snap") = Some(SnapCapVersion::V1);

        // 1. Local sends request id=100, then cancels it BEFORE peer's reply arrives.
        let mut req_wire = BytesMut::new();
        local
            .encode(
                Message::GetStorageRanges(crate::rlpx::snap::GetStorageRanges {
                    id: 100,
                    root_hash: H256::zero(),
                    account_hashes: vec![H256::repeat_byte(1)],
                    starting_hash: H256::zero(),
                    limit_hash: H256::repeat_byte(0xff),
                    response_bytes: 512 * 1024,
                }),
                &mut req_wire,
            )
            .expect("encode req 100");
        local
            .awaited_responses
            .lock()
            .expect("lock awaited")
            .cancel(100);

        // 2. Local also sends active request id=200.
        local
            .encode(
                Message::GetStorageRanges(crate::rlpx::snap::GetStorageRanges {
                    id: 200,
                    root_hash: H256::zero(),
                    account_hashes: vec![H256::repeat_byte(2)],
                    starting_hash: H256::zero(),
                    limit_hash: H256::repeat_byte(0xff),
                    response_bytes: 512 * 1024,
                }),
                &mut req_wire,
            )
            .expect("encode req 200");

        // 3. Peer replies to BOTH 100 (cancelled) and 200 (active) back-to-back in the buffer.
        let mut resp_wire = BytesMut::new();
        peer.encode(
            Message::StorageRanges(crate::rlpx::snap::StorageRanges {
                id: 100,
                slots: Vec::new(),
                proof: Vec::new(),
            }),
            &mut resp_wire,
        )
        .expect("encode resp 100");
        peer.encode(
            Message::StorageRanges(crate::rlpx::snap::StorageRanges {
                id: 200,
                slots: Vec::new(),
                proof: Vec::new(),
            }),
            &mut resp_wire,
        )
        .expect("encode resp 200");

        // Local's decoder MUST drop cancelled id=100 unread (no error, no disconnect) and return
        // active id=200 directly!
        let decoded = local
            .decode(&mut resp_wire)
            .expect("cancelled frame must not disconnect")
            .expect("active response 200 must decode");
        match decoded {
            Message::StorageRanges(sr) => assert_eq!(sr.id, 200),
            other => panic!("expected StorageRanges(200), got {other:?}"),
        }
        assert!(resp_wire.is_empty());

        // 4. An unsolicited unknown response id=999 still fails with ExpectedRequestId.
        let mut bad_wire = BytesMut::new();
        peer.encode(
            Message::StorageRanges(crate::rlpx::snap::StorageRanges {
                id: 999,
                slots: Vec::new(),
                proof: Vec::new(),
            }),
            &mut bad_wire,
        )
        .expect("encode bad resp 999");
        assert!(matches!(
            local.decode(&mut bad_wire),
            Err(PeerConnectionError::ExpectedRequestId(_))
        ));
    }

    #[test]
    fn active_decode_budget_hold_survives_caller_cancellation_until_message_consumed() {
        let (mut peer, mut local) = codec_pair();
        *peer.snap_version.write().expect("lock snap") = Some(SnapCapVersion::V1);
        *local.snap_version.write().expect("lock snap") = Some(SnapCapVersion::V1);

        let sem = Arc::new(tokio::sync::Semaphore::new(16));
        let caller_budget = Arc::new(Arc::clone(&sem).try_acquire_many_owned(8).expect("acquire"));
        assert_eq!(sem.available_permits(), 8);

        // Register request id=300 with its expected response kind and shared budget hold BEFORE
        // encoding/sending.
        local
            .awaited_responses
            .lock()
            .expect("lock awaited")
            .register_budget(
                300,
                Some(crate::rlpx::message::ExpectedResponseKind::StorageRanges),
                Arc::clone(&caller_budget),
            );
        let mut req_wire = BytesMut::new();
        local
            .encode(
                Message::GetStorageRanges(crate::rlpx::snap::GetStorageRanges {
                    id: 300,
                    root_hash: H256::zero(),
                    account_hashes: vec![H256::repeat_byte(3)],
                    starting_hash: H256::zero(),
                    limit_hash: H256::repeat_byte(0xff),
                    response_bytes: 512 * 1024,
                }),
                &mut req_wire,
            )
            .expect("encode req 300");

        let mut resp_wire = BytesMut::new();
        peer.encode(
            Message::StorageRanges(crate::rlpx::snap::StorageRanges {
                id: 300,
                slots: Vec::new(),
                proof: Vec::new(),
            }),
            &mut resp_wire,
        )
        .expect("encode resp 300");

        // Codec claims Active(Some(budget)) and decodes the response, transferring the hold to
        // `decoded_budgets`.
        let decoded = local
            .decode(&mut resp_wire)
            .expect("decode resp 300")
            .expect("expected decoded StorageRanges");
        assert_eq!(decoded.request_id(), Some(300));

        // Even if the caller cancels and drops its own budget Arc now (raced with decode), the
        // semaphore permits MUST stay reserved until the decoded message's budget is taken and
        // dropped!
        local
            .awaited_responses
            .lock()
            .expect("lock awaited")
            .cancel(300);
        drop(caller_budget);
        assert_eq!(
            sem.available_permits(),
            8,
            "permits must remain reserved while decoded message holds its budget"
        );

        let handed_off = local
            .awaited_responses
            .lock()
            .expect("lock awaited")
            .take_decoded_budget(300)
            .expect("decoded budget must be present for handoff");
        assert_eq!(sem.available_permits(), 8);
        drop(decoded);
        drop(handed_off);
        assert_eq!(
            sem.available_permits(),
            16,
            "permits must be freed once decoded message and handed-off budget drop"
        );

        // P1-2: A mismatched response type (e.g., ByteCodes claiming a budgeted StorageRanges id)
        // MUST be rejected BEFORE decompression/decoding and release its permit immediately!
        let caller_budget2 = Arc::new(Arc::clone(&sem).try_acquire_many_owned(8).expect("acquire"));
        local
            .awaited_responses
            .lock()
            .expect("lock awaited")
            .register_budget(
                301,
                Some(crate::rlpx::message::ExpectedResponseKind::StorageRanges),
                Arc::clone(&caller_budget2),
            );
        let mut wrong_resp_wire = BytesMut::new();
        peer.encode(
            Message::ByteCodes(crate::rlpx::snap::ByteCodes {
                id: 301,
                codes: Vec::new(),
            }),
            &mut wrong_resp_wire,
        )
        .expect("encode mismatched ByteCodes");
        let err = local.decode(&mut wrong_resp_wire);
        assert!(
            matches!(err, Err(PeerConnectionError::InvalidMessageFrame(_))),
            "expected InvalidMessageFrame for mismatched response type, got {err:?}"
        );
        drop(caller_budget2);
        assert_eq!(
            sem.available_permits(),
            16,
            "mismatched response must release codec budget hold immediately"
        );
    }
}
