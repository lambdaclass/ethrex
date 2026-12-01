//! The 0x1401 (BPO2) wire format against eth-act's schema crate, the only definition of it
//! (`stateless-validator-common` v0.18.1, in `ere-guests`): on edge
//! and random Electra/Fulu inputs, the schema crate's encoding decodes here to the same values,
//! hashes here to its `hash_tree_root`, and our encoder writes it back byte for byte; on
//! mutations of those bodies both decoders accept and refuse the same bodies.

use crypto::HostCrypto;
use ssz::encode::{Input, Payload, Requests};
use ssz::{PayloadFork, decode_stateless_input_as, new_payload_request_root};
use stateless_validator_common::guest::StatelessInput as SchemaInput;
use stateless_validator_common::guest::input::new_payload_request::{
    ConsolidationRequest, DepositRequest, ExecutionPayloadV3, ExecutionRequestsElectraFulu,
    NewPayloadRequest, NewPayloadRequestElectraFulu, Withdrawal, WithdrawalRequest,
};
use stateless_validator_common::guest::input::{ExecutionWitness, ProtocolFork};
use stateless_validator_common::{HashTreeRoot, ProgressiveList, Sha2Hasher, SszList};

/// splitmix64: the same cases on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        out.iter_mut().for_each(|byte| *byte = self.next() as u8);
        out
    }

    fn vec(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// A u64 that is often 0, 1 or the maximum, otherwise any.
    fn u64(&mut self) -> u64 {
        match self.below(6) {
            0 => 0,
            1 => 1,
            2 => u64::MAX,
            _ => self.next(),
        }
    }

    /// A list length, often one at a progressive level's edge (1, 4, 16, 64 leaves).
    fn count(&mut self, most: usize) -> usize {
        const EDGES: [usize; 9] = [0, 1, 2, 4, 5, 20, 21, 22, 85];
        match self.below(3) {
            0 => EDGES[self.below(EDGES.len())].min(most),
            _ => self.below(most + 1),
        }
    }
}

/// How many items of each list, and how long the variable ones are: exactly that long when
/// `exact`, otherwise at most.
#[derive(Clone, Copy)]
struct Sizes {
    exact: bool,
    extra_data: usize,
    transactions: usize,
    transaction_len: usize,
    withdrawals: usize,
    versioned_hashes: usize,
    requests: [usize; 3],
    state: usize,
    node_len: usize,
    codes: usize,
    code_len: usize,
    headers: usize,
    header_len: usize,
}

impl Sizes {
    const EMPTY: Self = Self {
        exact: false,
        extra_data: 0,
        transactions: 0,
        transaction_len: 0,
        withdrawals: 0,
        versioned_hashes: 0,
        requests: [0; 3],
        state: 0,
        node_len: 0,
        codes: 0,
        code_len: 0,
        headers: 0,
        header_len: 0,
    };

    fn random(rng: &mut Rng) -> Self {
        Self {
            exact: false,
            extra_data: rng.below(33),
            transactions: rng.count(30),
            transaction_len: rng.below(300),
            withdrawals: rng.count(30),
            versioned_hashes: rng.count(30),
            requests: [rng.count(25), rng.count(25), rng.count(25)],
            state: rng.count(30),
            node_len: rng.below(1025),
            codes: rng.count(5),
            code_len: rng.below(3000),
            headers: rng.count(10),
            header_len: rng.below(1025),
        }
    }
}

fn bounded<const N: usize>(items: Vec<Vec<u8>>) -> Vec<SszList<u8, N>> {
    items
        .into_iter()
        .map(|item| SszList::try_from(item).unwrap())
        .collect()
}

