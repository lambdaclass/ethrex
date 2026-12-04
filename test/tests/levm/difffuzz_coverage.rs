//! Every precompile LEVM serves must have a differential fuzzer.
//!
//! `difffuzz_covers_every_precompile` finds the latest `Fork` variant, collects every address
//! LEVM treats as a precompile there, from three sources (the `PRECOMPILES` table filtered by
//! `precompiles_for_fork`, `is_precompile` for L1 and L2 over the 16-bit address range, and a
//! probe of `execute_precompile` itself over the same range), and fails for any address that is
//! neither in `COVERED`, mapped to the quick test that fuzzes it through the dispatch, nor in
//! `EXCLUDED` with a reason. A precompile added to LEVM therefore fails this test until it gets
//! a fuzzer or a written exclusion. The mapping holds function pointers, so renaming or removing
//! a fuzzer breaks the build rather than the mapping.

use std::collections::BTreeSet;

use ethrex_common::{Address, types::Fork};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    errors::{InternalError, VMError},
    precompiles::{execute_precompile, is_precompile, precompiles_for_fork},
    vm::VMType,
};

use super::{difffuzz_bls, difffuzz_bls_ops, difffuzz_kzg, difffuzz_precompiles};
use crate::crypto::difffuzz_bn254;

/// Each precompile address with the quick test that fuzzes it through `execute_precompile`.
const COVERED: &[(u16, fn())] = &[
    (0x01, difffuzz_precompiles::difffuzz_precompiles_quick),
    (0x02, difffuzz_precompiles::difffuzz_precompiles_quick),
    (0x03, difffuzz_precompiles::difffuzz_precompiles_quick),
    (0x04, difffuzz_precompiles::difffuzz_precompiles_quick),
    (0x05, difffuzz_precompiles::difffuzz_precompiles_quick),
    (0x06, difffuzz_bn254::difffuzz_bn254_quick),
    (0x07, difffuzz_bn254::difffuzz_bn254_quick),
    (0x08, difffuzz_bn254::difffuzz_bn254_quick),
    (0x09, difffuzz_precompiles::difffuzz_precompiles_quick),
    (0x0a, difffuzz_kzg::difffuzz_kzg_quick),
    (0x0b, difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (0x0c, difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (0x0d, difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (0x0e, difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (0x0f, difffuzz_bls::difffuzz_bls_quick),
    (0x10, difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (0x11, difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (0x100, difffuzz_precompiles::difffuzz_precompiles_quick),
];

/// Precompiles deliberately left out, with the reason.
const EXCLUDED: &[(u16, &str)] = &[(
    0x101,
    "EXECUTE (EIP-8079, native rollups, LStar): it re-executes a whole L2 block against a \
     stateless witness, so its result is not a function of the input bytes that an independent \
     crypto implementation could model",
)];

fn address(n: u16) -> Address {
    let mut a = Address::zero();
    a.0[18..].copy_from_slice(&n.to_be_bytes());
    a
}

/// The last `Fork` variant, read from serde's list of expected variants so that a fork added
/// after this test was written is picked up without editing it.
fn latest_fork() -> Fork {
    let err = serde_json::from_str::<Fork>("\"\"").expect_err("the empty name is no fork");
    let msg = err.to_string();
    let last = msg
        .split('`')
        .rev()
        .find(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| panic!("no variant list in {msg:?}"));
    serde_json::from_str(&format!("\"{last}\"")).expect("a listed variant parses")
}

#[test]
fn difffuzz_covers_every_precompile() {
    let fork = latest_fork();
    assert!(fork >= Fork::Osaka, "latest fork parsed as {fork:?}");

    let mut served: BTreeSet<u16> = precompiles_for_fork(fork)
        .map(|p| u16::from_be_bytes([p.address.0[18], p.address.0[19]]))
        .collect();
    for n in 0..=u16::MAX {
        let a = address(n);
        if is_precompile(&a, fork, VMType::L1)
            || is_precompile(&a, fork, VMType::L2(Default::default()))
        {
            served.insert(n);
        }
        // The dispatch itself: anything but "not a precompile" means it serves the address.
        let mut gas = 0;
        let probe = execute_precompile(a, &[], &mut gas, fork, None, &NativeCrypto, None);
        if !matches!(&probe, Err(VMError::Internal(e)) if **e == InternalError::InvalidPrecompileAddress)
        {
            served.insert(n);
        }
    }

    let covered: BTreeSet<u16> = COVERED.iter().map(|(n, _)| *n).collect();
    let excluded: BTreeSet<u16> = EXCLUDED.iter().map(|(n, _)| *n).collect();
    let uncovered: Vec<String> = served
        .iter()
        .filter(|n| !covered.contains(n) && !excluded.contains(n))
        .map(|n| format!("{n:#06x}"))
        .collect();
    assert!(
        uncovered.is_empty(),
        "precompiles served at {fork:?} with no differential fuzzer: {uncovered:?}; add one and \
         list it in COVERED, or list the address in EXCLUDED with the reason"
    );
    // Stale entries: a mapping for an address LEVM no longer serves is a fuzzer testing nothing.
    let stale: Vec<String> = covered
        .union(&excluded)
        .filter(|n| !served.contains(n))
        .map(|n| format!("{n:#06x}"))
        .collect();
    assert!(
        stale.is_empty(),
        "listed but not served at {fork:?}: {stale:?}"
    );
}
