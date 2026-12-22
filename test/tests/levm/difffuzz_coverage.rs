//! Every precompile LEVM serves, at every fork it supports, must have a differential fuzzer, and
//! LEVM's three views of which addresses are precompiles must agree.
//!
//! `difffuzz_covers_every_precompile` runs over every supported fork, Paris to the latest `Fork`
//! variant (read from serde, so a new fork is picked up without an edit). For each fork it builds,
//! with full 20-byte addresses:
//!
//! - the registration table: `precompiles_for_fork`;
//! - `is_precompile` for L1 and for L2;
//! - the dispatch: every probed address for which `execute_precompile` does not answer "not a
//!   precompile".
//!
//! The probe covers every address below 2^16 plus, for each of the 20 byte positions, every
//! address with a single non-zero byte there, so a precompile registered at a high address is
//! seen too. The views must agree exactly, up to the differences LEVM has on purpose, each listed
//! below: `is_precompile` on L1 adds EXECUTE from LStar; on L2 it adds P256VERIFY at every fork
//! (RIP-7212) and leaves EXECUTE out; the dispatch is fork-agnostic (the VM gates by fork with
//! `is_precompile` before it dispatches), so it serves the whole table at every fork, plus
//! EXECUTE from LStar. Any other disagreement fails, as does any served address that is neither
//! in `COVERED`, mapped to the quick test that fuzzes it through the dispatch, nor in `EXCLUDED`
//! with a reason. A precompile added to LEVM, or one moved to another fork or address, therefore
//! fails this test until the mapping is updated. The mapping holds function pointers, so renaming
//! or removing a fuzzer breaks the build rather than the mapping.

use std::collections::BTreeSet;

use ethrex_common::{
    Address, H160,
    types::{BlockHeader, ChainConfig, Fork},
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    environment::EVMConfig,
    errors::{InternalError, VMError},
    precompiles::{PRECOMPILES, execute_precompile, is_precompile, precompiles_for_fork},
    vm::VMType,
};

use super::{
    difffuzz_bls, difffuzz_bls_ops, difffuzz_kzg,
    difffuzz_precompiles::{self, latest_fork, supported_forks},
};
use crate::crypto::difffuzz_bn254;

const fn addr(low: u16) -> Address {
    let mut a = [0u8; 20];
    let b = low.to_be_bytes();
    a[18] = b[0];
    a[19] = b[1];
    H160(a)
}

const P256VERIFY: Address = addr(0x100);
const EXECUTE: Address = addr(0x101);

