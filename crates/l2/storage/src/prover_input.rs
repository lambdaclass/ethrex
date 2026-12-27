//! How the rollup store encodes a batch's [`ProverInputData`].
//!
//! An rkyv archive does not say which layout it was written with, so each row does:
//! - a row that ends in [`U256_FEE_CAPS_TAG`] holds the current layout;
//! - a row without it was written while the fee caps of type 2, 3 and 4 transactions were
//!   `u64`, and is read through the `U64FeeCaps*` mirrors of that layout.
//!
//! Old rows must stay readable: after an upgrade, the batches committed by the previous
//! version still have to be proved by the previous version's prover, and the upgraded node
//! is the one that serves it their inputs.

use ethrex_common::rkyv_utils::{
    AccessListItemWrapper, BytesWrapper, H160Wrapper, H256Wrapper, U256Wrapper,
};
use ethrex_common::types::{
    AccessList, AuthorizationList, Block, BlockBody, BlockHeader, EIP1559Transaction,
    EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, FeeTokenTransaction,
    FrameTransaction, LegacyTransaction, PrivilegedL2Transaction, Transaction, TxKind, Withdrawal,
    blobs_bundle::{Commitment, Proof},
    block_execution_witness::ExecutionWitness,
    fee_config::FeeConfig,
};
use ethrex_common::{Address, Bytes, H256, U256};
use ethrex_l2_common::prover::ProverInputData;
use rkyv::{Archive, Deserialize, rancor::Error, with::Map};

/// Ends every row whose transactions have 256-bit fee caps.
///
/// No untagged row ends like this. An archive ends with its root, whose last field is the
/// `fee_configs` vector, whose last four bytes are its length, and these four read as a
/// length above four billion.
const U256_FEE_CAPS_TAG: &[u8] = b"feeU256\xff";

pub(crate) fn encode(input: &ProverInputData) -> Result<Vec<u8>, Error> {
    let mut row = rkyv::to_bytes::<Error>(input)?.to_vec();
    row.extend_from_slice(U256_FEE_CAPS_TAG);
    Ok(row)
}

pub(crate) fn decode(row: &[u8]) -> Result<ProverInputData, Error> {
    match row.strip_suffix(U256_FEE_CAPS_TAG) {
        Some(archive) => rkyv::from_bytes::<ProverInputData, Error>(archive),
        None => rkyv::from_bytes::<U64FeeCapsProverInput, Error>(row).map(Into::into),
    }
}

/// [`ProverInputData`] with `u64` fee caps.
#[derive(Archive, Deserialize)]
struct U64FeeCapsProverInput {
    blocks: Vec<U64FeeCapsBlock>,
    execution_witness: ExecutionWitness,
    elasticity_multiplier: u64,
    blob_commitment: Commitment,
    blob_proof: Proof,
    fee_configs: Vec<FeeConfig>,
}

#[derive(Archive, Deserialize)]
struct U64FeeCapsBlock {
    header: BlockHeader,
    body: U64FeeCapsBlockBody,
}

#[derive(Archive, Deserialize)]
struct U64FeeCapsBlockBody {
    transactions: Vec<U64FeeCapsTransaction>,
    ommers: Vec<BlockHeader>,
    withdrawals: Option<Vec<Withdrawal>>,
}

// The variants keep the order of `Transaction`: an archive identifies them by position.
#[derive(Archive, Deserialize)]
enum U64FeeCapsTransaction {
    Legacy(LegacyTransaction),
    EIP2930(EIP2930Transaction),
    EIP1559(U64FeeCapsEIP1559Transaction),
    EIP4844(U64FeeCapsEIP4844Transaction),
    EIP7702(U64FeeCapsEIP7702Transaction),
    PrivilegedL2(PrivilegedL2Transaction),
    FeeToken(FeeTokenTransaction),
    Frame(FrameTransaction),
}

#[derive(Archive, Deserialize)]
struct U64FeeCapsEIP1559Transaction {
    chain_id: u64,
    nonce: u64,
    max_priority_fee_per_gas: u64,
    max_fee_per_gas: u64,
    gas_limit: u64,
    to: TxKind,
    #[rkyv(with = U256Wrapper)]
    value: U256,
    #[rkyv(with = BytesWrapper)]
    data: Bytes,
    #[rkyv(with = Map<AccessListItemWrapper>)]
    access_list: AccessList,
    #[rkyv(with = U256Wrapper)]
    signature_y_parity: U256,
    #[rkyv(with = U256Wrapper)]
    signature_r: U256,
    #[rkyv(with = U256Wrapper)]
    signature_s: U256,
}

#[derive(Archive, Deserialize)]
struct U64FeeCapsEIP4844Transaction {
    chain_id: u64,
    nonce: u64,
    max_priority_fee_per_gas: u64,
    max_fee_per_gas: u64,
    gas: u64,
    #[rkyv(with = H160Wrapper)]
    to: Address,
    #[rkyv(with = U256Wrapper)]
    value: U256,
    #[rkyv(with = BytesWrapper)]
    data: Bytes,
    #[rkyv(with = Map<AccessListItemWrapper>)]
    access_list: AccessList,
    #[rkyv(with = U256Wrapper)]
    max_fee_per_blob_gas: U256,
    #[rkyv(with = Map<H256Wrapper>)]
    blob_versioned_hashes: Vec<H256>,
    #[rkyv(with = U256Wrapper)]
    signature_y_parity: U256,
    #[rkyv(with = U256Wrapper)]
    signature_r: U256,
    #[rkyv(with = U256Wrapper)]
    signature_s: U256,
}

