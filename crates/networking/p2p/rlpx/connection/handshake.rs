use super::{
    codec::{AwaitedResponses, RLPxCodec},
    server::{Initiator, Receiver},
};
#[cfg(feature = "l2")]
use crate::rlpx::l2::l2_connection::L2ConnState;
use crate::{
    rlpx::{
        connection::server::{ConnectionId, ConnectionState, Established, WindowCounter},
        error::PeerConnectionError,
        message::{EthCapVersion, SnapCapVersion},
        utils::{
            compress_pubkey, decompress_pubkey, ecdh_xchng, kdf, sha256, sha256_hmac,
            sha256_hmac_verify,
        },
    },
    types::Node,
};
use aes::cipher::{KeyIvInit, StreamCipher};
use ethrex_common::{H128, H256, H512, Signature};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::{
    decode::RLPDecode,
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};
use futures::{StreamExt, stream::SplitStream};
use rand::Rng;
use secp256k1::{
    PublicKey, SecretKey,
    ecdsa::{RecoverableSignature, RecoveryId},
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, RwLock},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
};
use tokio_util::codec::Framed;
use tracing::{debug, trace};

/// AES-128 in CTR mode, the whole IV being the counter (NIST SP 800-38A).
type Aes128Ctr128BE = ctr::Ctr128BE<aes::Aes128>;

/// `auth-vsn` and `ack-vsn`, the version of the handshake messages.
const HANDSHAKE_VERSION: u64 = 4;

// https://github.com/ethereum/go-ethereum/blob/master/p2p/peer.go#L44
pub const P2P_MAX_MESSAGE_SIZE: usize = 2048;

pub(crate) struct RemoteState {
    pub(crate) public_key: H512,
    pub(crate) nonce: H256,
    pub(crate) ephemeral_key: PublicKey,
    pub(crate) init_message: Vec<u8>,
}

pub(crate) struct LocalState {
    pub(crate) nonce: H256,
    pub(crate) ephemeral_key: SecretKey,
    pub(crate) init_message: Vec<u8>,
}

/// Shared wrapper around `Arc<TcpStream>` allowing the RLPx reader task to observe
/// peer TCP `READ_CLOSED` (`EPOLLRDHUP` / `EV_EOF`) independently of inbound mailbox
/// backpressure while `Framed<ArcTcpStream, RLPxCodec>` owns frame I/O.
#[derive(Clone, Debug)]
pub(crate) struct ArcTcpStream(pub(crate) Arc<TcpStream>);

impl AsyncRead for ArcTcpStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        loop {
            match self.0.try_read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return std::task::Poll::Ready(Ok(()));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    futures::ready!(self.0.poll_read_ready(cx))?;
                }
                Err(e) => return std::task::Poll::Ready(Err(e)),
            }
        }
    }
}

impl AsyncWrite for ArcTcpStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        loop {
            match self.0.try_write(buf) {
                Ok(n) => return std::task::Poll::Ready(Ok(n)),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    futures::ready!(self.0.poll_write_ready(cx))?;
                }
                Err(e) => return std::task::Poll::Ready(Err(e)),
            }
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

pub(crate) async fn perform(
    state: ConnectionState,
    eth_version: Arc<RwLock<EthCapVersion>>,
    snap_version: Arc<RwLock<Option<SnapCapVersion>>>,
    awaited_responses: Arc<std::sync::Mutex<AwaitedResponses>>,
) -> Result<
    (
        Established,
        SplitStream<Framed<ArcTcpStream, RLPxCodec>>,
        Arc<TcpStream>,
    ),
    PeerConnectionError,
