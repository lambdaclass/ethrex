use bytes::Bytes;
use ethereum_types::{Address, Signature};
use ethrex_common::types::FeeTokenTransaction;
use ethrex_common::utils::keccak;
use ethrex_common::{
    U256,
    types::{
        EIP1559Transaction, EIP2930Transaction, EIP4844Transaction, EIP7702Transaction,
        LegacyTransaction, Transaction, TxType,
    },
};
use ethrex_p2p::rlpx::l2::signer::{L2P2pSignFuture, L2P2pSigner};
use ethrex_rlp::encode::PayloadRLPEncode;
use reqwest::{Client, Response, StatusCode, Url};
use rustc_hex::FromHexError;
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
use serde::Serialize;
use url::ParseError;

/// Far more than a signature or a health report takes.
const MAX_REMOTE_SIGNER_RESPONSE: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub enum Signer {
    Local(LocalSigner),
    Remote(RemoteSigner),
}

#[derive(Clone, Serialize, PartialEq, Default)]
pub struct SignerHealth {
    signer: String,
    address: Address,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_signer_healthcheck: Option<serde_json::Value>,
}

impl Signer {
    pub async fn sign(&self, data: Bytes) -> Result<Signature, SignerError> {
        match self {
            Self::Local(signer) => Ok(signer.sign(data)),
            Self::Remote(signer) => signer.sign(data).await,
        }
    }

    pub fn address(&self) -> Address {
        match self {
            Self::Local(signer) => signer.address,
            Self::Remote(signer) => signer.address,
        }
    }

    pub async fn health(&self) -> SignerHealth {
        match &self {
            Signer::Local(local) => SignerHealth {
                address: local.address,
                signer: "local".to_string(),
                ..Default::default()
            },
            Signer::Remote(remote) => SignerHealth {
                address: remote.address,
                public_key: Some(remote.public_key.to_string()),
                signer: "remote".to_string(),
                url: Some(remote.url.to_string()),
                remote_signer_healthcheck: Some(remote.health().await),
            },
        }
    }
}

impl L2P2pSigner for Signer {
    fn address(&self) -> Address {
        Signer::address(self)
    }

    fn sign(&self, data: Bytes) -> L2P2pSignFuture<'_> {
        Box::pin(async move {
            let signature = Signer::sign(self, data).await.map_err(|e| e.to_string())?;
            normalize_recovery_id(signature)
        })
    }
}

/// Web3Signer returns `v` as 27 or 28, but signer recovery only takes 0 or 1.
pub fn normalize_recovery_id(signature: Signature) -> Result<Signature, String> {
    let mut bytes = signature.to_fixed_bytes();
    let Some(recovery_id) = bytes.last_mut() else {
        return Err("Empty signature".to_string());
    };
    *recovery_id = match *recovery_id {
        id @ (0 | 1) => id,
        27 => 0,
        28 => 1,
        id => return Err(format!("Invalid signature recovery id {id}")),
    };
    Ok(Signature::from(bytes))
}

impl From<LocalSigner> for Signer {
    fn from(value: LocalSigner) -> Self {
        Self::Local(value)
    }
}

impl From<RemoteSigner> for Signer {
    fn from(value: RemoteSigner) -> Self {
        Self::Remote(value)
    }
}

#[derive(Clone, Debug)]
pub struct LocalSigner {
    pub private_key: SecretKey,
    pub address: Address,
}

impl LocalSigner {
    pub fn new(private_key: SecretKey) -> Self {
        let address = Address::from(keccak(
            &private_key.public_key(SECP256K1).serialize_uncompressed()[1..],
        ));
        Self {
            private_key,
            address,
        }
    }

    pub fn sign(&self, data: Bytes) -> Signature {
        let hash = keccak(data);
        let msg = Message::from_digest(hash.0);
        let (recovery_id, signature) = SECP256K1
            .sign_ecdsa_recoverable(&msg, &self.private_key)
            .serialize_compact();

        Signature::from_slice(
            &[
                signature.as_slice(),
                &[Into::<i32>::into(recovery_id) as u8],
            ]
            .concat(),
        )
    }
}

