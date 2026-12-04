//! `conformance emit-vectors heap-test --out <dir>`: the `heap-test` ZisK guest's
//! vectors, one case of the heap's checks each (`bin/zisk`'s `heap-test` `run`):
//!
//! - `heap-ok`: case 0, then two MODEXP calls, each a 64-byte base, a 32-byte exponent, a
//!   64-byte modulus and the host's 64-byte result. The moduli start with a non-zero byte, so
//!   each is at least 2^504 and runs on `crypto`'s long path, whose scratch the first call
//!   allocates and the second reuses; the exponents have 256 significant bits; the lengths are
//!   the same and the values differ. Its `.out` is `heap-ok\0`.
//! - `oom-alloc`, `oom-zeroed`, `oom-realloc`: cases 1, 2 and 3, each a request for more than
//!   the heap through one allocator entry point. They end in the out-of-memory halt, so their
//!   `.out` is empty.
//!
//! A `manifest.tsv` names each vector's case and how its run must end.

use std::path::Path;

use crypto::{Crypto, HostCrypto};

use crate::emit_vectors::{clear, write_manifest, write_pair};

/// The `heap-ok` guest's output.
pub const HEAP_OK: &[u8; 8] = b"heap-ok\0";

pub struct Vector {
    pub name: &'static str,
    /// `output`, or `oom` for the out-of-memory halt.
    pub end: &'static str,
    pub input: Vec<u8>,
    pub output: Vec<u8>,
}

/// A MODEXP call of the `heap-ok` case: its operands and the host's result.
fn call(seed: u8) -> Vec<u8> {
    let pattern = |len: usize, salt: u8| -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(salt))
            .collect()
    };
    let base = pattern(64, seed);
    let mut exponent = pattern(32, seed.wrapping_add(1));
    exponent[0] |= 0x80;
    let mut modulus = pattern(64, seed.wrapping_add(2));
    modulus[0] |= 0x80;
    modulus[63] |= 1;
    let mut result = vec![0; modulus.len()];
    assert!(HostCrypto.modexp(&base, &exponent, &modulus, &mut result));
    [base, exponent, modulus, result].concat()
}

pub fn vectors() -> Vec<Vector> {
    let mut heap_ok = vec![0u8];
    heap_ok.extend(call(0x11));
    heap_ok.extend(call(0x5a));
    let oom = |name, case| Vector {
        name,
        end: "oom",
        input: vec![case],
        output: Vec::new(),
    };
    vec![
        Vector {
            name: "heap-ok",
            end: "output",
            input: heap_ok,
            output: HEAP_OK.to_vec(),
        },
        oom("oom-alloc", 1),
        oom("oom-zeroed", 2),
        oom("oom-realloc", 3),
    ]
}

/// Writes the vectors into `out`, replacing the `.bin`, `.out` and `manifest.tsv` files already
/// there, and returns how many it wrote.
pub fn emit(out: &Path) -> Result<usize, String> {
    let vectors = vectors();
    clear(out)?;
    let mut manifest = String::from("name\tcase\tend\n");
    for vector in &vectors {
        write_pair(out, vector.name, &vector.input, &vector.output)?;
        manifest.push_str(&format!(
            "{}\t{}\t{}\n",
            vector.name, vector.input[0], vector.end
        ));
    }
    write_manifest(out, &manifest)?;
    Ok(vectors.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_ok_makes_two_long_path_modexp_calls_of_one_shape() {
        let vectors = vectors();
        let heap_ok = &vectors[0];
        assert_eq!(
            (heap_ok.name, heap_ok.end, heap_ok.input[0]),
            ("heap-ok", "output", 0)
        );
        let calls: Vec<&[u8]> = heap_ok.input[1..].chunks(224).collect();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.len() == 224));
        for call in &calls {
            let (base, rest) = call.split_at(64);
            let (exponent, rest) = rest.split_at(32);
            let (modulus, result) = rest.split_at(64);
            // At least 2^384: crypto's long path, not arith384_mod.
            assert_ne!(modulus[0], 0);
            assert!(exponent[0] >= 0x80, "256 significant bits");
            let mut expected = vec![0; 64];
            assert!(HostCrypto.modexp(base, exponent, modulus, &mut expected));
            assert_eq!(result, expected);
            assert!(result.iter().any(|byte| *byte != 0));
        }
        assert_ne!(calls[0][..160], calls[1][..160], "the operands differ");
        assert_eq!(heap_ok.output, HEAP_OK);
    }

    #[test]
    fn each_allocator_entry_point_has_an_oom_case() {
        let vectors = vectors();
        let cases: Vec<(&str, &[u8], &str)> = vectors
            .iter()
            .skip(1)
            .map(|vector| (vector.name, vector.input.as_slice(), vector.end))
            .collect();
        assert_eq!(
            cases,
            [
                ("oom-alloc", &[1u8][..], "oom"),
                ("oom-zeroed", &[2][..], "oom"),
                ("oom-realloc", &[3][..], "oom"),
            ]
        );
        assert!(
            vectors
                .iter()
                .skip(1)
                .all(|vector| vector.output.is_empty())
        );
    }

    #[test]
    fn emitting_writes_every_pair_and_the_manifest() {
        let out = std::env::temp_dir().join(format!("heap-test-{}", std::process::id()));
        assert_eq!(emit(&out), Ok(4));
        let manifest = std::fs::read_to_string(out.join("manifest.tsv")).unwrap();
        assert_eq!(
            manifest,
            "name\tcase\tend\nheap-ok\t0\toutput\noom-alloc\t1\toom\noom-zeroed\t2\toom\n\
             oom-realloc\t3\toom\n"
        );
        assert_eq!(std::fs::read(out.join("heap-ok.out")).unwrap(), HEAP_OK);
        assert_eq!(std::fs::read(out.join("oom-realloc.bin")).unwrap(), [3]);
        std::fs::remove_dir_all(&out).unwrap();
    }
}