> {
    let (context, node, peer_socket, framed, is_inbound) = match state {
        ConnectionState::Initiator(Initiator { context, node }) => {
            let addr = SocketAddr::new(node.ip, node.tcp_port);
            let mut stream = match tcp_stream(addr).await {
                Ok(result) => result,
                Err(error) => {
                    // If we can't find a TCP connection it's an issue we should track in debug
                    debug!(peer=%node, %error, "Error creating tcp connection");
                    return Err(error)?;
                }
            };
            let local_state = send_auth(&context.signer, node.public_key, &mut stream).await?;
            let remote_state = receive_ack(&context.signer, node.public_key, &mut stream).await?;
            // Local node is initator
            // keccak256(nonce || initiator-nonce)
            let hashed_nonces: [u8; 32] =
                keccak_hash([remote_state.nonce.0, local_state.nonce.0].concat());
            let codec = RLPxCodec::new(
                &local_state,
                &remote_state,
                hashed_nonces,
                eth_version,
                snap_version,
            )?
            .with_awaited_responses(Arc::clone(&awaited_responses));
            trace!(peer=%node, "Completed handshake as initiator");
            let peer_socket = Arc::new(stream);
            let framed = Framed::new(ArcTcpStream(Arc::clone(&peer_socket)), codec);
            (context, node, peer_socket, framed, false)
        }
        ConnectionState::Receiver(Receiver {
            context,
            peer_addr,
            stream,
        }) => {
            let Some(mut stream) = Arc::into_inner(stream) else {
                return Err(PeerConnectionError::StateError(
                    "Cannot use the stream".to_string(),
                ));
            };
            let remote_state = receive_auth(&context.signer, &mut stream).await?;
            let local_state = send_ack(remote_state.public_key, &mut stream).await?;
            // Remote node is initiator
            // keccak256(nonce || initiator-nonce)
            let hashed_nonces: [u8; 32] =
                keccak_hash([local_state.nonce.0, remote_state.nonce.0].concat());
            let codec = RLPxCodec::new(
                &local_state,
                &remote_state,
                hashed_nonces,
                eth_version,
                snap_version,
            )?
            .with_awaited_responses(Arc::clone(&awaited_responses));
            let node = Node::new(
                peer_addr.ip(),
                peer_addr.port(),
                peer_addr.port(),
                remote_state.public_key,
            );
            trace!(peer=%node, "Completed handshake as receiver");
            let peer_socket = Arc::new(stream);
            let framed = Framed::new(ArcTcpStream(Arc::clone(&peer_socket)), codec);
            (context, node, peer_socket, framed, true)
        }
        ConnectionState::Established(_) => {
            return Err(PeerConnectionError::StateError(
                "Already established".to_string(),
            ));
        }
        // Shouldn't perform a Handshake on an already failed connection.
        // Put it here to complete the match arms
        ConnectionState::HandshakeFailed => {
            return Err(PeerConnectionError::StateError(
                "Handshake Failed".to_string(),
            ));
        }
    };
    // Do not hold Hello, Status or a small snap request waiting for
    // acknowledgement of a previous write.
    if let Err(err) = peer_socket.set_nodelay(true) {
        debug!(%err, "Could not enable TCP_NODELAY for RLPx");
    }
    let (sink, stream) = framed.split();
    let connection_closed = context.shutdown.child_token();
    // Move the socket sink into a dedicated writer task; the actor keeps only a bounded
    // sender, so it never blocks on a slow peer's network write (see `spawn_outbound_writer`).
    let (outbound_tx, outbound_writer_timed_out) =
        crate::rlpx::connection::server::spawn_outbound_writer(sink, connection_closed.clone());
    Ok((
        Established {
            signer: context.signer,
            outbound_tx,
            outbound_writer_timed_out,
            awaited_responses,
            snap_serving_limiter: context.snap_serving_limiter.clone(),
            snap_reply_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::rlpx::connection::server::MAX_UNSENT_SNAP_REPLIES,
            )),
            eth_serving_limiter: context.eth_serving_limiter.clone(),
            cells_serving_limiter: context.cells_serving_limiter.clone(),
            tx_admission_limiter: context.tx_admission_limiter.clone(),
            node_shutdown: context.shutdown.clone(),
            connection_closed,
            node,
            is_inbound,
            storage: context.storage.clone(),
            blockchain: context.blockchain.clone(),
            capabilities: vec![],
            negotiated_eth_capability: None,
            negotiated_snap_capability: None,
            last_block_range_update_block: 0,
            requested_pooled_txs: HashMap::new(),
            requested_pooled_txs_72: HashMap::new(),
            pending_tx_requests: Vec::new(),
            pending_tx_requests_72: Vec::new(),
            pending_cell_requests: Vec::new(),
            pending_flush_timer: None,
            pending_flush_generation: 0,
            requested_cells: HashMap::new(),
            last_custody_generation: 0,
            client_version: context.client_version.clone(),
            connection_broadcast_send: context.broadcast.clone(),
            peer_table: context.table.clone(),
            #[cfg(feature = "l2")]
            l2_state: context
                .based_context
                .map_or_else(|| L2ConnState::Unsupported, L2ConnState::Disconnected),
            tx_broadcaster: context.tx_broadcaster,
            current_requests: HashMap::new(),
            disconnect_reason: None,
            is_validated: false,
            serve_requests: WindowCounter::new(),
            announced_hashes: WindowCounter::new(),
            short_tx_answer_strikes: 0,
            connection_id: ConnectionId::next(),
            broadcaster_session_id: None,
            txs_sent_to_peer: 0,
            received_txs_from_peer: false,
            missed_pongs: 0,
            closed: false,
        },
        stream,
        peer_socket,
    ))
}

