//! EIP-8141 SHAKE256/320 SSZ tree hashes of frame transactions and their receipts,
//! and the values the transaction and receipt tries hold for them (invariants
//! `SSZ-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    errors::InvalidBlockError,
    types::{
        APPROVE_EXECUTION, BlockBody, BlockHeader, EIP1559Transaction, Frame, FrameHashError,
        FrameReceipt, FrameTransaction, InvalidBlockBodyError, Log, Receipt, ReceiptsTrieBuilder,
        Transaction, TxType, bloom_from_logs, compute_receipts_root,
        compute_receipts_root_and_logs_bloom, compute_transactions_root,
        frame_ssz::{
            frame_tx_payload_root, frame_tx_proof_roots, frame_tx_proofs_root, frame_tx_root,
            hash_nodes, progressive_byte_list_root, progressive_list_root,
        },
        validate_block_body,
    },
    utils::keccak,
    validation::validate_receipts_root_and_logs_bloom,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, structs::Encoder};
use ethrex_soundness_hegota::*;
use ethrex_trie::Trie;

/// The EIP-8141 and EIP-8250 transaction hash vectors, each with the roots of its
/// proofs, of its `proofs` list and of its transaction.
const VECTORS: [&str; 2] = [
    include_str!("../../../crates/common/types/testdata/eip8141_transaction_hash_vectors.json"),
    include_str!("../../../crates/common/types/testdata/eip8250_transaction_hash_vectors.json"),
];

/// The EIP-8141 receipt vector (`assets/eip-8141/receipt-vectors.json`).
const RECEIPT_VECTORS: &str =
    include_str!("../../../crates/common/types/testdata/eip8141_receipt_vectors.json");

fn hex(value: &serde_json::Value) -> Vec<u8> {
    let text = value.as_str().expect("a hex string");
    (2..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2).expect("two digits"), 16).expect("hex"))
        .collect()
}

fn hex_u64(value: &serde_json::Value) -> u64 {
    let text = value.as_str().expect("a hex string");
    u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("a hex quantity")
}

/// Every transaction hash vector that gives the transaction's roots, with the
/// transaction it decodes to.
fn vectors() -> Vec<(serde_json::Value, FrameTransaction)> {
    let vectors: Vec<serde_json::Value> = VECTORS
        .iter()
        .flat_map(|text| serde_json::from_str::<Vec<serde_json::Value>>(text).expect("vectors"))
        .collect();
    assert_eq!(vectors.len(), 18, "the 11 EIP-8141 and 7 EIP-8250 vectors");
    vectors
        .into_iter()
        .map(|vector| {
            let raw = hex(&vector["rawTransaction"]);
            let Ok(Transaction::FrameTransaction(tx)) = Transaction::decode_canonical(&raw) else {
                panic!("{}: not a frame transaction", vector["name"]);
            };
            (vector, tx)
        })
        .collect()
}

/// `ordinary` EIP-1559 transactions interleaved with the vectors' frame
/// transactions, `count` in all.
fn mixed_transactions(count: usize) -> Vec<Transaction> {
    let frames: Vec<Transaction> = vectors()
        .into_iter()
        .map(|(_, tx)| Transaction::FrameTransaction(tx))
        .collect();
    (0..count)
        .map(|i| {
            if i % 2 == 0 {
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: CHAIN_ID,
                    nonce: i as u64,
                    gas_limit: 21_000,
                    to: ethrex_common::types::TxKind::Call(Address::repeat_byte(0x44)),
                    ..Default::default()
                })
            } else {
                frames[i % frames.len()].clone()
            }
        })
        .collect()
}

/// The root of the reference Merkle Patricia trie of `rlp(index) -> value`.
fn reference_root(values: impl Iterator<Item = Vec<u8>>) -> H256 {
    Trie::compute_hash_from_unsorted_iter(
        values
            .enumerate()
            .map(|(index, value)| (index.encode_to_vec(), value)),
        &NativeCrypto,
    )
}

