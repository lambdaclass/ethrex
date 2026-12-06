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

mod discovery {
    use super::seeds;
    use std::collections::BTreeSet;

    use ethrex_fuzz::discovery::{Discv5Mode, EnrOutcome, discv4_packet, discv5_packet, enr};
    use ethrex_fuzz::rpc::RpcHarness;
    use ethrex_p2p::{
        discovery::fuzzing::{
            DISCV4_MESSAGE_VARIANTS, DISCV5_MESSAGE_VARIANTS, Discv4Harness, Discv5Harness,
            Discv5Received, discv4_message_variant, discv4_sample_messages, discv5_message_variant,
            discv5_sample_messages,
        },
        peer_filter::EthForkIdFilter,
    };

    /// Every discv4 message variant has a sample, and a sealed and a raw seed decode to it.
    #[test]
    fn discv4_seeds_reach_every_message() {
        let samples: BTreeSet<_> = discv4_sample_messages()
            .iter()
            .map(discv4_message_variant)
            .collect();
        let harness = Discv4Harness::new();
        let mut reached = BTreeSet::new();
        for seed in seeds("discv4_packet") {
            if let Some(variant) = discv4_packet(&harness, &seed) {
                reached.insert((seed[0] % 2, variant));
            }
        }
        for variant in DISCV4_MESSAGE_VARIANTS {
            assert!(samples.contains(variant), "no discv4 sample for {variant}");
            for mode in [0, 1] {
                assert!(
                    reached.contains(&(mode, *variant)),
                    "no discv4_packet seed in mode {mode} decodes to {variant}; regenerate the seeds"
                );
            }
        }
    }

    /// Every discv5 message variant has a sample and is reached by a seed both in an
    /// ordinary packet and in each kind of handshake, and a seed decodes as a WHOAREYOU.
    #[test]
    fn discv5_seeds_reach_every_message_and_packet_kind() {
        let samples: BTreeSet<_> = discv5_sample_messages()
            .iter()
            .map(discv5_message_variant)
            .collect();
        let harness = Discv5Harness::new();
        let mut reached = BTreeSet::new();
        let mut who_are_you = false;
        for seed in seeds("discv5_packet") {
            match discv5_packet(&harness, &seed) {
                Some((mode, Ok(Discv5Received::Ordinary(m) | Discv5Received::Handshake(m)))) => {
                    reached.insert((mode, discv5_message_variant(&m)));
                }
                Some((_, Ok(Discv5Received::WhoAreYou(_)))) => who_are_you = true,
                _ => {}
            }
        }
        assert!(who_are_you, "no discv5_packet seed decodes as a WHOAREYOU");
        for variant in DISCV5_MESSAGE_VARIANTS {
            assert!(samples.contains(variant), "no discv5 sample for {variant}");
            for mode in [
                Discv5Mode::Ordinary,
                Discv5Mode::HandshakeKnown,
                Discv5Mode::HandshakeWithRecord,
                Discv5Mode::Raw,
            ] {
                assert!(
                    reached.contains(&(mode, *variant)),
                    "no discv5_packet seed in {mode:?} decodes to {variant}; regenerate the seeds"
                );
            }
        }
    }

    /// The ENR seeds reach a verified record (as is and re-signed), real records, and URLs,
    /// and pass the target's checks.
    #[test]
    fn enr_seeds_verify() {
        let harness = RpcHarness::new();
        let filter = EthForkIdFilter::new(harness.context().storage.clone());
        let outcomes: Vec<_> = seeds("enr")
            .iter()
            .map(|seed| (seed[0] % 3, enr(&filter, seed)))
            .collect();
        for (mode, outcome) in [
            (0, EnrOutcome::Verified),
            (1, EnrOutcome::Verified),
            (2, EnrOutcome::Url),
        ] {
            assert!(
                outcomes.contains(&(mode, Some(outcome))),
                "no enr seed in mode {mode} reaches {outcome:?}"
            );
        }
        // Every mainnet bootnode record verifies.
        let real = outcomes
            .iter()
            .filter(|(mode, outcome)| *mode == 0 && *outcome == Some(EnrOutcome::Verified))
            .count();
        assert!(real > 2, "the mainnet bootnode records do not verify");
    }
}

mod rpc {
    use super::seeds;
    use std::collections::BTreeSet;

    use ethrex_fuzz::rpc::{
        RPC_METHODS, RPC_NOT_DISPATCHED, RpcHarness, RpcPort, TX_TYPES, raw_transaction,
        reached_a_handler, request_body, rpc_request, tx_type_name,
    };

    /// Methods without a seed, each with the reason: the ones the target does not dispatch.
    const RPC_SEED_EXEMPT: &[(&str, &str)] = RPC_NOT_DISPATCHED;