/// Each precompile address with the quick test that fuzzes it through `execute_precompile`.
const COVERED: &[(Address, fn())] = &[
    (addr(0x01), difffuzz_precompiles::difffuzz_precompiles_quick),
    (addr(0x02), difffuzz_precompiles::difffuzz_precompiles_quick),
    (addr(0x03), difffuzz_precompiles::difffuzz_precompiles_quick),
    (addr(0x04), difffuzz_precompiles::difffuzz_precompiles_quick),
    (addr(0x05), difffuzz_precompiles::difffuzz_precompiles_quick),
    (addr(0x06), difffuzz_bn254::difffuzz_bn254_quick),
    (addr(0x07), difffuzz_bn254::difffuzz_bn254_quick),
    (addr(0x08), difffuzz_bn254::difffuzz_bn254_quick),
    (addr(0x09), difffuzz_precompiles::difffuzz_precompiles_quick),
    (addr(0x0a), difffuzz_kzg::difffuzz_kzg_quick),
    (addr(0x0b), difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (addr(0x0c), difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (addr(0x0d), difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (addr(0x0e), difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (addr(0x0f), difffuzz_bls::difffuzz_bls_quick),
    (addr(0x10), difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (addr(0x11), difffuzz_bls_ops::difffuzz_bls_ops_quick),
    (P256VERIFY, difffuzz_precompiles::difffuzz_precompiles_quick),
];

/// Precompiles deliberately left out, with the reason.
const EXCLUDED: &[(Address, &str)] = &[(
    EXECUTE,
    "EXECUTE (EIP-8079, native rollups, LStar): it re-executes a whole L2 block against a \
     stateless witness, so its result is not a function of the input bytes that an independent \
     crypto implementation could model",
)];

/// The fork each precompile activates at, written from the EIPs rather than read from LEVM's
/// table, so a change that moves an activation in the table and in `is_precompile` together
/// still fails. Pre-merge activations are clamped to Paris, the first supported fork. EXECUTE
/// is gated separately (L1 at LStar), as the checks below model.
const ACTIVATION: &[(Address, Fork)] = &[
    (addr(0x01), Fork::Paris),
    (addr(0x02), Fork::Paris),
    (addr(0x03), Fork::Paris),
    (addr(0x04), Fork::Paris),
    (addr(0x05), Fork::Paris),
    (addr(0x06), Fork::Paris),
    (addr(0x07), Fork::Paris),
    (addr(0x08), Fork::Paris),
    (addr(0x09), Fork::Paris),
    // EIP-4844
    (addr(0x0a), Fork::Cancun),
    // EIP-2537
    (addr(0x0b), Fork::Prague),
    (addr(0x0c), Fork::Prague),
    (addr(0x0d), Fork::Prague),
    (addr(0x0e), Fork::Prague),
    (addr(0x0f), Fork::Prague),
    (addr(0x10), Fork::Prague),
    (addr(0x11), Fork::Prague),
    // EIP-7951
    (P256VERIFY, Fork::Osaka),
];

/// Every address below 2^16, every address with one non-zero byte at any position, and every
/// address in `registered` with one non-zero byte added above its 16-bit suffix, so a lookup
/// that stops checking the high bytes and aliases such an address to a registered one fails.
fn probe_addresses(registered: &BTreeSet<Address>) -> BTreeSet<Address> {
    let mut out: BTreeSet<Address> = (0..=u16::MAX).map(addr).collect();
    for pos in 0..20 {
        for byte in 1..=u8::MAX {
            let mut a = [0u8; 20];
            a[pos] = byte;
            out.insert(H160(a));
        }
    }
    for registered in registered {
        for pos in 0..18 {
            for byte in [0x01, 0x80, 0xff] {
                let mut a = registered.0;
                a[pos] = byte;
                out.insert(H160(a));
            }
        }
    }
    out
}

fn fmt(set: &BTreeSet<Address>) -> Vec<String> {
    set.iter().map(|a| format!("{a:#x}")).collect()
}

/// Asserts that `got` is `want`, naming both differences.
fn assert_same(fork: Fork, what: &str, got: &BTreeSet<Address>, want: &BTreeSet<Address>) {
    let extra: BTreeSet<Address> = got.difference(want).copied().collect();
    let missing: BTreeSet<Address> = want.difference(got).copied().collect();
    assert!(
        extra.is_empty() && missing.is_empty(),
        "{fork:?}: {what} disagrees with the registration table: extra {:?}, missing {:?}",
        fmt(&extra),
        fmt(&missing)
    );
}

#[test]
fn difffuzz_covers_every_precompile() {
    let forks = supported_forks();
    assert!(
        forks.first() == Some(&Fork::Paris) && latest_fork() >= Fork::Osaka,
        "supported forks parsed as {forks:?}"
    );
    let whole_table: BTreeSet<Address> = PRECOMPILES.iter().map(|p| p.address).collect();
    let mut registered = whole_table.clone();
    registered.insert(EXECUTE);
    let probes = probe_addresses(&registered);
    let covered: BTreeSet<Address> = COVERED.iter().map(|(a, _)| *a).collect();
    let excluded: BTreeSet<Address> = EXCLUDED.iter().map(|(a, _)| *a).collect();
    assert_eq!(covered.len(), COVERED.len(), "an address is listed twice");
    let mut served_anywhere = BTreeSet::new();

    for fork in forks {
        let table: BTreeSet<Address> = precompiles_for_fork(fork).map(|p| p.address).collect();
        let pinned: BTreeSet<Address> = ACTIVATION
            .iter()
            .filter(|(_, since)| *since <= fork)
            .map(|(a, _)| *a)
            .collect();
        assert_eq!(
            fmt(&table),
            fmt(&pinned),
            "{fork:?}: the registration table disagrees with the activation forks pinned in \
             ACTIVATION; if an activation really moved, update ACTIVATION too"
        );
        let l1: BTreeSet<Address> = probes
            .iter()
            .copied()
            .filter(|a| is_precompile(a, fork, VMType::L1))
            .collect();
        let l2: BTreeSet<Address> = probes
            .iter()
            .copied()
            .filter(|a| is_precompile(a, fork, VMType::L2(Default::default())))
            .collect();
        let dispatch: BTreeSet<Address> = probes
            .iter()
            .copied()
            .filter(|a| {
                let mut gas = 0;
                let probe = execute_precompile(*a, &[], &mut gas, fork, None, &NativeCrypto, None);
                !matches!(&probe, Err(VMError::Internal(e))
                    if **e == InternalError::InvalidPrecompileAddress)
            })
            .collect();

        let with_execute = |mut s: BTreeSet<Address>| {
            if fork >= Fork::LStar {
                s.insert(EXECUTE);
            }
            s
        };
        assert_same(
            fork,
            "is_precompile (L1)",
            &l1,
            &with_execute(table.clone()),
        );
        let mut l2_want = table.clone();
        l2_want.insert(P256VERIFY);
        assert_same(fork, "is_precompile (L2)", &l2, &l2_want);
        assert_same(
            fork,
            "the dispatch",
            &dispatch,
            &with_execute(whole_table.clone()),
        );

        let served: BTreeSet<Address> = table.iter().chain(&l1).chain(&l2).copied().collect();
        let uncovered: BTreeSet<Address> = served
            .difference(&covered.union(&excluded).copied().collect())
            .copied()
            .collect();
        assert!(
            uncovered.is_empty(),
            "precompiles served at {fork:?} with no differential fuzzer: {:?}; add one and list \
             it in COVERED, or list the address in EXCLUDED with the reason",
            fmt(&uncovered)
        );
        served_anywhere.extend(served);
        served_anywhere.extend(dispatch);
    }

    // Stale entries: a mapping for an address LEVM no longer serves is a fuzzer testing nothing.
    let stale: BTreeSet<Address> = covered
        .union(&excluded)
        .filter(|a| !served_anywhere.contains(a))
        .copied()
        .collect();
    assert!(
        stale.is_empty(),
        "listed but served at no supported fork: {:?}",
        fmt(&stale)
    );
}

/// A BPO fork changes only blob parameters (EIP-7892), whatever fork it comes after: the fork
/// LEVM executes with on a chain that also schedules one must run the same precompiles as
/// without it, on L1 and on L2. `eth_config` lists the precompiles of that same fork. Every
/// BPO fork is added alone to a chain on every other fork, so before Osaka too.
#[test]
fn difffuzz_bpo_fork_keeps_every_precompile() {
    let schedules: [fn(&mut ChainConfig); 8] = [
        |_| {},
        |config| config.shanghai_time = Some(0),
        |config| config.cancun_time = Some(0),
        |config| config.prague_time = Some(0),
        |config| config.osaka_time = Some(0),
        |config| config.amsterdam_time = Some(0),
        |config| config.hegota_time = Some(0),
        |config| config.lstar_time = Some(0),
    ];
    let bpo_schedules: [fn(&mut ChainConfig); 5] = [
        |config| config.bpo1_time = Some(0),
        |config| config.bpo2_time = Some(0),
        |config| config.bpo3_time = Some(0),
        |config| config.bpo4_time = Some(0),
        |config| config.bpo5_time = Some(0),
    ];
    let bpo_forks = Fork::BPO1..=Fork::BPO5;
    let registered: Vec<Address> = PRECOMPILES
        .iter()
        .map(|p| p.address)
        .chain([EXECUTE])
        .collect();
    let executed_fork = |config: &ChainConfig| {
        EVMConfig::new_from_chain_config(config, &BlockHeader::default()).fork
    };

    let mut config = ChainConfig::default();
    let mut base_forks = Vec::new();
    for schedule in schedules {
        schedule(&mut config);
        let base = executed_fork(&config);
        base_forks.push(base);
        for bpo_schedule in bpo_schedules {
            let mut with_bpo = config;
            bpo_schedule(&mut with_bpo);
            let fork = executed_fork(&with_bpo);
            for vm_type in [VMType::L1, VMType::L2(Default::default())] {
                let run_at = |fork| -> BTreeSet<Address> {
                    registered
                        .iter()
                        .copied()
                        .filter(|address| is_precompile(address, fork, vm_type))
                        .collect()
                };
                assert_eq!(
                    fmt(&run_at(fork)),
                    fmt(&run_at(base)),
                    "with a BPO fork, {base:?} runs as {fork:?} on {vm_type:?}"
                );
            }
        }
    }
    // Every fork LEVM runs but the BPO ones was a base.
    let expected: Vec<Fork> = supported_forks()
        .into_iter()
        .filter(|fork| !bpo_forks.contains(fork))
        .collect();
    assert_eq!(base_forks, expected);
}