#[derive(Archive, Deserialize)]
struct U64FeeCapsEIP7702Transaction {
    chain_id: u64,
    nonce: u64,
    max_priority_fee_per_gas: u64,
    max_fee_per_gas: u64,
    gas_limit: u64,
    #[rkyv(with = H160Wrapper)]
    to: Address,
    #[rkyv(with = U256Wrapper)]
    value: U256,
    #[rkyv(with = BytesWrapper)]
    data: Bytes,
    #[rkyv(with = Map<AccessListItemWrapper>)]
    access_list: AccessList,
    authorization_list: AuthorizationList,
    #[rkyv(with = U256Wrapper)]
    signature_y_parity: U256,
    #[rkyv(with = U256Wrapper)]
    signature_r: U256,
    #[rkyv(with = U256Wrapper)]
    signature_s: U256,
}

impl From<U64FeeCapsProverInput> for ProverInputData {
    fn from(input: U64FeeCapsProverInput) -> Self {
        Self {
            blocks: input.blocks.into_iter().map(Into::into).collect(),
            execution_witness: input.execution_witness,
            elasticity_multiplier: input.elasticity_multiplier,
            blob_commitment: input.blob_commitment,
            blob_proof: input.blob_proof,
            fee_configs: input.fee_configs,
        }
    }
}

impl From<U64FeeCapsBlock> for Block {
    fn from(block: U64FeeCapsBlock) -> Self {
        Self::new(
            block.header,
            BlockBody {
                transactions: block
                    .body
                    .transactions
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                ommers: block.body.ommers,
                withdrawals: block.body.withdrawals,
            },
        )
    }
}

impl From<U64FeeCapsTransaction> for Transaction {
    fn from(tx: U64FeeCapsTransaction) -> Self {
        match tx {
            U64FeeCapsTransaction::Legacy(tx) => Self::LegacyTransaction(tx),
            U64FeeCapsTransaction::EIP2930(tx) => Self::EIP2930Transaction(tx),
            U64FeeCapsTransaction::EIP1559(tx) => Self::EIP1559Transaction(tx.into()),
            U64FeeCapsTransaction::EIP4844(tx) => Self::EIP4844Transaction(tx.into()),
            U64FeeCapsTransaction::EIP7702(tx) => Self::EIP7702Transaction(tx.into()),
            U64FeeCapsTransaction::PrivilegedL2(tx) => Self::PrivilegedL2Transaction(tx),
            U64FeeCapsTransaction::FeeToken(tx) => Self::FeeTokenTransaction(tx),
            U64FeeCapsTransaction::Frame(tx) => Self::FrameTransaction(tx),
        }
    }
}

impl From<U64FeeCapsEIP1559Transaction> for EIP1559Transaction {
    fn from(tx: U64FeeCapsEIP1559Transaction) -> Self {
        Self {
            chain_id: tx.chain_id,
            nonce: tx.nonce,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas.into(),
            max_fee_per_gas: tx.max_fee_per_gas.into(),
            gas_limit: tx.gas_limit,
            to: tx.to,
            value: tx.value,
            data: tx.data,
            access_list: tx.access_list,
            signature_y_parity: tx.signature_y_parity,
            signature_r: tx.signature_r,
            signature_s: tx.signature_s,
            ..Default::default()
        }
    }
}

impl From<U64FeeCapsEIP4844Transaction> for EIP4844Transaction {
    fn from(tx: U64FeeCapsEIP4844Transaction) -> Self {
        Self {
            chain_id: tx.chain_id,
            nonce: tx.nonce,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas.into(),
            max_fee_per_gas: tx.max_fee_per_gas.into(),
            gas: tx.gas,
            to: tx.to,
            value: tx.value,
            data: tx.data,
            access_list: tx.access_list,
            max_fee_per_blob_gas: tx.max_fee_per_blob_gas,
            blob_versioned_hashes: tx.blob_versioned_hashes,
            signature_y_parity: tx.signature_y_parity,
            signature_r: tx.signature_r,
            signature_s: tx.signature_s,
            ..Default::default()
        }
    }
}

impl From<U64FeeCapsEIP7702Transaction> for EIP7702Transaction {
    fn from(tx: U64FeeCapsEIP7702Transaction) -> Self {
        Self {
            chain_id: tx.chain_id,
            nonce: tx.nonce,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas.into(),
            max_fee_per_gas: tx.max_fee_per_gas.into(),
            gas_limit: tx.gas_limit,
            to: tx.to,
            value: tx.value,
            data: tx.data,
            access_list: tx.access_list,
            authorization_list: tx.authorization_list,
            signature_y_parity: tx.signature_y_parity,
            signature_r: tx.signature_r,
            signature_s: tx.signature_s,
            ..Default::default()
        }
    }
}