#[derive(Clone, Debug)]
pub struct RemoteSigner {
    pub url: Url,
    pub public_key: PublicKey,
    pub address: Address,
}

impl RemoteSigner {
    pub fn new(url: Url, public_key: PublicKey) -> Self {
        let address = Address::from(keccak(&public_key.serialize_uncompressed()[1..]));
        Self {
            url,
            public_key,
            address,
        }
    }

    pub async fn sign(&self, data: Bytes) -> Result<Signature, SignerError> {
        let url = self
            .url
            .join("api/v1/eth1/sign/")?
            .join(&hex::encode(&self.public_key.serialize_uncompressed()[1..]))?;
        let body = format!("{{\"data\": \"0x{}\"}}", hex::encode(data));

        let client = Client::new();
        let response = client
            .post(url)
            .body(body)
            .header("content-type", "application/json")
            .send()
            .await?;

        match response.status() {
            StatusCode::OK => read_body(response)
                .await?
                .parse::<Signature>()
                .map_err(SignerError::FromHexError),
            StatusCode::NOT_FOUND => Err(SignerError::Web3SignerError(
                "Private key not found in web3signer server".to_string(),
            )),
            StatusCode::BAD_REQUEST => Err(SignerError::Web3SignerError(
                "Bad request format".to_string(),
            )),
            StatusCode::INTERNAL_SERVER_ERROR => Err(SignerError::Web3SignerError(
                "Internal server error".to_string(),
            )),
            _ => Err(SignerError::Web3SignerError(format!(
                "Unknown error {}",
                response.status().as_str(),
            ))),
        }
    }

    async fn health(&self) -> serde_json::Value {
        let Ok(url) = self.url.join("/healthcheck") else {
            return serde_json::Value::String(format!("Failed to create url from {}", self.url));
        };

        let client = Client::new();
        match client.get(url.clone()).send().await {
            Err(e) => serde_json::Value::String(format!("GET {} returned an error: {e}", url)),
            Ok(ok) => match ok.status() {
                StatusCode::OK | StatusCode::SERVICE_UNAVAILABLE => match read_body(ok).await {
                    Ok(body) => serde_json::from_str(&body)
                        .unwrap_or_else(|e| serde_json::Value::String(e.to_string())),
                    Err(e) => serde_json::Value::String(e.to_string()),
                },
                status => {
                    serde_json::Value::String(format!("GET {} returned an error: {}", url, status))
                }
            },
        }
    }
}

/// Reads the body of a response, up to [`MAX_REMOTE_SIGNER_RESPONSE`] bytes: `text` and `json`
/// would keep all of whatever the remote signer sends in memory.
async fn read_body(mut response: Response) -> Result<String, SignerError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_REMOTE_SIGNER_RESPONSE {
            return Err(SignerError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|_| SignerError::Web3SignerError("The response isn't valid UTF-8".to_string()))
}

