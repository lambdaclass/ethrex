//! Finalize on a fresh, authenticated parent. Missing witness paths are errors.
//! These blocks carry real state roots. No blob sidecars or relay signatures.
use super::{Replay, flashbots::Baseline, load};
use alloy_primitives::U256;
use anyhow::{Context, Result, ensure};
use ethrex_common::{
    constants::GAS_PER_BLOB,
    types::{
        Block, Receipt, compute_receipts_root_and_logs_bloom, compute_transactions_root,
        requests::compute_requests_hash, validate_block_body,
    },
    validate_block_pre_execution, validate_gas_used, validate_receipts_root_and_logs_bloom,
    validate_requests_hash,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_vm::{Evm, VmDatabase};
use std::{collections::HashSet, sync::Arc};

pub(super) struct Payload {
    pub bytes: Vec<u8>,
    pub receipts: Vec<Receipt>,
    pub balance: U256,
    requests: Vec<ethrex_common::types::requests::EncodedRequests>,
}

pub(super) fn build(r: &Replay, verifier: &Baseline, indices: &[usize]) -> Result<Payload> {
    let mut seen = HashSet::new();
    let mut block = Block {
        header: r.block.header.clone(),
        body: ethrex_common::types::BlockBody {
            transactions: Vec::new(),
            ommers: r.block.body.ommers.clone(),
            withdrawals: r.block.body.withdrawals.clone(),
        },
    };
    let txs = &r.block.body.transactions;
    ensure!(
        indices.iter().all(|&i| i < txs.len() && seen.insert(i)),
        "unknown or duplicate transaction"
    );
    block.body.transactions = indices.iter().map(|&i| txs[i].clone()).collect();
    let h = &mut block.header;
    h.hash.take();
    h.blob_gas_used = Some(
        block
            .body
            .transactions
            .iter()
            .map(|tx| tx.blob_versioned_hashes().len() as u64 * u64::from(GAS_PER_BLOB))
            .sum(),
    );
    h.transactions_root = compute_transactions_root(&block.body.transactions, &NativeCrypto);
    let mut state = r.base.fork(&block)?;
    let mut evm = Evm::new_for_l1(state.clone(), Arc::new(NativeCrypto));
    let (result, bal) = evm.execute_block(&block)?;
    ensure!(bal.is_none(), "unsupported fork");
    state.apply_account_updates(&evm.get_state_transitions()?)?;
    let h = &mut block.header;
    h.state_root = state.state_trie_root()?;
    h.gas_used = result.block_gas_used;
    (h.receipts_root, h.logs_bloom) =
        compute_receipts_root_and_logs_bloom(&result.receipts, &NativeCrypto);
    let requests = result
        .requests
        .iter()
        .map(|req| req.encode())
        .collect::<Vec<_>>();
    h.requests_hash = Some(compute_requests_hash(&requests));
    h.hash.take();
    let coinbase = h.coinbase;
    let bytes = block.encode_to_vec();
    validate(r, indices, &bytes)?;
    let balance = verifier.check_candidate(r, indices, &result.receipts)?;
    let withdrawals = block
        .body
        .withdrawals
        .iter()
        .flatten()
        .filter(|w| w.address == coinbase)
        .map(|w| U256::from(w.amount) * U256::from(1_000_000_000u64))
        .sum::<U256>();
    let end = state
        .get_account_state(coinbase)?
        .map(|a| U256::from_be_bytes(a.balance.to_big_endian()))
        .unwrap_or_default();
    ensure!(
        balance.checked_add(withdrawals) == Some(end),
        "beneficiary balance differs across engines"
    );
    Ok(Payload {
        bytes,
        receipts: result.receipts,
        balance,
        requests,
    })
}

// Decode the actual wire bytes. Reopen the parent and verify the entire block,
// including system calls, withdrawals and requests, independently of the build.
fn validate(r: &Replay, indices: &[usize], bytes: &[u8]) -> Result<()> {
    let block = Block::decode(bytes)?;
    ensure!(
        block.encode_to_vec() == bytes,
        "noncanonical or trailing block data"
    );
    let mut expected = r.block.header.clone();
    let h = &block.header;
    expected.transactions_root = h.transactions_root;
    expected.receipts_root = h.receipts_root;
    expected.logs_bloom = h.logs_bloom;
    expected.state_root = h.state_root;
    expected.requests_hash = h.requests_hash;
    expected.gas_used = h.gas_used;
    expected.blob_gas_used = h.blob_gas_used;
    ensure!(
        &expected == h && block.body.withdrawals == r.block.body.withdrawals,
        "changed block environment"
    );
    ensure!(
        block
            .body
            .transactions
            .iter()
            .eq(indices.iter().map(|&i| &r.block.body.transactions[i])),
        "order mismatch"
    );
    let mut db = r.base.fork(&block)?;
    validate_block_body(h, &block.body, &NativeCrypto)?;
    validate_block_pre_execution(&block, &db.get_block_parent_header(h.number)?, &r.config, 2)?;
    let mut vm = Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto));
    let (result, _) = vm.execute_block(&block)?;
    validate_gas_used(result.block_gas_used, h)?;
    validate_receipts_root_and_logs_bloom(h, &result.receipts, &NativeCrypto)?;
    validate_requests_hash(h, &r.config, &result.requests)?;
    db.apply_account_updates(&vm.get_state_transitions()?)?;
    ensure!(db.state_trie_root()? == h.state_root, "wrong state root");
    Ok(())
}