#[test]
fn the_transaction_root_is_the_fixed_container_of_the_payload_and_the_proofs() {
    for (vector, tx) in vectors() {
        let name = vector["name"].as_str().expect("a name");
        let proofs: Vec<&[u8]> = tx
            .frames
            .iter()
            .filter(|frame| frame.is_proof())
            .map(|frame| frame.proof_parts().expect("a claim").proof)
            .collect();
        let proof_roots: Vec<_> = proofs
            .iter()
            .map(|proof| progressive_byte_list_root(proof))
            .collect();
        let expected: Vec<Vec<u8>> = vector["proofRoots"]
            .as_array()
            .expect("the proof roots")
            .iter()
            .map(hex)
            .collect();
        assert_eq!(
            proof_roots
                .iter()
                .map(|root| root.to_vec())
                .collect::<Vec<_>>(),
            expected,
            "SSZ-001 {name}: each proof is a ProgressiveByteList"
        );
        assert_eq!(
            frame_tx_proof_roots(&tx),
            Ok(proof_roots.clone()),
            "SSZ-001 {name}: the proof roots, in frame order"
        );
        let proofs_root = progressive_list_root(&proof_roots);
        assert_eq!(
            proofs_root.to_vec(),
            hex(&vector["proofsRoot"]),
            "SSZ-001 {name}: proofs is a ProgressiveList"
        );
        assert_eq!(frame_tx_proofs_root(&tx), Ok(proofs_root));
        // `Transaction` is a fixed container of two fields: one hash of its two
        // field roots.
        let payload_root = frame_tx_payload_root(&tx).expect("a payload root");
        let root = hash_nodes(&payload_root, &proofs_root);
        assert_eq!(
            root.to_vec(),
            hex(&vector["txRoot"]),
            "SSZ-001 {name}: the transaction root is not hash_nodes(payload root, proofs root)"
        );
        assert_eq!(
            frame_tx_root(&tx),
            Ok(root),
            "SSZ-001 {name}: the transaction root"
        );
        assert_eq!(tx.tx_ssz_root(), Ok(root), "SSZ-001 {name}");
    }
}

#[test]
fn the_payload_hash_is_the_first_32_bytes_of_the_transaction_root() {
    for (vector, tx) in vectors() {
        let name = vector["name"].as_str().expect("a name");
        let raw = hex(&vector["rawTransaction"]);
        let root = hex(&vector["txRoot"]);
        let payload_hash = hex(&vector["payloadHash"]);
        assert_eq!(&root[..32], payload_hash.as_slice(), "{name}: the vector");
        assert_eq!(
            tx.try_payload_hash().map(|hash| hash.as_bytes().to_vec()),
            Ok(payload_hash.clone()),
            "SSZ-002 {name}: the payload hash is not the transaction root's first 32 bytes"
        );
        let as_tx = Transaction::FrameTransaction(tx);
        assert_eq!(
            as_tx.payload_hash(&NativeCrypto).as_bytes(),
            payload_hash.as_slice(),
            "SSZ-002 {name}: the hash peers track the transaction by"
        );
        assert_ne!(
            as_tx.payload_hash(&NativeCrypto),
            keccak(&raw),
            "SSZ-002 {name}: the payload hash is the hash of the typed encoding"
        );
    }
    // A proof of the same length keeps the transaction hash and changes the payload
    // hash with the transaction root.
    let (_, signer) = secp_key(0x42);
    let tx = frame_tx(signer, vec![secp_proof(signer), verify(signer, 3)]);
    let mut replaced = tx.clone();
    replaced
        .replace_proof(0, &[0xEEu8; 65])
        .expect("a proof frame");
    assert_eq!(tx.compute_tx_hash(), replaced.compute_tx_hash());
    for (tx, what) in [(&tx, "the transaction"), (&replaced, "its replacement")] {
        let root = tx.tx_ssz_root().expect("a root");
        assert_eq!(
            tx.try_payload_hash().map(|hash| hash.0.to_vec()),
            Ok(root[..32].to_vec()),
            "SSZ-002 {what}: the payload hash is not its root's first 32 bytes"
        );
    }
    assert_ne!(tx.try_payload_hash(), replaced.try_payload_hash());
}

