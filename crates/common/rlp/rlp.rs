#![no_std]
// Every `unsafe` block in this crate states the invariant it relies on and is
// exercised under Miri (see `.github/workflows/pr-main_miri.yaml`).
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

pub mod constants;
pub mod decode;
pub mod encode;
pub mod error;
pub mod structs;