impl Payload {
    // An offline request for a second execution client. No RPC submission.
    pub(super) fn engine_request(&self) -> Result<Vec<u8>> {
        use serde_json::json;
        let block = Block::decode(&self.bytes)?;
        let h = &block.header;
        let hex = |b: &[u8]| alloy_primitives::hex::encode_prefixed(b);
        let qty = |n: u64| format!("0x{n:x}");
        let transactions = block
            .body
            .transactions
            .iter()
            .map(|t| hex(&t.encode_canonical_to_vec()))
            .collect::<Vec<_>>();
        let hashes = block
            .body
            .transactions
            .iter()
            .flat_map(|t| t.blob_versioned_hashes())
            .collect::<Vec<_>>();
        let requests = self
            .requests
            .iter()
            .filter(|r| !r.is_empty())
            .map(|r| hex(&r.0))
            .collect::<Vec<_>>();
        let data = json!({
            "parentHash":h.parent_hash, "feeRecipient":h.coinbase, "stateRoot":h.state_root,
            "receiptsRoot":h.receipts_root,"logsBloom":h.logs_bloom,"prevRandao":h.prev_randao,
            "blockNumber":qty(h.number),"gasLimit":qty(h.gas_limit),"gasUsed":qty(h.gas_used),
            "timestamp":qty(h.timestamp),"extraData":hex(&h.extra_data),
            "baseFeePerGas":qty(h.base_fee_per_gas.context("base fee")?),"blockHash":block.hash(),
            "transactions":transactions,"withdrawals":block.body.withdrawals.context("withdrawals")?,
            "blobGasUsed":qty(h.blob_gas_used.context("blob gas")?),
            "excessBlobGas":qty(h.excess_blob_gas.context("excess blob gas")?)
        });
        Ok(serde_json::to_vec(
            &json!({"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4",
            "params":[data,hashes,h.parent_beacon_block_root.context("beacon root")?,requests]}),
        )?)
    }
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let n = args
        .next()
        .context("payload BLOCK [INDEX,... | empty] [OUTPUT.rlp]")?
        .parse()?;
    let r = load(n, true)?;
    let selected = args.next();
    let indices = match selected.as_deref() {
        None | Some("all") => (0..r.senders.len()).collect(),
        Some("empty") => vec![],
        Some(list) => list
            .split(',')
            .map(str::parse)
            .collect::<Result<Vec<_>, _>>()?,
    };
    let path = args.next();
    ensure!(args.next().is_none());
    let payload = build(&r, &Baseline::prepared(&r)?, &indices)?;
    if indices.iter().copied().eq(0..r.senders.len()) {
        ensure!(
            payload.bytes == r.block.encode_to_vec(),
            "canonical payload mismatch"
        );
    }
    let block = Block::decode(&payload.bytes)?;
    if let Some(path) = path {
        let bytes = if path.ends_with(".json") {
            payload.engine_request()?
        } else {
            payload.bytes.clone()
        };
        std::fs::write(path, bytes)?;
    }
    println!(
        "{n},{:?},{:?},{},{},{},{}",
        block.hash(),
        block.header.state_root,
        payload.receipts.len(),
        block.header.gas_used,
        payload.bytes.len(),
        payload.balance
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_forks_keep_the_original_authenticated_parent() -> Result<()> {
        let r = load(25087668, true)?;
        let pristine = r.base.fork(&r.block)?;
        let expected = pristine.state_trie_root()?;
        let mut child = r.base.fork(&r.block)?;
        let mut vm = Evm::new_for_l1(child.clone(), Arc::new(NativeCrypto));
        vm.execute_block(&r.block)?;
        child.apply_account_updates(&vm.get_state_transitions()?)?;
        assert_eq!(child.state_trie_root()?, r.block.header.state_root);
        assert_ne!(expected, r.block.header.state_root);
        assert_eq!(pristine.state_trie_root()?, expected);
        assert_eq!(r.base.fork(&r.block)?.state_trie_root()?, expected);
        let mut bad = r.block.clone();
        bad.header.parent_hash = Default::default();
        assert!(r.base.fork(&bad).is_err());
        let mut bad = r.block.clone();
        bad.header.number += 1;
        assert!(r.base.fork(&bad).is_err());
        Ok(())
    }

    #[test]
    fn signed_canonical_and_alternative_payloads() -> Result<()> {
        let r = load(25087668, true)?;
        let verifier = Baseline::prepared(&r)?;
        let canonical = build(&r, &verifier, &[0, 1, 2, 3])?;
        ensure!(canonical.bytes == r.block.encode_to_vec());
        let alt = build(&r, &verifier, &[0, 1])?;
        assert_ne!(alt.bytes, canonical.bytes);
        let wire: serde_json::Value = serde_json::from_slice(&alt.engine_request()?)?;
        let params = wire["params"].as_array().unwrap();
        assert_eq!(params.len(), 4);
        assert_eq!(params[0]["transactions"].as_array().unwrap().len(), 2);
        assert_eq!(
            params[0]["blockHash"],
            format!("{:?}", Block::decode(&alt.bytes)?.hash())
        );
        assert!(
            params[3]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s.as_str().unwrap().len() > 4)
        );
        assert!(build(&r, &verifier, &[0, 0]).is_err());
        assert!(build(&r, &verifier, &[4]).is_err());
        let mut corrupt = Block::decode(&alt.bytes)?;
        corrupt.header.state_root = r.block.header.state_root;
        assert!(validate(&r, &[0, 1], &corrupt.encode_to_vec()).is_err());
        assert!(validate(&r, &[1, 0], &alt.bytes).is_err());
        Ok(())
    }
}