#[test]
fn the_transaction_trie_holds_a_frame_transaction_by_its_ssz_root() {
    for count in [2usize, 17, 40] {
        let txs = mixed_transactions(count);
        let values: Vec<Vec<u8>> = txs
            .iter()
            .map(|tx| match tx {
                Transaction::FrameTransaction(frame_tx) => {
                    [&[0x06u8][..], &frame_tx.tx_ssz_root().expect("a root")].concat()
                }
                _ => tx.encode_canonical_to_vec(),
            })
            .collect();
        for (tx, value) in txs.iter().zip(&values) {
            if let Transaction::FrameTransaction(_) = tx {
                assert_eq!(value.len(), 41, "SSZ-003 a 41-byte trie value");
            }
            let mut written = Vec::new();
            tx.encode_trie_value_into(&mut written)
                .expect("a trie value");
            assert_eq!(
                &written,
                value,
                "SSZ-003 {:?}: the trie value",
                tx.tx_type()
            );
        }
        let expected = reference_root(values.into_iter());
        assert_eq!(
            compute_transactions_root(&txs, &NativeCrypto),
            Ok(expected),
            "SSZ-003 {count} transactions: the transactions root"
        );
        // The payload leaf hasher, which a block payload's transactions take, agrees.
        let raws: Vec<Vec<u8>> = txs.iter().map(|tx| tx.encode_canonical_to_vec()).collect();
        let raw_slices: Vec<&[u8]> = raws.iter().map(Vec::as_slice).collect();
        let indices: Vec<usize> = (0..count).collect();
        let trie = ethrex_trie::OrderedTrie::new(count);
        let mut out = Vec::new();
        let mut leaves = vec![ethrex_trie::NodeHash::default(); count];
        Transaction::decode_canonical_chunk_with_ordered_leaves(
            &indices,
            &raw_slices,
            &trie,
            &NativeCrypto,
            &mut Vec::new(),
            &mut out,
            &mut leaves,
        );
        assert!(out.iter().all(Result::is_ok), "{count} transactions decode");
        assert_eq!(
            trie.root(&leaves, &NativeCrypto),
            expected,
            "SSZ-003 {count} transactions: the payload's transactions root"
        );

        // A header holding that root validates the body, and one holding the root of
        // the typed encodings does not: the wire encoding is not the trie value.
        let body = BlockBody {
            transactions: txs.clone(),
            ommers: Vec::new(),
            withdrawals: None,
        };
        let header = BlockHeader {
            transactions_root: expected,
            ..Default::default()
        };
        assert!(
            validate_block_body(&header, &body, &NativeCrypto).is_ok(),
            "SSZ-003 {count} transactions: the body does not validate"
        );
        let typed_root = reference_root(txs.iter().map(Transaction::encode_canonical_to_vec));
        assert_ne!(typed_root, expected);
        let typed_header = BlockHeader {
            transactions_root: typed_root,
            ..Default::default()
        };
        assert!(
            matches!(
                validate_block_body(&typed_header, &body, &NativeCrypto),
                Err(InvalidBlockBodyError::TransactionsRootNotMatch)
            ),
            "SSZ-003 {count} transactions: the root of the typed encodings validated"
        );
    }
    // A body holding a frame transaction without tree hashes has no transactions
    // root, so it matches no header.
    let (_, signer) = secp_key(0x42);
    let mut unhashable = frame_tx(signer, vec![secp_proof(signer), verify(signer, 3)]);
    unhashable.max_fee = U256::from(u128::MAX) + 1;
    let body = BlockBody {
        transactions: vec![Transaction::FrameTransaction(unhashable)],
        ommers: Vec::new(),
        withdrawals: None,
    };
    assert!(matches!(
        validate_block_body(&BlockHeader::default(), &body, &NativeCrypto),
        Err(InvalidBlockBodyError::TransactionWithoutTrieValue(
            FrameHashError::MaxFeeTooLarge
        ))
    ));
}

/// The receipt of the receipt vector, as execution leaves it: the frame receipts
/// and the concatenation of their logs.
fn vector_receipt(vector: &serde_json::Value) -> Receipt {
    let frame_receipts: Vec<FrameReceipt> = vector["frameReceipts"]
        .as_array()
        .expect("the frame receipts")
        .iter()
        .map(|frame| FrameReceipt {
            status: u8::try_from(hex_u64(&frame["status"])).expect("a status"),
            gas_used: hex_u64(&frame["gasUsed"]["execution"]),
            state_gas_used: hex_u64(&frame["gasUsed"]["state"]),
            logs: frame["logs"]
                .as_array()
                .expect("the logs")
                .iter()
                .map(|log| Log {
                    address: Address::from_slice(&hex(&log["address"])),
                    topics: log["topics"]
                        .as_array()
                        .expect("the topics")
                        .iter()
                        .map(|topic| H256::from_slice(&hex(topic)))
                        .collect(),
                    data: Bytes::from(hex(&log["data"])),
                })
                .collect(),
        })
        .collect();
    let logs = frame_receipts
        .iter()
        .flat_map(|frame| frame.logs.clone())
        .collect();
    let mut receipt = Receipt::new(
        TxType::Frame,
        true,
        hex_u64(&vector["cumulativeGasUsed"]),
        logs,
    );
    receipt.payer = Some(Address::from_slice(&hex(&vector["payer"])));
    receipt.frame_receipts = Some(frame_receipts);
    receipt
}