/// An Electra/Fulu input with `sizes`, every value drawn from `rng`.
fn schema_input(rng: &mut Rng, sizes: Sizes) -> SchemaInput {
    let mut extra_data = SszList::new();
    for byte in rng.vec(sizes.extra_data) {
        extra_data.push(byte).unwrap();
    }
    let lists = |rng: &mut Rng, count: usize, most: usize| -> Vec<Vec<u8>> {
        (0..count)
            .map(|_| {
                let len = if sizes.exact {
                    most
                } else {
                    rng.below(most + 1)
                };
                rng.vec(len)
            })
            .collect()
    };
    let payload = ExecutionPayloadV3 {
        parent_hash: rng.bytes(),
        fee_recipient: rng.bytes(),
        state_root: rng.bytes(),
        receipts_root: rng.bytes(),
        logs_bloom: rng.bytes(),
        prev_randao: rng.bytes(),
        block_number: rng.u64(),
        gas_limit: rng.u64(),
        gas_used: rng.u64(),
        timestamp: rng.u64(),
        extra_data,
        base_fee_per_gas: rng.bytes(),
        block_hash: rng.bytes(),
        transactions: ProgressiveList::from(
            lists(rng, sizes.transactions, sizes.transaction_len)
                .into_iter()
                .map(ProgressiveList::from)
                .collect::<Vec<ProgressiveList<u8>>>(),
        ),
        withdrawals: (0..sizes.withdrawals)
            .map(|_| Withdrawal {
                index: rng.u64(),
                validator_index: rng.u64(),
                address: rng.bytes(),
                amount: rng.u64(),
            })
            .collect::<Vec<_>>()
            .into(),
        blob_gas_used: rng.u64(),
        excess_blob_gas: rng.u64(),
    };
    let execution_requests = ExecutionRequestsElectraFulu {
        deposits: (0..sizes.requests[0])
            .map(|_| DepositRequest {
                pubkey: rng.bytes(),
                withdrawal_credentials: rng.bytes(),
                amount: rng.u64(),
                signature: rng.bytes(),
                index: rng.u64(),
            })
            .collect::<Vec<_>>()
            .into(),
        withdrawals: (0..sizes.requests[1])
            .map(|_| WithdrawalRequest {
                source_address: rng.bytes(),
                validator_pubkey: rng.bytes(),
                amount: rng.u64(),
            })
            .collect::<Vec<_>>()
            .into(),
        consolidations: (0..sizes.requests[2])
            .map(|_| ConsolidationRequest {
                source_address: rng.bytes(),
                source_pubkey: rng.bytes(),
                target_pubkey: rng.bytes(),
            })
            .collect::<Vec<_>>()
            .into(),
    };
    let request = NewPayloadRequestElectraFulu {
        execution_payload: payload,
        versioned_hashes: (0..sizes.versioned_hashes)
            .map(|_| rng.bytes())
            .collect::<Vec<_>>()
            .into(),
        parent_beacon_block_root: rng.bytes(),
        execution_requests,
    };
    let witness = ExecutionWitness {
        state: ProgressiveList::from(bounded::<1024>(lists(rng, sizes.state, sizes.node_len))),
        codes: ProgressiveList::from(bounded::<65_536>(lists(rng, sizes.codes, sizes.code_len))),
        headers: SszList::try_from(bounded::<1024>(lists(rng, sizes.headers, sizes.header_len)))
            .unwrap(),
    };
    SchemaInput {
        new_payload_request: NewPayloadRequest::ElectraFulu(request),
        witness,
        chain_id: rng.u64(),
    }
}

/// The schema crate's values as ours, field for field.
fn our_values(input: &SchemaInput) -> Input {
    let NewPayloadRequest::ElectraFulu(request) = &input.new_payload_request else {
        panic!("not an Electra/Fulu request");
    };
    let payload = &request.execution_payload;
    let requests = &request.execution_requests;
    let concat = |parts: &[&[u8]]| parts.concat();
    Input {
        fork: PayloadFork::ElectraFulu,
        payload: Payload {
            parent_hash: payload.parent_hash,
            fee_recipient: payload.fee_recipient,
            state_root: payload.state_root,
            receipts_root: payload.receipts_root,
            logs_bloom: payload.logs_bloom,
            prev_randao: payload.prev_randao,
            block_number: payload.block_number,
            gas_limit: payload.gas_limit,
            gas_used: payload.gas_used,
            timestamp: payload.timestamp,
            extra_data: payload.extra_data.to_vec(),
            base_fee_per_gas: payload.base_fee_per_gas,
            block_hash: payload.block_hash,
            transactions: payload.transactions.iter().map(|tx| tx.to_vec()).collect(),
            withdrawals: payload
                .withdrawals
                .iter()
                .map(|w| {
                    concat(&[
                        &w.index.to_le_bytes(),
                        &w.validator_index.to_le_bytes(),
                        &w.address,
                        &w.amount.to_le_bytes(),
                    ])
                    .try_into()
                    .unwrap()
                })
                .collect(),
            blob_gas_used: payload.blob_gas_used,
            excess_blob_gas: payload.excess_blob_gas,
            block_access_list: Vec::new(),
            slot_number: 0,
        },
        versioned_hashes: request.versioned_hashes.to_vec(),
        parent_beacon_block_root: request.parent_beacon_block_root,
        requests: Requests {
            deposits: requests
                .deposits
                .iter()
                .map(|d| {
                    concat(&[
                        &d.pubkey,
                        &d.withdrawal_credentials,
                        &d.amount.to_le_bytes(),
                        &d.signature,
                        &d.index.to_le_bytes(),
                    ])
                    .try_into()
                    .unwrap()
                })
                .collect(),
            withdrawals: requests
                .withdrawals
                .iter()
                .map(|w| {
                    concat(&[
                        &w.source_address,
                        &w.validator_pubkey,
                        &w.amount.to_le_bytes(),
                    ])
                    .try_into()
                    .unwrap()
                })
                .collect(),
            consolidations: requests
                .consolidations
                .iter()
                .map(|c| {
                    concat(&[&c.source_address, &c.source_pubkey, &c.target_pubkey])
                        .try_into()
                        .unwrap()
                })
                .collect(),
            builder_deposits: Vec::new(),
            builder_exits: Vec::new(),
        },
        state: input.witness.state.iter().map(|n| n.to_vec()).collect(),
        codes: input.witness.codes.iter().map(|c| c.to_vec()).collect(),
        headers: input.witness.headers.iter().map(|h| h.to_vec()).collect(),
        chain_id: input.chain_id,
    }
}