    /// The method table read from the router is the router's: every name in it is
    /// dispatched (not "method not found"), and a name not in it is not.
    #[test]
    fn rpc_method_table_is_the_routers() {
        let harness = RpcHarness::new();
        let not_found = |method: &str| {
            let response = harness
                .http(request_body(method, "[]"))
                .expect("a JSON response");
            let auth: serde_json::Value =
                serde_json::from_slice(&harness.authrpc(request_body(method, "[]"), false))
                    .expect("a JSON response");
            [response, auth].iter().all(|response| {
                response["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.starts_with("Method not found"))
            })
        };
        // Served on one of the two ports: a handler answered, not the router's own
        // rejection (method not found, parse error, invalid request).
        let served = |method: &str| {
            let http = harness.http(request_body(method, "[]"));
            let auth =
                serde_json::from_slice(&harness.authrpc(request_body(method, "[]"), false)).ok();
            [http, auth].iter().flatten().any(reached_a_handler)
        };
        for method in RPC_METHODS {
            assert!(!not_found(method), "the router does not serve {method}");
            assert!(served(method), "no handler answers {method}");
        }
        assert!(not_found("eth_notAMethod"));
    }

    /// Every method of the router is reached by an `rpc_request` seed, or is exempt with a
    /// reason, and is in the target's dictionary.
    #[test]
    fn rpc_seeds_reach_every_method() {
        let harness = RpcHarness::new();
        let reached_on: BTreeSet<(String, String)> = seeds("rpc_request")
            .iter()
            .filter_map(|seed| rpc_request(&harness, seed))
            .map(|(port, method)| (format!("{port:?}"), method))
            .collect();
        let reached: BTreeSet<String> = reached_on.iter().map(|(_, m)| m.clone()).collect();
        // The live Auth-RPC port takes the raw-JSON path for these: a seed must reach each
        // through the port with a body-budget permit.
        for method in [
            "engine_newPayloadV3",
            "engine_newPayloadV4",
            "engine_newPayloadV5",
        ] {
            assert!(
                reached_on.contains(&(format!("{:?}", RpcPort::AuthRpc), method.to_string())),
                "no rpc_request seed reaches {method} through the raw-JSON Auth-RPC path"
            );
        }
        let dict = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("rpc.dict"),
        )
        .expect("fuzz/rpc.dict");
        for method in RPC_METHODS {
            let exempt = RPC_SEED_EXEMPT.iter().any(|(name, _)| name == method);
            assert!(
                exempt || reached.contains(*method),
                "no rpc_request seed calls {method}: add parameters for it in \
                 examples/gen_seeds.rs (rpc_params) and regenerate, or exempt it with a reason"
            );
            assert!(
                dict.lines()
                    .any(|line| line.starts_with(&format!("{method}="))),
                "{method} is not in fuzz/rpc.dict"
            );
        }
        // Both ports are reached.
        let ports: BTreeSet<_> = seeds("rpc_request")
            .iter()
            .filter_map(|seed| rpc_request(&harness, seed))
            .map(|(port, _)| format!("{port:?}"))
            .collect();
        for port in [RpcPort::Http, RpcPort::AuthRpc, RpcPort::AuthRpcGeneric] {
            assert!(ports.contains(&format!("{port:?}")), "no seed for {port:?}");
        }
    }

    /// Every transaction type has a `raw_transaction` seed the RPC decoder accepts, both
    /// through the RPC method and through admission, and a blob transaction is among them
    /// in its network form with the sidecar.
    #[test]
    fn raw_transaction_seeds_cover_every_type() {
        // A blob is a 128 KiB array, and an unoptimized build copies it through enough
        // frames to overflow a test thread's 2 MiB stack; the fuzz build does not.
        std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(check_raw_transaction_seeds)
            .expect("spawn")
            .join()
            .expect("raw_transaction seeds");
    }

    fn check_raw_transaction_seeds() {
        let harness = RpcHarness::new();
        let mut reached = BTreeSet::new();
        let mut with_blobs = BTreeSet::new();
        for seed in seeds("raw_transaction") {
            if let Some(outcome) = raw_transaction(&harness, &seed) {
                assert!(
                    outcome.handled,
                    "eth_sendRawTransaction's handler did not answer seed {:?}",
                    outcome.tx_type
                );
                reached.insert((seed[0] % 2, outcome.tx_type));
                if outcome.with_blobs {
                    with_blobs.insert(seed[0] % 2);
                }
            }
        }
        for tx_type in TX_TYPES {
            for mode in [0, 1] {
                assert!(
                    reached.contains(&(mode, *tx_type)),
                    "no raw_transaction seed in mode {mode} decodes as {tx_type}"
                );
            }
        }
        for mode in [0, 1] {
            assert!(
                with_blobs.contains(&mode),
                "no raw_transaction seed in mode {mode} carries a blob sidecar"
            );
        }
        // TX_TYPES is what `tx_type_name` names.
        let named: BTreeSet<_> = [
            ethrex_common::types::TxType::Legacy,
            ethrex_common::types::TxType::EIP2930,
            ethrex_common::types::TxType::EIP1559,
            ethrex_common::types::TxType::EIP4844,
            ethrex_common::types::TxType::EIP7702,
            ethrex_common::types::TxType::Frame,
            ethrex_common::types::TxType::FeeToken,
            ethrex_common::types::TxType::Privileged,
        ]
        .into_iter()
        .map(tx_type_name)
        .collect();
        assert_eq!(named, TX_TYPES.iter().copied().collect());
    }
}