#[test]
fn the_receipt_trie_holds_a_frame_receipt_by_its_ssz_root() {
    let vectors: Vec<serde_json::Value> = serde_json::from_str(RECEIPT_VECTORS).expect("vectors");
    let vector = vectors.first().expect("the receipt vector");
    let frame_receipt = vector_receipt(vector);
    let root = frame_receipt.frame_receipt_root().expect("a receipt root");
    assert_eq!(
        root.to_vec(),
        hex(&vector["receiptRoot"]),
        "SSZ-004 the receipt vector's root"
    );

    let ordinary = |i: u64| {
        let log = Log {
            address: Address::repeat_byte(0x40),
            topics: vec![H256::from_low_u64_be(i)],
            data: Bytes::from(vec![0x11; 8]),
        };
        Receipt::new(TxType::EIP1559, true, (i + 1) * 21_000, vec![log])
    };
    for count in [2usize, 17] {
        let receipts: Vec<Receipt> = (0..count as u64)
            .map(|i| {
                if i % 2 == 1 {
                    let mut receipt = frame_receipt.clone();
                    receipt.cumulative_gas_used = (i + 1) * 21_000;
                    receipt
                } else {
                    ordinary(i)
                }
            })
            .collect();
        let mut logs_bloom = ethrex_common::Bloom::zero();
        let values: Vec<Vec<u8>> = receipts
            .iter()
            .map(|receipt| {
                logs_bloom |= bloom_from_logs(&receipt.logs, &NativeCrypto);
                if receipt.tx_type == TxType::Frame {
                    [
                        &[0x06u8][..],
                        &receipt.frame_receipt_root().expect("a root"),
                    ]
                    .concat()
                } else {
                    receipt.encode_inner_with_bloom(&NativeCrypto)
                }
            })
            .collect();
        for (receipt, value) in receipts.iter().zip(&values) {
            let mut written = Vec::new();
            receipt
                .encode_trie_value_into(bloom_from_logs(&receipt.logs, &NativeCrypto), &mut written)
                .expect("a trie value");
            assert_eq!(
                &written, value,
                "SSZ-004 {:?}: the receipt trie value",
                receipt.tx_type
            );
        }
        let expected = reference_root(values.into_iter());
        assert_eq!(
            compute_receipts_root(&receipts, &NativeCrypto),
            Ok(expected),
            "SSZ-004 {count} receipts: the receipts root"
        );
        assert_eq!(
            compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto),
            Ok((expected, logs_bloom)),
            "SSZ-004 {count} receipts: the receipts root and logs bloom"
        );
        let batch: Vec<(usize, Receipt, Option<ethrex_common::Bloom>)> = receipts
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, receipt)| (index, receipt, None))
            .collect();
        let mut streamed = ReceiptsTrieBuilder::with_len(count);
        streamed
            .push_batch(&batch, &NativeCrypto)
            .expect("receipts with roots");
        assert_eq!(
            streamed.finish(&NativeCrypto),
            (expected, logs_bloom),
            "SSZ-004 {count} receipts: the streaming builder"
        );

        // A header holding that root validates the receipts; one holding the root of
        // the typed encodings does not.
        let header = BlockHeader {
            receipts_root: expected,
            logs_bloom,
            ..Default::default()
        };
        assert!(
            validate_receipts_root_and_logs_bloom(&header, &receipts, &NativeCrypto).is_ok(),
            "SSZ-004 {count} receipts: the receipts do not validate"
        );
        let typed_header = BlockHeader {
            receipts_root: reference_root(
                receipts
                    .iter()
                    .map(|receipt| receipt.encode_inner_with_bloom(&NativeCrypto)),
            ),
            logs_bloom,
            ..Default::default()
        };
        assert!(
            matches!(
                validate_receipts_root_and_logs_bloom(&typed_header, &receipts, &NativeCrypto),
                Err(InvalidBlockError::ReceiptsRootMismatch)
            ),
            "SSZ-004 {count} receipts: the root of the typed encodings validated"
        );
    }
    // A log with more than MAX_TOPICS_PER_LOG topics has no root, so neither have
    // the receipts that hold it.
    let mut five_topics = frame_receipt;
    let frame_receipts = five_topics.frame_receipts.as_mut().expect("frame receipts");
    frame_receipts[1].logs[0].topics.extend([
        H256::repeat_byte(5),
        H256::repeat_byte(6),
        H256::repeat_byte(7),
    ]);
    assert_eq!(
        compute_receipts_root(&[five_topics], &NativeCrypto),
        Err(FrameHashError::TooManyTopics(5))
    );
}