#[derive(Debug, thiserror::Error)]
pub enum SignerError {
    #[error("Url Parse Error: {0}")]
    ParseError(#[from] ParseError),
    #[error("Failed with a reqwest error: {0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("Failed to parse value: {0}")]
    FromHexError(#[from] FromHexError),
    #[error("Tried to sign Privileged L2 transaction")]
    PrivilegedL2TxUnsupported,
    #[error("Tried to sign EIP-8141 frame transaction")]
    FrameTxUnsupported,
    #[error("Web3signer error: {0}")]
    Web3SignerError(String),
    #[error("The remote signer's response is larger than {MAX_REMOTE_SIGNER_RESPONSE} bytes")]
    ResponseTooLarge,
}

fn parse_signature(signature: Signature) -> (U256, U256, U256) {
    let r = U256::from_big_endian(&signature[..32]);
    let s = U256::from_big_endian(&signature[32..64]);
    let y_parity = match signature[64] {
        27 | 28 => U256::from(signature[64] - 27),
        value => U256::from(value),
    };

    (r, s, y_parity)
}

pub trait Signable {
    fn sign(
        &self,
        signer: &Signer,
    ) -> impl std::future::Future<Output = Result<Self, SignerError>> + Send
    where
        Self: Sized + Sync + Send + Clone,
    {
        async {
            let mut signable = self.clone();
            signable.sign_inplace(signer).await?;
            Ok(signable)
        }
    }

    fn sign_inplace(
        &mut self,
        signer: &Signer,
    ) -> impl std::future::Future<Output = Result<(), SignerError>> + Send;
}

impl Signable for Transaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        match self {
            Transaction::LegacyTransaction(tx) => tx.sign_inplace(signer).await,
            Transaction::EIP2930Transaction(tx) => tx.sign_inplace(signer).await,
            Transaction::EIP1559Transaction(tx) => tx.sign_inplace(signer).await,
            Transaction::EIP4844Transaction(tx) => tx.sign_inplace(signer).await,
            Transaction::EIP7702Transaction(tx) => tx.sign_inplace(signer).await,
            Transaction::PrivilegedL2Transaction(_) => Err(SignerError::PrivilegedL2TxUnsupported), // Privileged Transactions are not signed
            Transaction::FeeTokenTransaction(tx) => tx.sign_inplace(signer).await,
            // EIP-8141 frame transactions are authenticated via the outer
            // signatures list / on-chain APPROVE, not by an ECDSA sign_inplace.
            Transaction::FrameTransaction(_) => Err(SignerError::FrameTxUnsupported),
        }
    }
}

impl Signable for LegacyTransaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        let signature = signer.sign(self.encode_payload_to_vec().into()).await?;

        let recovery_id = U256::from(signature[64]);
        self.v = recovery_id + 27;
        (self.r, self.s, _) = parse_signature(signature);

        Ok(())
    }
}

impl Signable for EIP1559Transaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        let mut payload = vec![TxType::EIP1559 as u8];
        payload.append(self.encode_payload_to_vec().as_mut());

        let signature = signer.sign(payload.into()).await?;
        (self.signature_r, self.signature_s, self.signature_y_parity) = parse_signature(signature);

        Ok(())
    }
}

impl Signable for EIP2930Transaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        let mut payload = vec![TxType::EIP2930 as u8];
        payload.append(self.encode_payload_to_vec().as_mut());

        let signature = signer.sign(payload.into()).await?;
        (self.signature_r, self.signature_s, self.signature_y_parity) = parse_signature(signature);

        Ok(())
    }
}

impl Signable for EIP4844Transaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        let mut payload = vec![TxType::EIP4844 as u8];
        payload.append(self.encode_payload_to_vec().as_mut());

        let signature = signer.sign(payload.into()).await?;
        (self.signature_r, self.signature_s, self.signature_y_parity) = parse_signature(signature);

        Ok(())
    }
}

impl Signable for EIP7702Transaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        let mut payload = vec![TxType::EIP7702 as u8];
        payload.append(self.encode_payload_to_vec().as_mut());

        let signature = signer.sign(payload.into()).await?;
        (self.signature_r, self.signature_s, self.signature_y_parity) = parse_signature(signature);

        Ok(())
    }
}