async fn tcp_stream(addr: SocketAddr) -> Result<TcpStream, std::io::Error> {
    match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4()?.connect(addr).await,
        SocketAddr::V6(_) => TcpSocket::new_v6()?.connect(addr).await,
    }
}

async fn send_auth<S: AsyncWrite + std::marker::Unpin>(
    signer: &SecretKey,
    remote_public_key: H512,
    mut stream: S,
) -> Result<LocalState, PeerConnectionError> {
    let peer_pk =
        compress_pubkey(remote_public_key).ok_or_else(|| PeerConnectionError::InvalidPeerId)?;

    let local_nonce = H256::random_using(&mut rand::thread_rng());
    let local_ephemeral_key = SecretKey::new(&mut rand::thread_rng());

    let msg = encode_auth_message(signer, local_nonce, &peer_pk, &local_ephemeral_key)?;
    stream.write_all(&msg).await?;

    Ok(LocalState {
        nonce: local_nonce,
        ephemeral_key: local_ephemeral_key,
        init_message: msg,
    })
}

async fn send_ack<S: AsyncWrite + std::marker::Unpin>(
    remote_public_key: H512,
    mut stream: S,
) -> Result<LocalState, PeerConnectionError> {
    let peer_pk =
        compress_pubkey(remote_public_key).ok_or_else(|| PeerConnectionError::InvalidPeerId)?;

    let local_nonce = H256::random_using(&mut rand::thread_rng());
    let local_ephemeral_key = SecretKey::new(&mut rand::thread_rng());

    let msg = encode_ack_message(&local_ephemeral_key, local_nonce, &peer_pk)?;
    stream.write_all(&msg).await?;

    Ok(LocalState {
        nonce: local_nonce,
        ephemeral_key: local_ephemeral_key,
        init_message: msg,
    })
}

pub(crate) async fn receive_auth<S: AsyncRead + std::marker::Unpin>(
    signer: &SecretKey,
    stream: S,
) -> Result<RemoteState, PeerConnectionError> {
    let msg_bytes = receive_handshake_msg(stream).await?;
    let size_data = &msg_bytes
        .get(..2)
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;
    let msg = &msg_bytes
        .get(2..)
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;
    let (auth, remote_ephemeral_key) = decode_auth_message(signer, msg, size_data)?;

    Ok(RemoteState {
        public_key: auth.public_key,
        nonce: auth.nonce,
        ephemeral_key: remote_ephemeral_key,
        init_message: msg_bytes,
    })
}

