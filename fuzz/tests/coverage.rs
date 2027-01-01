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

fn named_seeds(target: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("seeds")
        .join(target);
    let mut seeds = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display())) {
        let path = entry.expect("seed dir entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("seed file name")
            .to_string();
        let bytes = fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        assert!(!bytes.is_empty(), "empty seed {}", path.display());
        seeds.push((name, bytes));
    }
    assert!(!seeds.is_empty(), "no seeds in {}", dir.display());
    seeds.sort();
    seeds
}

fn seeds(target: &str) -> Vec<Vec<u8>> {
    named_seeds(target)
        .into_iter()
        .map(|(_, bytes)| bytes)
        .collect()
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

/// The `rlp_roundtrip` target SHALL take block access lists out of order, which the fuzzer finds
/// within seconds: they decode, the encoder sorts them, and their ordering check refuses them.
#[test]
fn block_access_lists_out_of_order_pass_the_round_trip_target() {
    use ethereum_types::{Address, U256};
    use ethrex_common::types::block_access_list::{AccountChanges, BlockAccessList};
    use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

    let account = |byte| AccountChanges::new(Address::repeat_byte(byte));
    let selector = ethrex_fuzz::rlp_selector("BlockAccessList").expect("a type of the target");
    let check = |bytes: &[u8], in_order: bool, reordered: bool| {
        let decoded = BlockAccessList::decode(bytes).expect("any order decodes");
        assert_eq!(decoded.validate_ordering().is_ok(), in_order);
        assert_eq!(decoded.encode_to_vec() != bytes, reordered);
        roundtrip_selected(selector, bytes);
    };
    // A plain list keeps the order. Equal accounts are refused, but sorting leaves them alone.
    for (accounts, in_order, reordered) in [
        ([1, 2], true, false),
        ([2, 1], false, true),
        ([1, 1], false, false),
    ] {
        let list = accounts.map(account).to_vec();
        check(&list.encode_to_vec(), in_order, reordered);
    }
    // The same inside an account. The encoder sorts there too, so the reads are swapped after.
    let reads = account(1).with_storage_reads(vec![U256::from(5), U256::from(9)]);
    let mut bytes = vec![reads].encode_to_vec();
    check(&bytes, true, false);
    let five = bytes
        .windows(3)
        .position(|window| window == [0xc2, 5, 9])
        .expect("the list of the two reads");
    bytes.swap(five + 1, five + 2);
    check(&bytes, false, true);
}

mod discovery {
    use super::{named_seeds, seeds};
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
                // A sealed seed must be received as the packet kind it was sealed as: an
                // ordinary packet as one, and a handshake as one. A raw datagram may be
                // either.
                Some((
                    mode @ (Discv5Mode::Ordinary | Discv5Mode::Raw),
                    Ok(Discv5Received::Ordinary(m)),
                ))
                | Some((
                    mode @ (Discv5Mode::HandshakeKnown
                    | Discv5Mode::HandshakeWithRecord
                    | Discv5Mode::Raw),
                    Ok(Discv5Received::Handshake(m)),
                )) => {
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

    /// Each ENR seed reaches what it is for, checked one by one: the node's own record
    /// verifies as is and re-signed, every mainnet bootnode record verifies, and every
    /// bootnode `enr:` URL and an `enode://` URL parse.
    #[test]
    fn enr_seeds_verify() {
        let harness = RpcHarness::new();
        let filter = EthForkIdFilter::new(harness.context().storage.clone());
        let seeds: std::collections::BTreeMap<String, Vec<u8>> =
            named_seeds("enr").into_iter().collect();
        let check = |name: &str, mode: u8, expected: EnrOutcome| {
            let seed = seeds
                .get(name)
                .unwrap_or_else(|| panic!("no enr seed {name}; regenerate the seeds"));
            assert_eq!(seed[0] % 3, mode, "enr seed {name} is not in mode {mode}");
            assert_eq!(
                enr(&filter, seed),
                Some(expected),
                "enr seed {name} does not reach {expected:?}"
            );
            seed
        };
        check("own", 0, EnrOutcome::Verified);
        // Its signature is corrupted: it verifies only because the target re-signs it.
        let resigned = check("own-resigned", 1, EnrOutcome::Verified);
        let mut as_is = resigned.clone();
        as_is[0] = 0;
        assert_eq!(
            enr(&filter, &as_is),
            Some(EnrOutcome::Unverified),
            "own-resigned verifies without re-signing"
        );
        let enode = check("url-enode", 2, EnrOutcome::Url);
        assert!(enode[1..].starts_with(b"enode://"));
        let bootnodes: Vec<String> = serde_json::from_str(include_str!(
            "../../cmd/ethrex/networks/mainnet/bootnodes.json"
        ))
        .expect("mainnet bootnodes.json");
        assert!(!bootnodes.is_empty(), "no mainnet bootnodes");
        for (i, url) in bootnodes.iter().enumerate() {
            let text = check(&format!("url-mainnet-{i}"), 2, EnrOutcome::Url);
            assert_eq!(&text[1..], url.as_bytes(), "url-mainnet-{i} is stale");
            if let Some(encoded) = url.strip_prefix("enr:") {
                let record = check(&format!("mainnet-{i}"), 0, EnrOutcome::Verified);
                assert_eq!(
                    record[1..],
                    ethrex_common::base64::decode(encoded.as_bytes()),
                    "mainnet-{i} is not bootnode {i}'s record"
                );
            }
        }
    }
}

mod rpc {
    use super::{named_seeds, seeds};
    use std::collections::BTreeSet;

    use ethrex_common::types::ForkId;
    use ethrex_fuzz::rpc::{
        READ_ONLY_METHODS, RPC_METHODS, RPC_NOT_DISPATCHED, RpcHarness, RpcPort, TX_TYPES,
        raw_transaction, reached_a_handler, request_body, rpc_request, tx_type_name,
    };
    use ethrex_rpc::utils::RpcNamespace;

    /// Methods without a seed, each with the reason: the ones the target does not dispatch.
    const RPC_SEED_EXEMPT: &[(&str, &str)] = RPC_NOT_DISPATCHED;

    /// Every namespace, through a `match` with no wildcard arm: a new one does not compile
    /// until it is listed, and then fails the test below until the method table read from
    /// the router has methods in it.
    fn namespace_listed(namespace: RpcNamespace) -> bool {
        match namespace {
            RpcNamespace::Engine
            | RpcNamespace::Eth
            | RpcNamespace::Admin
            | RpcNamespace::Debug
            | RpcNamespace::Web3
            | RpcNamespace::Net
            | RpcNamespace::Mempool
            | RpcNamespace::Testing
            | RpcNamespace::Quote => true,
        }
    }
    const NAMESPACES: &[RpcNamespace] = &[
        RpcNamespace::Engine,
        RpcNamespace::Eth,
        RpcNamespace::Admin,
        RpcNamespace::Debug,
        RpcNamespace::Web3,
        RpcNamespace::Net,
        RpcNamespace::Mempool,
        RpcNamespace::Testing,
        RpcNamespace::Quote,
    ];

    /// The method table read from the router has methods in every namespace, so a router
    /// that `fuzz/build.rs` stops reading cannot drop a namespace from the coverage.
    #[test]
    fn rpc_method_table_covers_every_namespace() {
        for namespace in NAMESPACES {
            assert!(namespace_listed(*namespace));
            let prefix = format!("{}_", namespace.as_prefix());
            assert!(
                RPC_METHODS.iter().any(|method| method.starts_with(&prefix)),
                "no {prefix}* method in the table read from the router"
            );
        }
        for method in RPC_METHODS {
            let prefix = method.split('_').next().unwrap_or_default();
            assert!(
                RpcNamespace::from_prefix(prefix).is_some(),
                "{method} is in no namespace"
            );
        }
    }

    /// The method table read from the router is the router's: every name in it is
    /// dispatched (not "method not found") on a port that serves its namespace, and a
    /// name not in it is not.
    #[test]
    fn rpc_method_table_is_the_routers() {
        let harness = RpcHarness::new();
        let answer = |method: &str| {
            let http = harness.http(request_body(method, "[]"));
            let (auth, _) = harness.authrpc(request_body(method, "[]"), false);
            harness.mark_dirty();
            // With the body-budget permit, as on the live port: the raw-JSON
            // `engine_newPayload` path.
            let (auth_raw, took_permit) = harness.authrpc(request_body(method, "[]"), true);
            assert_eq!(
                took_permit,
                matches!(
                    method,
                    "engine_newPayloadV3" | "engine_newPayloadV4" | "engine_newPayloadV5"
                ),
                "{method} took the raw-JSON newPayload path: {took_permit}"
            );
            // A call may change the state (`[]` params are mostly rejected, but not
            // always): start the next one afresh.
            harness.mark_dirty();
            [http, auth, auth_raw]
        };
        let not_found = |response: &serde_json::Value| {
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Method not found"))
        };
        for method in RPC_METHODS {
            let responses = answer(method);
            assert!(
                !responses.iter().all(not_found),
                "the router does not serve {method}"
            );
            // Served on one of the two ports: a handler answered, not the router's own
            // rejection (method not found, parse error, invalid request).
            assert!(
                responses
                    .iter()
                    .any(|response| response["id"] == 1 && reached_a_handler(response)),
                "no handler answers {method}"
            );
        }
        assert!(answer("eth_notAMethod").iter().all(not_found));
    }

    /// The `eth_config` seed is answered with the fork hash of the configuration in force: the
    /// chain's fork schedule at the head's time, every fork by block number folded in, as
    /// go-ethereum answers it. A node announces that same hash to its peers in a `Status` once
    /// its head has passed those forks, as the harness chain's has. The system contracts are
    /// there from Cancun on, since EIP-7910 leaves them out of a configuration before it.
    #[test]
    fn eth_config_seed_reports_the_announced_fork_id() {
        let harness = RpcHarness::new();
        let context = harness.context();
        let config = context.storage.get_chain_config();
        let genesis = context
            .storage
            .get_block_header(0)
            .ok()
            .flatten()
            .expect("genesis header");
        let head = context.storage.get_latest_block_header();
        let (block_number_forks, _) = config.gather_forks(genesis.clone());
        assert!(
            block_number_forks.iter().all(|&fork| fork <= head.number),
            "the harness head is behind a fork by block number, so its `Status` lacks it"
        );
        let announced = ForkId::new(config, genesis.clone(), head.timestamp, head.number);
        let in_force = ForkId::new(config, genesis, head.timestamp, u64::MAX);
        assert_eq!(announced, in_force);
        let mut answered = 0;
        for seed in seeds("rpc_request") {
            let Some(outcome) = rpc_request(&harness, &seed) else {
                continue;
            };
            if outcome.method != "eth_config" {
                harness.fresh();
                continue;
            }
            let current = &outcome.response["result"]["current"];
            assert_eq!(
                current["forkId"],
                serde_json::json!(in_force.fork_hash),
                "{}",
                outcome.response
            );
            assert_eq!(
                current.get("systemContracts").is_some(),
                config.is_cancun_activated(head.timestamp),
                "{}",
                outcome.response
            );
            answered += 1;
        }
        assert!(answered > 0, "no rpc_request seed calls eth_config");
    }

    /// Every method of the router is reached by an `rpc_request` seed (a handler answered
    /// it), or is exempt with a reason, and is in the target's dictionary.
    #[test]
    fn rpc_seeds_reach_every_method() {
        let harness = RpcHarness::new();
        let outcomes: Vec<_> = seeds("rpc_request")
            .iter()
            .filter_map(|seed| rpc_request(&harness, seed))
            .collect();
        let reached: BTreeSet<&str> = outcomes
            .iter()
            .map(|outcome| outcome.method.as_str())
            .filter(|method| !method.is_empty())
            .collect();
        // On the live Auth-RPC port these take the raw-JSON path: a seed must reach each
        // through it, the path taking the request's body-budget permit.
        for method in [
            "engine_newPayloadV3",
            "engine_newPayloadV4",
            "engine_newPayloadV5",
        ] {
            assert!(
                outcomes
                    .iter()
                    .any(|outcome| outcome.port == RpcPort::AuthRpc
                        && outcome.raw_json
                        && outcome.method == method),
                "no rpc_request seed reaches {method} through the raw-JSON Auth-RPC path"
            );
        }
        // And the raw path gets as far as executing the block: the harness chain is
        // Osaka, so its `next_block` is a valid V4 payload. (V3 and V5 payloads stop at
        // the fork check on this chain.)
        assert!(
            outcomes.iter().any(|outcome| outcome.raw_json
                && outcome.method == "engine_newPayloadV4"
                && outcome.response["result"]["status"] == "VALID"),
            "no rpc_request seed gets a VALID engine_newPayloadV4 through the raw-JSON path"
        );
        assert!(
            !outcomes
                .iter()
                .any(|outcome| outcome.raw_json && outcome.port != RpcPort::AuthRpc),
            "a request without a body-budget permit took the raw-JSON path"
        );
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
        // Every port has a seed that a handler answered.
        for port in [RpcPort::Http, RpcPort::AuthRpc, RpcPort::AuthRpcGeneric] {
            assert!(
                outcomes
                    .iter()
                    .any(|outcome| outcome.port == port && !outcome.method.is_empty()),
                "no seed a handler answers on {port:?}"
            );
        }
        for method in READ_ONLY_METHODS {
            assert!(
                RPC_METHODS.contains(method),
                "READ_ONLY_METHODS names {method}, which the router does not serve"
            );
        }
    }

    /// The methods the harness reuses its state for leave it as they found it: each of
    /// their seeds runs on the initial state, which must be unchanged afterwards.
    #[test]
    fn read_only_methods_leave_the_state_unchanged() {
        let harness = RpcHarness::new();
        let initial = harness.fingerprint();
        let mut checked = BTreeSet::new();
        for (name, seed) in named_seeds("rpc_request") {
            let Some(outcome) = rpc_request(&harness, &seed) else {
                continue;
            };
            if !READ_ONLY_METHODS.contains(&outcome.method.as_str()) {
                harness.fresh();
                continue;
            }
            assert_eq!(
                harness.fingerprint(),
                initial,
                "seed {name} ({}) changed the harness state",
                outcome.method
            );
            checked.insert(outcome.method);
        }
        for method in READ_ONLY_METHODS {
            assert!(
                checked.contains(*method),
                "no seed checks that {method} leaves the state unchanged"
            );
        }
        // And the methods that write do change it, so the fingerprint would see a write.
        let changed = |body: String| {
            harness.fresh();
            let _ = harness.http(body);
            harness.fingerprint() != initial
        };
        assert!(changed(request_body("eth_newBlockFilter", "[]")));
        assert!(changed(request_body("debug_setHead", r#"["0x1"]"#)));
        harness.fresh();
        assert_eq!(
            harness.fingerprint(),
            initial,
            "a fresh state is the initial one"
        );
    }

    /// Every transaction type has `raw_transaction` seeds that the RPC decoder accepts,
    /// both through the RPC method and through direct admission, and a blob transaction is
    /// among them in its network form with the sidecar. Each seed's admission outcome is
    /// the expected one: accepted, or rejected for the named reason.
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

    /// The `raw_transaction` seeds that admission rejects on the harness chain, by name,
    /// each with part of the reason. All by design: a blob transaction without its sidecar,
    /// the L2-only types on an L1 node (the RPC already fails to recover a fee-token
    /// sender), and frame transactions before Hegota. Every other seed must be accepted.
    const REJECTED_SEEDS: &[(&str, &str)] = &[
        ("eip4844-bare-mode0", "Blob bundle is empty"),
        ("eip4844-bare-mode1", "Blob bundle is empty"),
        ("fee-token-mode0", "Transaction sender is invalid"),
        (
            "fee-token-mode1",
            "L2-only transaction type is not valid on an L1 node",
        ),
        ("frame-mode0", "not supported before the Hegota fork"),
        ("frame-mode1", "not supported before the Hegota fork"),
        ("privileged-mode0", "Invalid transaction type"),
        (
            "privileged-mode1",
            "L2-only transaction type is not valid on an L1 node",
        ),
    ];

    fn check_raw_transaction_seeds() {
        let harness = RpcHarness::new();
        let mut reached = BTreeSet::new();
        let mut with_blobs = BTreeSet::new();
        let mut wrong = Vec::new();
        for (name, seed) in named_seeds("raw_transaction") {
            let Some(outcome) = raw_transaction(&harness, &seed) else {
                wrong.push(format!("{name}: does not decode"));
                continue;
            };
            let mode = seed[0] % 2;
            let expected = REJECTED_SEEDS.iter().find(|(seed, _)| *seed == name);
            let as_expected = match (expected, &outcome.admission) {
                (Some((_, reason)), Err(err)) => err.contains(reason),
                (None, Ok(())) => true,
                _ => false,
            };
            if !as_expected {
                wrong.push(format!(
                    "{name} ({}): expected {:?}, got {:?}",
                    outcome.tx_type,
                    expected.map(|(_, reason)| reason),
                    outcome.admission
                ));
            }
            reached.insert((mode, outcome.tx_type));
            if outcome.with_blobs {
                with_blobs.insert(mode);
            }
        }
        for (seed, _) in REJECTED_SEEDS {
            assert!(
                named_seeds("raw_transaction")
                    .iter()
                    .any(|(name, _)| name == seed),
                "REJECTED_SEEDS names {seed}, which is not a seed"
            );
        }
        assert!(
            wrong.is_empty(),
            "raw_transaction seeds with an unexpected admission outcome:\n{}",
            wrong.join("\n")
        );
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

/// The bytecode seeds pass the target's checks and reach what it is for: jump destinations,
/// ones hidden in a `PUSH` immediate, and a recycled buffer with a bit to clear.
#[test]
fn bytecode_seeds_reach_every_case() {
    use ethrex_fuzz::bytecode::{BytecodeOutcome, bytecode};
    let mut reached = BytecodeOutcome::default();
    for (name, seed) in named_seeds("bytecode") {
        let outcome = bytecode(&seed).unwrap_or_else(|| panic!("bytecode seed {name} is empty"));
        reached.jumpdest |= outcome.jumpdest;
        reached.hidden_jumpdest |= outcome.hidden_jumpdest;
        reached.stale_bit |= outcome.stale_bit;
    }
    assert_eq!(
        reached,
        BytecodeOutcome {
            jumpdest: true,
            hidden_jumpdest: true,
            stale_bit: true
        }
    );
}
