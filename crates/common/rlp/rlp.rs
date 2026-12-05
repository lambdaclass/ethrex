#![no_std]
// Every `unsafe` block in this crate states the invariant it relies on and is
// exercised under Miri (see `.github/workflows/pr-main_miri.yaml`).
#![deny(clippy::undocumented_unsafe_blocks)]
// Tests may panic: the crate's panic lints (see Cargo.toml) apply to the code they test.
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used,
    )
)]

extern crate alloc;

pub mod constants;
pub mod decode;
pub mod encode;
pub mod error;
pub mod structs;