pub(crate) async fn receive_ack<S: AsyncRead + std::marker::Unpin>(
    signer: &SecretKey,
    remote_public_key: H512,
    stream: S,
) -> Result<RemoteState, PeerConnectionError> {
    let msg_bytes = receive_handshake_msg(stream).await?;
    let size_data = &msg_bytes
        .get(..2)
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;
    let msg = &msg_bytes
        .get(2..)
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;
    let ack = decode_ack_message(signer, msg, size_data)?;
    let remote_ephemeral_key = ack
        .get_ephemeral_pubkey()
        .ok_or_else(|| PeerConnectionError::NotFound("Remote ephemeral key".to_string()))?;

    Ok(RemoteState {
        public_key: remote_public_key,
        nonce: ack.nonce,
        ephemeral_key: remote_ephemeral_key,
        init_message: msg_bytes,
    })
}

#[allow(clippy::as_conversions, clippy::indexing_slicing)]
async fn receive_handshake_msg<S: AsyncRead + std::marker::Unpin>(
    mut stream: S,
) -> Result<Vec<u8>, PeerConnectionError> {
    let mut buf = vec![0; 2];

    // Read the message's size
    stream.read_exact(&mut buf).await?;
    let ack_data = [buf[0], buf[1]];
    let msg_size = u16::from_be_bytes(ack_data) as usize;
    if msg_size > P2P_MAX_MESSAGE_SIZE {
        return Err(PeerConnectionError::InvalidMessageLength);
    }
    buf.resize(msg_size + 2, 0);

    // Read the rest of the message
    stream.read_exact(&mut buf[2..]).await?;
    Ok(buf)
}

/// Encodes an Auth message, to start a handshake.
fn encode_auth_message(
    static_key: &SecretKey,
    local_nonce: H256,
    remote_static_pubkey: &PublicKey,
    local_ephemeral_key: &SecretKey,
) -> Result<Vec<u8>, PeerConnectionError> {
    let public_key = decompress_pubkey(&static_key.public_key(secp256k1::SECP256K1));

    // Derive a shared secret from the static keys.
    let static_shared_secret = ecdh_xchng(static_key, remote_static_pubkey).map_err(|error| {
        PeerConnectionError::CryptographyError(format!(
            "Invalid generated static shared secret: {error}"
        ))
    })?;

    // Create the signature included in the message.
    let signature = sign_shared_secret(
        static_shared_secret.into(),
        local_nonce,
        local_ephemeral_key,
    )?;

    // Compose the auth message.
    let auth = AuthMessage::new(signature, public_key, local_nonce);

    // RLP-encode the message.
    let encoded_auth_msg = auth.encode_to_vec();

    encrypt_message(remote_static_pubkey, encoded_auth_msg)
}

/// Decodes an incomming Auth message, starting a handshake.
fn decode_auth_message(
    static_key: &SecretKey,
    msg: &[u8],
    auth_data: &[u8],
) -> Result<(AuthMessage, PublicKey), PeerConnectionError> {
    let payload = decrypt_message(static_key, msg, auth_data)?;

    // RLP-decode the message.
    let (auth, _padding) = AuthMessage::decode_unfinished(&payload)?;

    // Derive a shared secret from the static keys.
    let peer_pk =
        compress_pubkey(auth.public_key).ok_or_else(|| PeerConnectionError::InvalidPeerId)?;
    let static_shared_secret = ecdh_xchng(static_key, &peer_pk).map_err(|error| {
        PeerConnectionError::CryptographyError(format!(
            "Invalid generated static shared secret: {error}"
        ))
    })?;
    let remote_ephemeral_key =
        retrieve_remote_ephemeral_key(static_shared_secret.into(), auth.nonce, auth.signature)?;
    Ok((auth, remote_ephemeral_key))
}

/// Encodes an Ack message, to complete a handshake
fn encode_ack_message(
    local_ephemeral_key: &SecretKey,
    local_nonce: H256,
    remote_static_pubkey: &PublicKey,
) -> Result<Vec<u8>, PeerConnectionError> {
    // Compose the ack message.
    let ack_msg = AckMessage::new(
        decompress_pubkey(&local_ephemeral_key.public_key(secp256k1::SECP256K1)),
        local_nonce,
    );

    // RLP-encode the message.
    let encoded_ack_msg = ack_msg.encode_to_vec();

    encrypt_message(remote_static_pubkey, encoded_ack_msg)
}