/// `[mode, flags, target, [execution, state], value, data]` with `target` as the
/// raw RLP item in the target's place.
fn frame_with_raw_target(target: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    Encoder::new(&mut buf)
        .encode_field(&2u64)
        .encode_field(&0u64)
        .encode_raw(target)
        .encode_field(&(10_000u64, 0u64))
        .encode_field(&U256::zero())
        .encode_field(&Bytes::new())
        .finish();
    buf
}

#[test]
fn a_frame_target_decodes_only_as_twenty_bytes() {
    let target = Address::repeat_byte(0x7A);
    let twenty = [&[0x94u8][..], target.as_bytes()].concat();
    let decoded = Frame::decode(&frame_with_raw_target(&twenty)).expect("a 20-byte target");
    assert_eq!(decoded.target, target);
    for (raw, what) in [
        (vec![0x80u8], "the empty string"),
        (
            [&[0x93u8][..], &target.as_bytes()[1..]].concat(),
            "19 bytes",
        ),
        (
            [&[0x95u8, 0x00][..], target.as_bytes()].concat(),
            "21 bytes",
        ),
    ] {
        assert!(
            Frame::decode(&frame_with_raw_target(&raw)).is_err(),
            "SSZ-005 a frame whose target is {what} decoded"
        );
    }
    // Inside a transaction too: the sender's VERIFY frame names the sender, and the
    // empty string in its place does not decode.
    let (_, signer) = secp_key(0x42);
    let tx = frame_tx(signer, vec![secp_proof(signer), verify(signer, 3)]);
    assert_eq!(
        FrameTransaction::decode(&tx.encode_to_vec()).as_ref(),
        Ok(&tx),
        "the transaction round-trips"
    );
    assert!(
        FrameTransaction::decode(&reencode_with_empty_target(&tx, 1)).is_err(),
        "SSZ-005 a transaction whose VERIFY frame has the empty target decoded"
    );
    // A frame approving execution names the sender.
    let mut elsewhere = tx;
    elsewhere.frames[1].target = Address::repeat_byte(0x5B);
    elsewhere.frames[1].flags = APPROVE_EXECUTION;
    assert!(
        elsewhere.validate_static_constraints().is_err(),
        "SSZ-005 APPROVE_EXECUTION passed at a target other than the sender"
    );
}

/// The RLP payload of `tx` with frame `index`'s target replaced by the empty string.
fn reencode_with_empty_target(tx: &FrameTransaction, index: usize) -> Vec<u8> {
    let frames: Vec<Vec<u8>> = tx
        .frames
        .iter()
        .enumerate()
        .map(|(i, frame)| {
            if i == index {
                let mut buf = Vec::new();
                Encoder::new(&mut buf)
                    .encode_field(&u64::from(frame.mode))
                    .encode_field(&u64::from(frame.flags))
                    .encode_raw(&[0x80])
                    .encode_field(&(frame.gas_limit, frame.state_gas_limit))
                    .encode_field(&frame.value)
                    .encode_field(&frame.data)
                    .finish();
                buf
            } else {
                frame.encode_to_vec()
            }
        })
        .collect();
    let mut frame_list = Vec::new();
    ethrex_rlp::encode::encode_length(frames.iter().map(Vec::len).sum(), &mut frame_list);
    for frame in &frames {
        frame_list.extend_from_slice(frame);
    }
    let mut buf = Vec::new();
    Encoder::new(&mut buf)
        .encode_field(&tx.chain_id)
        .encode_field(&tx.nonce_keys)
        .encode_field(&tx.nonce)
        .encode_field(&tx.sender)
        .encode_raw(&frame_list)
        .encode_field(&(tx.max_fee, tx.max_priority_fee_per_gas))
        .encode_field(&tx.blob_versioned_hashes)
        .finish();
    buf
}