/// The schema crate's root of the request.
fn schema_root(input: &SchemaInput) -> [u8; 32] {
    input.new_payload_request.hash_tree_root(&Sha2Hasher)
}

/// Encodes `input` with the schema crate under 0x1401 and checks that we decode it to the same
/// values and root and encode it back to the same bytes. Returns the body.
fn check_agreement(input: &SchemaInput, case: &str) -> Vec<u8> {
    let bytes = input.to_schema_prefixed_ssz(ProtocolFork::BPO2);
    assert_eq!(bytes[..2], [0x14, 0x01], "{case}");
    let body = &bytes[2..];
    let decoded = decode_stateless_input_as(body, PayloadFork::ElectraFulu)
        .unwrap_or_else(|error| panic!("{case}: {error:?}"));
    let values = Input::from_view(&decoded);
    assert_eq!(values, our_values(input), "{case}: decoded values");
    assert_eq!(
        new_payload_request_root(&decoded.new_payload_request, &HostCrypto).0,
        schema_root(input),
        "{case}: root"
    );
    assert_eq!(values.body(), body, "{case}: round trip");
    // Neither decoder takes the body under Amsterdam's shape.
    assert!(
        decode_stateless_input_as(body, PayloadFork::Gloas).is_err(),
        "{case}"
    );
    let amsterdam = [&[0x15, 0x01][..], body].concat();
    assert!(
        SchemaInput::from_schema_prefixed_ssz(&amsterdam).is_err(),
        "{case}"
    );
    body.to_vec()
}

/// Both decoders' verdict on a 0x1401 body, and the values and roots where both accept.
/// Returns whether they accepted it.
fn check_same_verdict(body: &[u8], case: &str) -> bool {
    let ours = decode_stateless_input_as(body, PayloadFork::ElectraFulu);
    let theirs = SchemaInput::from_schema_prefixed_ssz(&[&[0x14, 0x01][..], body].concat());
    match (ours, theirs) {
        (Ok(ours), Ok((fork, theirs))) => {
            assert_eq!(fork, ProtocolFork::BPO2, "{case}");
            assert_eq!(Input::from_view(&ours), our_values(&theirs), "{case}");
            assert_eq!(
                new_payload_request_root(&ours.new_payload_request, &HostCrypto).0,
                schema_root(&theirs),
                "{case}"
            );
            true
        }
        (Err(_), Err(_)) => false,
        (ours, theirs) => panic!(
            "{case}: ours {:?}, the schema crate's {:?}",
            ours.err(),
            theirs.err()
        ),
    }
}