/// Decodes an Ack message, completing a handshake.
pub fn decode_ack_message(
    static_key: &SecretKey,
    msg: &[u8],
    auth_data: &[u8],
) -> Result<AckMessage, PeerConnectionError> {
    let payload = decrypt_message(static_key, msg, auth_data)?;

    // RLP-decode the message.
    let (ack, _padding) = AckMessage::decode_unfinished(&payload)?;

    Ok(ack)
}

fn decrypt_message(
    static_key: &SecretKey,
    msg: &[u8],
    size_data: &[u8],
) -> Result<Vec<u8>, PeerConnectionError> {
    // Split the message into its components. General layout is:
    // public-key (65) || iv (16) || ciphertext || mac (32)
    let (pk, rest) = msg
        .split_at_checked(65)
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;
    let (iv, rest) = rest
        .split_at_checked(16)
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;
    // `checked_sub`: a message too short to hold the MAC must be rejected, not underflow.
    let (c, d) = rest
        .len()
        .checked_sub(32)
        .and_then(|len| rest.split_at_checked(len))
        .ok_or_else(|| PeerConnectionError::InvalidMessageLength)?;

    // Derive the message shared secret.
    let shared_secret = ecdh_xchng(static_key, &PublicKey::from_slice(pk)?).map_err(|error| {
        PeerConnectionError::CryptographyError(format!("Invalid generated shared secret: {error}"))
    })?;
    // Derive the AES and MAC keys from the message shared secret.
    let mut buf = [0; 32];
    kdf(&shared_secret, &mut buf).map_err(|error| {
        PeerConnectionError::CryptographyError(format!(
            "Couldn't get keys from shared secret: {error}"
        ))
    })?;
    let aes_key = &buf[..16];
    let mac_key = sha256(&buf[16..]);

    // Verify the MAC, in constant time.
    let mac_ok = sha256_hmac_verify(&mac_key, &[iv, c], size_data, d)
        .map_err(|error| PeerConnectionError::CryptographyError(error.to_string()))?;
    if !mac_ok {
        return Err(PeerConnectionError::HandshakeError(String::from(
            "Invalid MAC",
        )));
    }

    // Decrypt the message with the AES key.
    let mut stream_cipher = Aes128Ctr128BE::new_from_slices(aes_key, iv)?;
    let mut decoded = c.to_vec();
    stream_cipher.try_apply_keystream(&mut decoded)?;
    Ok(decoded)
}

fn encrypt_message(
    remote_static_pubkey: &PublicKey,
    encoded_msg: Vec<u8>,
) -> Result<Vec<u8>, PeerConnectionError> {
    let mut rng = rand::thread_rng();

    // Pad with random amount of data. the amount needs to be at least 100 bytes to make
    // the message distinguishable from pre-EIP-8 handshakes.
    let padding_length = rng.gen_range(100..=300);

    // Generate a keypair just for this message.
    let message_secret_key = SecretKey::new(&mut rng);
    let iv = H128::random_using(&mut rng);

    encrypt_message_with(
        remote_static_pubkey,
        encoded_msg,
        padding_length,
        &message_secret_key,
        iv,
    )
}

