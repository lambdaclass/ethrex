//! Proofs about the real `math.rs` and `v2.rs`, compiled here from their own files.
#![allow(dead_code)]

#[path = "../../../src/math.rs"]
mod math;
#[path = "../../../src/v2.rs"]
mod v2;

/// `v2.rs` names this type, in code that has no proof here.
mod route {
    pub(crate) struct Trade {
        pub input: f64,
        pub output: f64,
        pub slope: f64,
        pub gas: u64,
    }
}

#[cfg(kani)]
mod proofs;

pub mod small;
