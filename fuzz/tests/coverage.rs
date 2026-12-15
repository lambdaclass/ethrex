//! The fuzz targets must fail loudly when the protocol code grows, not quietly test less.
//!
//! Message ids are never listed here: they come from `Message::code` and `Message::decode`
//! through `ethrex_fuzz::dispatchable_messages`, and the variant list from
//! `message_variants!` in the p2p crate, whose `match` has no wildcard arm. A new message
//! type therefore does not compile until it is named there, and then fails these tests
//! until it has a sample and a checked-in seed.

use std::{collections::BTreeSet, fs, path::Path};

use ethrex_fuzz::{
    RLP_TYPES, block_headers, dispatchable_messages, p2p_message, roundtrip_selected,
};
use ethrex_p2p::rlpx::connection::fuzzing::{
    HeadersHarness, MESSAGE_VARIANTS, eth_versions, snap_versions,
};

fn seeds(target: &str) -> Vec<Vec<u8>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("seeds")
        .join(target);
    let mut seeds = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display())) {
        let path = entry.expect("seed dir entry").path();
        seeds.push(fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display())));
    }
    seeds
}

/// Every message variant has a sample that the node's own dispatch decodes back to it
/// under at least one negotiated version pair.
#[test]
fn every_message_variant_is_dispatchable() {
    let dispatchable: BTreeSet<_> = dispatchable_messages()
        .into_iter()
        .map(|(_, _, variant)| variant)
        .collect();
    let missing: Vec<_> = MESSAGE_VARIANTS
        .iter()
        .filter(|variant| !dispatchable.contains(*variant))
        .collect();
    assert!(
        missing.is_empty(),
        "no sample in `sample_messages` decodes back to {missing:?}: add one"
    );
}

/// Every (eth version, snap version, message) the dispatch accepts is reached by a
/// checked-in `p2p_message` seed, through the target's own input format and selectors.
#[test]
fn p2p_message_seeds_reach_every_message_id_of_every_version() {
    let reached: BTreeSet<_> = seeds("p2p_message")
        .iter()
        .filter_map(|seed| {
            let variant = p2p_message(seed)?;
            Some((
                usize::from(seed[0]) % eth_versions().len(),
                usize::from(seed[1]) % snap_versions().len(),
                variant,
            ))
        })
        .collect();
    let missing: Vec<_> = dispatchable_messages()
        .into_iter()
        .map(|(eth, snap, variant)| (usize::from(eth), usize::from(snap), variant))
        .filter(|key| !reached.contains(key))
        .collect();
    assert!(
        missing.is_empty(),
        "no p2p_message seed reaches (eth selector, snap selector, message) {missing:?}; \
         regenerate the seeds: cargo run --example gen_seeds (in fuzz/)"
    );
}

/// The selectors reach every version: selector `i` must name the `i`-th version.
#[test]
fn selectors_reach_every_version() {
    for (selector, version) in (0u8..).zip(eth_versions()) {
        assert_eq!(
            format!("{:?}", ethrex_fuzz::eth_version(selector)),
            format!("{version:?}")
        );
    }
    for (selector, version) in (0u8..).zip(snap_versions()) {
        assert_eq!(ethrex_fuzz::snap_version(selector), version);
    }
}

/// Every type the RLP targets decode as has a seed, and every selector byte picks a type.
#[test]
fn rlp_seeds_cover_every_type() {
    let selectors: BTreeSet<_> = seeds("rlp_decode")
        .iter()
        .filter_map(|seed| seed.first().map(|s| usize::from(*s) % RLP_TYPES.len()))
        .collect();
    let missing: Vec<_> = RLP_TYPES
        .iter()
        .enumerate()
        .filter(|(index, _)| !selectors.contains(index))
        .map(|(_, name)| name)
        .collect();
    assert!(
        missing.is_empty(),
        "no rlp_decode seed for {missing:?}; regenerate the seeds"
    );
    assert!(
        RLP_TYPES.len() <= 256,
        "a selector byte must reach every type"
    );
}

/// The seeds pass the targets' own checks: every RLP seed is canonical for its type, and
/// every `block_headers` seed is served within its request. A seed that fails here would
/// stop the fuzzer before it mutates anything.
#[test]
fn seeds_pass_the_targets_checks() {
    for seed in seeds("rlp_decode") {
        if let Some((selector, rlp)) = seed.split_first() {
            roundtrip_selected(*selector, rlp);
        }
    }
    let harness = HeadersHarness::new();
    for seed in seeds("block_headers") {
        block_headers(&harness, &seed);
    }
}