/// [`encrypt_message`] with its random inputs (padding length, per-message key and IV) given,
/// so the fuzz harness can build deterministic handshake messages.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) fn encrypt_message_with(
    remote_static_pubkey: &PublicKey,
    mut encoded_msg: Vec<u8>,
    padding_length: usize,
    message_secret_key: &SecretKey,
    iv: H128,
) -> Result<Vec<u8>, PeerConnectionError> {
    const SIGNATURE_SIZE: u16 = 65;
    const IV_SIZE: u16 = 16;
    const MAC_FOOTER_SIZE: u16 = 32;

    encoded_msg.resize(encoded_msg.len() + padding_length, 0);

    // Precompute the size of the message. This is needed for computing the MAC.
    let ecies_overhead = SIGNATURE_SIZE + IV_SIZE + MAC_FOOTER_SIZE;
    let encoded_msg_len: u16 = encoded_msg
        .len()
        .try_into()
        .map_err(|_| PeerConnectionError::CryptographyError("Invalid message length".to_owned()))?;
    let auth_size = ecies_overhead.checked_add(encoded_msg_len).ok_or_else(|| {
        PeerConnectionError::CryptographyError("Invalid message length".to_owned())
    })?;
    let auth_size_bytes = auth_size.to_be_bytes();

    // Derive a shared secret for this message.
    let message_secret = ecdh_xchng(message_secret_key, remote_static_pubkey).map_err(|error| {
        PeerConnectionError::CryptographyError(format!(
            "Invalid generated message secret:  {error}"
        ))
    })?;

    // Derive the AES and MAC keys from the message secret.
    let mut secret_keys = [0; 32];
    kdf(&message_secret, &mut secret_keys)
        .map_err(|error| PeerConnectionError::CryptographyError(error.to_string()))?;
    let aes_key = &secret_keys[..16];
    let mac_key = sha256(&secret_keys[16..]);

    // Use the AES secret to encrypt the auth message.
    let mut aes_cipher = Aes128Ctr128BE::new_from_slices(aes_key, &iv.0)?;
    aes_cipher.try_apply_keystream(&mut encoded_msg)?;
    let encrypted_auth_msg = encoded_msg;

    // Use the MAC secret to compute the MAC.
    let r_public_key = message_secret_key
        .public_key(secp256k1::SECP256K1)
        .serialize_uncompressed();
    let mac_footer = sha256_hmac(&mac_key, &[&iv.0, &encrypted_auth_msg], &auth_size_bytes)
        .map_err(|error| PeerConnectionError::CryptographyError(error.to_string()))?;

    // Return the message
    let mut final_msg = Vec::new();
    final_msg.extend_from_slice(&auth_size_bytes);
    final_msg.extend_from_slice(&r_public_key);
    final_msg.extend_from_slice(&iv.0);
    final_msg.extend_from_slice(&encrypted_auth_msg);
    final_msg.extend_from_slice(&mac_footer);
    Ok(final_msg)
}

fn retrieve_remote_ephemeral_key(
    shared_secret: H256,
    remote_nonce: H256,
    signature: Signature,
) -> Result<PublicKey, PeerConnectionError> {
    let signature_prehash = shared_secret ^ remote_nonce;
    let msg = secp256k1::Message::from_digest_slice(signature_prehash.as_bytes())?;
    let rid = RecoveryId::try_from(Into::<i32>::into(signature[64]))?;
    let sig = RecoverableSignature::from_compact(&signature[0..64], rid)?;
    Ok(secp256k1::SECP256K1.recover_ecdsa(&msg, &sig)?)
}

pub(crate) fn sign_shared_secret(
    shared_secret: H256,
    local_nonce: H256,
    local_ephemeral_key: &SecretKey,
) -> Result<Signature, PeerConnectionError> {
    let signature_prehash = shared_secret ^ local_nonce;
    let msg = secp256k1::Message::from_digest_slice(signature_prehash.as_bytes())?;
    let sig = secp256k1::SECP256K1.sign_ecdsa_recoverable(&msg, local_ephemeral_key);
    let (rid, signature) = sig.serialize_compact();
    let mut signature_bytes = [0; 65];
    signature_bytes[..64].copy_from_slice(&signature);
    signature_bytes[64] = Into::<i32>::into(rid)
        .try_into()
        .map_err(|_| PeerConnectionError::CryptographyError("Invalid recovery id".into()))?;
    Ok(signature_bytes.into())
}

#[derive(Debug)]
pub(crate) struct AuthMessage {
    /// The signature of the message.
    /// The signed data is `static-shared-secret ^ initiator-nonce`.
    pub signature: Signature,
    /// The uncompressed node public key of the initiator.
    pub public_key: H512,
    /// The nonce generated by the initiator.
    pub nonce: H256,
    /// `auth-vsn`, the handshake version of the sender. EIP-8 has receivers ignore a
    /// mismatch, so it is not restricted to the versions this node knows.
    pub version: u64,
}

