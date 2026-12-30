// Every `unsafe` block in this crate states the invariant it relies on. See
// `.github/unsafe-inventory.txt` for which of them run under Miri.
#![deny(clippy::undocumented_unsafe_blocks)]

pub use ethereum_types::*;
pub mod constants;
pub mod serde_utils;
pub mod types;
pub mod validation;
pub use bytes::Bytes;
pub mod base64;
#[cfg(feature = "bench-profile")]
pub mod bench_profile;
pub mod errors;
pub mod evm;
pub mod fd_limit;
pub mod genesis_utils;
pub mod rkyv_utils;
pub mod seeded_hash;
pub mod tracing;
pub mod utils;

pub use errors::InvalidBlockError;
pub use ethrex_crypto::{CryptoError, NativeCrypto};
pub use validation::{
    DecodedTransactionRlp, SizedBlock, VerifiedTxRlpVec, get_total_blob_gas,
    validate_bal_code_sizes, validate_block_access_list_hash, validate_block_access_list_size,
    validate_block_pre_execution, validate_burned_fees, validate_gas_used,
    validate_header_bal_indices, validate_receipts_root_and_logs_bloom, validate_requests_hash,
    validate_sized_block_pre_execution, validate_supplied_block_access_list,
};