#[test]
fn edge_inputs_agree_with_the_schema_crate() {
    let mut rng = Rng(1);
    let empty = schema_input(&mut rng, Sizes::EMPTY);
    // The request alone is 44 + 528 + 12 bytes: no list has an element.
    assert_eq!(
        check_agreement(&empty, "empty").len(),
        16 + 44 + 528 + 12 + 12
    );
    for (request_type, name) in ["deposits", "withdrawals", "consolidations"]
        .iter()
        .enumerate()
    {
        for count in [1, 2, 21, 22] {
            let mut sizes = Sizes::EMPTY;
            sizes.requests[request_type] = count;
            check_agreement(&schema_input(&mut rng, sizes), &format!("{count} {name}"));
        }
    }
    // Every list at a progressive level's edge, and the bounded byte lists at their limits.
    let mut most = Sizes {
        exact: true,
        extra_data: 32,
        transactions: 22,
        transaction_len: 2_000,
        withdrawals: 85,
        versioned_hashes: 21,
        requests: [5, 21, 86],
        state: 22,
        node_len: 1024,
        codes: 2,
        code_len: 65_536,
        headers: 256,
        header_len: 1024,
    };
    let full = schema_input(&mut rng, most);
    check_agreement(&full, "most");
    // One transaction past a progressive level of chunks (85 chunks of 32 bytes).
    most.transactions = 1;
    most.transaction_len = 85 * 32 + 1;
    check_agreement(&schema_input(&mut rng, most), "long transaction");
}

#[test]
fn bounded_lists_at_their_limits_decode_and_past_them_do_not() {
    let mut rng = Rng(2);
    let sizes = Sizes {
        exact: true,
        extra_data: 32,
        headers: 256,
        header_len: 0,
        ..Sizes::EMPTY
    };
    let input = schema_input(&mut rng, sizes);
    let body = check_agreement(&input, "limits");
    let mut values =
        Input::from_view(&decode_stateless_input_as(&body, PayloadFork::ElectraFulu).unwrap());
    values.payload.extra_data.push(0);
    check_same_verdict(&values.body(), "extra data of 33 bytes");
    assert!(decode_stateless_input_as(&values.body(), PayloadFork::ElectraFulu).is_err());
    values.payload.extra_data.pop();
    values.headers.push(Vec::new());
    check_same_verdict(&values.body(), "257 headers");
    assert!(decode_stateless_input_as(&values.body(), PayloadFork::ElectraFulu).is_err());
    values.headers.pop();
    values.headers[0] = vec![1; 1025];
    check_same_verdict(&values.body(), "a header of 1025 bytes");
    values.headers[0] = vec![1; 1024];
    check_same_verdict(&values.body(), "a header of 1024 bytes");
    assert!(decode_stateless_input_as(&values.body(), PayloadFork::ElectraFulu).is_ok());
}

#[test]
fn random_inputs_agree_with_the_schema_crate() {
    let mut rng = Rng(3);
    for case in 0..200 {
        let sizes = Sizes::random(&mut rng);
        check_agreement(&schema_input(&mut rng, sizes), &format!("random {case}"));
    }
}

#[test]
fn mutated_bodies_get_the_same_verdict_from_both_decoders() {
    let mut rng = Rng(4);
    let (mut accepted, mut refused) = (0, 0);
    let mut count = |accepts: bool| {
        if accepts {
            accepted += 1;
        } else {
            refused += 1;
        }
    };
    for case in 0..40 {
        let mut sizes = Sizes::random(&mut rng);
        sizes.code_len = sizes.code_len.min(200);
        let body = check_agreement(&schema_input(&mut rng, sizes), &format!("base {case}"));
        // Truncations at about 400 points of the body, and a few appended bytes, which the
        // last header absorbs when there is one.
        for length in (0..body.len()).step_by(1 + body.len() / 400) {
            count(check_same_verdict(
                &body[..length],
                &format!("{case} cut at {length}"),
            ));
        }
        for extra in 1..4 {
            let longer = [&body[..], &vec![0xab; extra]].concat();
            count(check_same_verdict(&longer, &format!("{case} plus {extra}")));
        }
        // Byte changes, most of them in the fixed parts where the offsets are.
        for flip in 0..60 {
            let mut mutated = body.clone();
            let at = if flip % 2 == 0 {
                rng.below(mutated.len().min(700))
            } else {
                rng.below(mutated.len())
            };
            mutated[at] ^= 1 << rng.below(8);
            count(check_same_verdict(
                &mutated,
                &format!("{case} flip at {at}"),
            ));
        }
    }
    // Both verdicts occur often, so neither side of the agreement is vacuous.
    assert!(accepted > 500 && refused > 500, "{accepted} {refused}");
}