impl AuthMessage {
    pub fn new(signature: Signature, public_key: H512, nonce: H256) -> Self {
        Self {
            signature,
            public_key,
            nonce,
            version: HANDSHAKE_VERSION,
        }
    }
}

impl RLPEncode for AuthMessage {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.signature)
            .encode_field(&self.public_key)
            .encode_field(&self.nonce)
            .encode_field(&self.version)
            .finish()
    }
}

impl RLPDecode for AuthMessage {
    // NOTE: discards any extra data in the list after the known fields.
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (public_key, decoder) = decoder.decode_field("public_key")?;
        let (nonce, decoder) = decoder.decode_field("nonce")?;
        let (version, decoder) = decoder.decode_field("version")?;

        let rest = decoder.finish_unchecked();
        let this = Self {
            signature,
            public_key,
            nonce,
            version,
        };
        Ok((this, rest))
    }
}

#[derive(Debug, Clone)]
pub struct AckMessage {
    /// The recipient's ephemeral public key.
    pub ephemeral_pubkey: H512,
    /// The nonce generated by the recipient.
    pub nonce: H256,
    /// `ack-vsn`, the handshake version of the recipient. EIP-8 has receivers ignore a
    /// mismatch, so it is not restricted to the versions this node knows.
    pub version: u64,
}

impl AckMessage {
    pub fn new(ephemeral_pubkey: H512, nonce: H256) -> Self {
        Self {
            ephemeral_pubkey,
            nonce,
            version: HANDSHAKE_VERSION,
        }
    }

    pub fn get_ephemeral_pubkey(&self) -> Option<PublicKey> {
        compress_pubkey(self.ephemeral_pubkey)
    }
}

impl RLPEncode for AckMessage {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.ephemeral_pubkey)
            .encode_field(&self.nonce)
            .encode_field(&self.version)
            .finish()
    }
}

impl RLPDecode for AckMessage {
    // NOTE: discards any extra data in the list after the known fields.
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (ephemeral_pubkey, decoder) = decoder.decode_field("ephemeral_pubkey")?;
        let (nonce, decoder) = decoder.decode_field("nonce")?;
        let (version, decoder) = decoder.decode_field("version")?;