impl Signable for FeeTokenTransaction {
    async fn sign_inplace(&mut self, signer: &Signer) -> Result<(), SignerError> {
        let mut payload = vec![TxType::FeeToken as u8];
        payload.append(self.encode_payload_to_vec().as_mut());

        let signature = signer.sign(payload.into()).await?;
        (self.signature_r, self.signature_s, self.signature_y_parity) = parse_signature(signature);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::H256;
    use ethrex_common::types::{BlockHeader, batch::Batch, fee_config::FeeConfig};
    use ethrex_crypto::{Crypto as _, NativeCrypto};
    use ethrex_p2p::rlpx::l2::messages::{
        ChainIdentity, batch_hash, batch_signing_preimage, new_block_hash,
        new_block_signing_preimage,
    };

    const CHAIN: ChainIdentity = ChainIdentity {
        chain_id: 1729,
        genesis_hash: H256([6; 32]),
    };

    fn local_signer(byte: u8) -> Signer {
        LocalSigner::new(SecretKey::from_slice(&[byte; 32]).unwrap()).into()
    }

    fn recover(signature: &Signature, digest: H256) -> Address {
        NativeCrypto
            .recover_signer(&signature.to_fixed_bytes(), &digest.to_fixed_bytes())
            .unwrap()
    }

    fn header() -> BlockHeader {
        BlockHeader {
            number: 7,
            gas_limit: 30_000_000,
            timestamp: 1_700_000_000,
            parent_hash: H256::repeat_byte(3),
            ..Default::default()
        }
    }

    fn batch() -> Batch {
        Batch {
            number: 4,
            first_block: 10,
            last_block: 20,
            state_root: H256::repeat_byte(5),
            ..Default::default()
        }
    }

    fn fee_config() -> FeeConfig {
        FeeConfig {
            base_fee_vault: Some(Address::repeat_byte(4)),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn local_signer_signs_new_block_recoverable_from_new_block_hash() {
        let signer = local_signer(1);
        let header = header();
        let signature = L2P2pSigner::sign(
            &signer,
            new_block_signing_preimage(&CHAIN, &header, &fee_config()),
        )
        .await
        .unwrap();

        assert!(matches!(signature[64], 0 | 1));
        assert_eq!(
            recover(&signature, new_block_hash(&CHAIN, &header, &fee_config())),
            signer.address()
        );
        assert_ne!(
            recover(
                &signature,
                new_block_hash(&CHAIN, &header, &FeeConfig::default())
            ),
            signer.address()
        );
        assert_eq!(L2P2pSigner::address(&signer), signer.address());
    }

    #[tokio::test]
    async fn new_block_and_batch_signatures_are_domain_separated() {
        let signer = local_signer(1);
        let block_preimage = new_block_signing_preimage(&CHAIN, &header(), &fee_config());
        let batch_preimage = batch_signing_preimage(&CHAIN, &batch());
        assert_eq!(block_preimage.first(), Some(&0x19));
        assert_eq!(batch_preimage.first(), Some(&0x19));
        assert_ne!(block_preimage.get(..24), batch_preimage.get(..24));

        let block_signature = L2P2pSigner::sign(&signer, block_preimage).await.unwrap();
        assert_ne!(
            recover(&block_signature, batch_hash(&CHAIN, &batch())),
            signer.address()
        );
        let batch_signature = L2P2pSigner::sign(&signer, batch_preimage).await.unwrap();
        assert_ne!(
            recover(
                &batch_signature,
                new_block_hash(&CHAIN, &header(), &fee_config())
            ),
            signer.address()
        );
    }

    #[tokio::test]
    async fn local_signer_signs_batch_recoverable_from_batch_hash() {
        let signer = local_signer(1);
        let batch = batch();
        let signature = L2P2pSigner::sign(&signer, batch_signing_preimage(&CHAIN, &batch))
            .await
            .unwrap();

        assert!(matches!(signature[64], 0 | 1));
        assert_eq!(
            recover(&signature, batch_hash(&CHAIN, &batch)),
            signer.address()
        );

        let other_batch = Batch {
            last_block: 21,
            ..batch
        };
        assert_ne!(
            recover(&signature, batch_hash(&CHAIN, &other_batch)),
            signer.address()
        );
    }

    #[test]
    fn ethereum_v_is_normalized_to_a_recovery_id() {
        let Signer::Local(signer) = local_signer(1) else {
            unreachable!()
        };
        let digest = batch_hash(&CHAIN, &batch());
        for byte in 1..=40u8 {
            let mut bytes = signer
                .sign(Bytes::copy_from_slice(&[byte]))
                .to_fixed_bytes();
            let recovery_id = bytes[64];
            bytes[64] = recovery_id + 27;
            let normalized = normalize_recovery_id(Signature::from(bytes)).unwrap();
            assert_eq!(normalized[64], recovery_id);
            assert_eq!(normalized[..64], bytes[..64]);
        }

        let signature = signer.sign(batch_signing_preimage(&CHAIN, &batch()));
        let mut web3signer_format = signature.to_fixed_bytes();
        web3signer_format[64] += 27;
        let normalized = normalize_recovery_id(Signature::from(web3signer_format)).unwrap();
        assert_eq!(recover(&normalized, digest), signer.address);
        assert_eq!(normalize_recovery_id(signature).unwrap(), signature);
    }

    #[test]
    fn invalid_recovery_ids_are_rejected() {
        for v in [2u8, 3, 26, 29, 30, 255] {
            let mut bytes = [7u8; 65];
            bytes[64] = v;
            assert!(
                normalize_recovery_id(Signature::from(bytes)).is_err(),
                "recovery id {v} was accepted"
            );
        }
    }

    /// Serves `app` on a local port and returns its URL.
    async fn serve(app: axum::Router) -> Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Url::parse(&format!("http://{addr}/")).unwrap()
    }

    /// Signs `keccak(data)` and returns `v` as 27 or 28, like Web3Signer.
    async fn fake_web3signer(secret_key: SecretKey) -> Url {
        let app = axum::Router::new().fallback(move |body: String| async move {
            let request: serde_json::Value = serde_json::from_str(&body).unwrap();
            let data =
                hex::decode(request["data"].as_str().unwrap().trim_start_matches("0x")).unwrap();
            let mut signature = LocalSigner::new(secret_key)
                .sign(data.into())
                .to_fixed_bytes();
            signature[64] += 27;
            format!("0x{}", hex::encode(signature))
        });
        serve(app).await
    }

    #[tokio::test]
    async fn an_oversized_response_from_the_remote_signer_is_rejected() {
        let public_key = SecretKey::from_slice(&[9; 32])
            .unwrap()
            .public_key(SECP256K1);
        for (length, fits) in [
            (MAX_REMOTE_SIGNER_RESPONSE, true),
            (MAX_REMOTE_SIGNER_RESPONSE + 1, false),
        ] {
            let text = "a".repeat(length - 2);
            let body = format!("\"{text}\"");
            let app = axum::Router::new().fallback(move || async move { body });
            let signer = RemoteSigner::new(serve(app).await, public_key);

            let too_large = SignerError::ResponseTooLarge.to_string();
            let error = signer.sign(Bytes::from_static(b"data")).await.unwrap_err();
            assert_eq!(matches!(error, SignerError::ResponseTooLarge), !fits);
            let expected_health = if fits { text } else { too_large };
            assert_eq!(
                signer.health().await,
                serde_json::Value::from(expected_health)
            );
        }
    }

    #[tokio::test]
    async fn remote_signer_signatures_recover_to_its_address() {
        let secret_key = SecretKey::from_slice(&[9; 32]).unwrap();
        let url = fake_web3signer(secret_key).await;
        let signer: Signer =
            RemoteSigner::new(url, secret_key.public_key(secp256k1::SECP256K1)).into();

        let header = header();
        let raw = signer
            .sign(new_block_signing_preimage(&CHAIN, &header, &fee_config()))
            .await
            .unwrap();
        assert!(matches!(raw[64], 27 | 28));

        let block_signature = L2P2pSigner::sign(
            &signer,
            new_block_signing_preimage(&CHAIN, &header, &fee_config()),
        )
        .await
        .unwrap();
        assert_eq!(
            recover(
                &block_signature,
                new_block_hash(&CHAIN, &header, &fee_config())
            ),
            signer.address()
        );

        let batch = batch();
        let batch_signature = L2P2pSigner::sign(&signer, batch_signing_preimage(&CHAIN, &batch))
            .await
            .unwrap();
        assert_eq!(
            recover(&batch_signature, batch_hash(&CHAIN, &batch)),
            signer.address()
        );
    }
}
