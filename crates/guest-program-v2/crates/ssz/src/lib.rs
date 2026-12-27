//! The stateless input's SSZ: a zero-copy decoder of `StatelessInput`, the
//! `hash_tree_root` of its `NewPayloadRequest`, and the 43-byte `StatelessValidationResult`
//! (execution spec `stateless.py` and `stateless_guest.py`). The request comes in two shapes:
//! Amsterdam's (schema 0x1501) and eth-act's Electra/Fulu one (0x1401, defined by the
//! `stateless-validator-common` crate v0.18.1). [`encode`] is the decoder's inverse, which
//! tests use to build inputs.
//!
//! The spec decodes with remerkleable and then requires the value to re-encode to the input
//! byte for byte (`ethereum/utils/ssz.py:SszContainer.decode_bytes`), so it accepts exactly
//! the canonical encodings of values within their types' bounds. [`decode_stateless_input`]
//! accepts the same set directly: every container's first offset is its fixed-part size,
//! every scope is split exactly between its fields, and every bound is checked.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod decode;
pub mod encode;
pub mod merkle;
pub mod output;

pub use decode::{
    DecodeError, ExecutionPayload, ExecutionRequests, ExecutionWitness, FixedList,
    NewPayloadRequest, PayloadFork, StatelessInput, VarList, decode_stateless_input,
    decode_stateless_input_as,
};
pub use merkle::new_payload_request_root;
pub use output::{OUTPUT_SIZE, SENTINEL, ValidationResult};