        let rest = decoder.finish_unchecked();
        let this = Self {
            ephemeral_pubkey,
            nonce,
            version,
        };
        Ok((this, rest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncrypt, KeyInit};

    fn key(byte: u8) -> SecretKey {
        SecretKey::from_byte_array(&[byte; 32]).expect("valid key")
    }

    /// The counter of CTR mode is the whole 16-byte IV: a carry out of its low 8 bytes goes
    /// into its high 8 bytes. Random IVs almost never carry, so only a chosen one shows it.
    #[test]
    fn handshake_cipher_carries_the_counter_into_the_high_half_of_the_iv() {
        let (static_key, message_key) = (key(1), key(2));
        let static_public_key = static_key.public_key(secp256k1::SECP256K1);
        let mut iv = [0xff; 16];
        iv[..8].copy_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        let body: Vec<u8> = (0..=u8::MAX).collect();
        let padding = 32;

        let message = encrypt_message_with(
            &static_public_key,
            body.clone(),
            padding,
            &message_key,
            H128(iv),
        )
        .expect("encrypts");

        // size (2) || public key (65) || IV (16) || ciphertext || MAC (32)
        let ciphertext = &message[2 + 65 + 16..message.len() - 32];
        let secret = ecdh_xchng(&message_key, &static_public_key).expect("shared secret");
        let mut keys = [0; 32];
        kdf(&secret, &mut keys).expect("keys");
        let block_cipher = aes::Aes128::new_from_slice(&keys[..16]).expect("AES key");
        let mut expected = [body.clone(), vec![0; padding]].concat();
        for (i, block) in expected.chunks_mut(16).enumerate() {
            let counter = u128::from_be_bytes(iv).wrapping_add(i as u128);
            let mut keystream = counter.to_be_bytes().into();
            block_cipher.encrypt_block(&mut keystream);
            for (byte, mask) in block.iter_mut().zip(keystream) {
                *byte ^= mask;
            }
        }
        assert_eq!(ciphertext, expected);

        let decrypted =
            decrypt_message(&static_key, &message[2..], &message[..2]).expect("decrypts");
        assert_eq!(decrypted[..body.len()], body);
    }

    #[test]
    fn handshake_messages_carry_version_4() {
        let auth = AuthMessage::new(Signature::zero(), H512::zero(), H256::zero());
        assert_eq!(
            AuthMessage::decode(&auth.encode_to_vec()).map(|auth| auth.version),
            Ok(4)
        );
        let ack = AckMessage::new(H512::zero(), H256::zero());
        assert_eq!(
            AckMessage::decode(&ack.encode_to_vec()).map(|ack| ack.version),
            Ok(4)
        );
    }

    /// EIP-8: a receiver ignores a version it does not know, and any extra list element.
    #[test]
    fn handshake_messages_of_a_later_version_are_accepted() {
        let (initiator, recipient) = (key(1), key(2));
        let (initiator_ephemeral, recipient_ephemeral) = (key(3), key(4));
        let nonce = H256([7; 32]);
        for version in [0u64, 5, 255, 256, u64::MAX] {
            let shared_secret = ecdh_xchng(&initiator, &recipient.public_key(secp256k1::SECP256K1))
                .expect("shared secret");
            let signature = sign_shared_secret(shared_secret.into(), nonce, &initiator_ephemeral)
                .expect("signature");
            let mut auth = Vec::new();
            Encoder::new(&mut auth)
                .encode_field(&signature)
                .encode_field(&decompress_pubkey(
                    &initiator.public_key(secp256k1::SECP256K1),
                ))
                .encode_field(&nonce)
                .encode_field(&version)
                .encode_bytes(&[1, 2, 3])
                .finish();
            let auth = encrypt_message(&recipient.public_key(secp256k1::SECP256K1), auth)
                .expect("encrypts");
            let (auth, ephemeral_key) =
                decode_auth_message(&recipient, &auth[2..], &auth[..2]).expect("auth");
            assert_eq!(auth.version, version);
            assert_eq!(
                ephemeral_key,
                initiator_ephemeral.public_key(secp256k1::SECP256K1)
            );

            let mut ack = Vec::new();
            Encoder::new(&mut ack)
                .encode_field(&decompress_pubkey(
                    &recipient_ephemeral.public_key(secp256k1::SECP256K1),
                ))
                .encode_field(&nonce)
                .encode_field(&version)
                .encode_bytes(&[1, 2, 3])
                .finish();
            let ack = encrypt_message(&initiator.public_key(secp256k1::SECP256K1), ack)
                .expect("encrypts");
            let ack = decode_ack_message(&initiator, &ack[2..], &ack[..2]).expect("ack");
            assert_eq!(ack.version, version);
            assert_eq!(
                ack.get_ephemeral_pubkey(),
                Some(recipient_ephemeral.public_key(secp256k1::SECP256K1))
            );
        }
    }

    /// Found by the `rlpx_handshake` fuzz target: an auth or ack shorter than
    /// pubkey (65) + IV (16) + MAC (32) bytes underflowed `rest.len() - 32`, which panics
    /// in builds with overflow checks (debug, `release-fast`); release builds wrapped and
    /// happened to reject it.
    #[test]
    fn handshake_message_too_short_for_its_mac_is_rejected() {
        let key = SecretKey::from_byte_array(&[7; 32]).expect("valid key");
        for len in [81, 100, 112] {
            let msg = vec![0x04; len];
            let size = u16::try_from(len).expect("short").to_be_bytes();
            assert!(matches!(
                decrypt_message(&key, &msg, &size),
                Err(PeerConnectionError::InvalidMessageLength)
            ));
        }
    }
}
