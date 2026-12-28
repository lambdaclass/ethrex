//! Ex-post analysis for reproducible synthetic workloads. Never feeds canonical
//! execution data into the live order optimizer.
use super::{branch, load};
use anyhow::Result;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_levm::{
    db::gen_db::{TxReads, TxTouched},
    vm::VmScratch,
};
use ethrex_vm::Evm;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(super) fn run(n: u64) -> Result<()> {
    let r = load(n, true)?;
    let h = &r.block.header;
    let mut db = Evm::new_for_l1(r.db.clone(), Arc::new(NativeCrypto)).db;
    let mut scratch = VmScratch::new();
    let mut writers = BTreeMap::<(Address, H256), usize>::new();
    let mut balance = db.get_account(h.coinbase)?.info.balance;
    let swap_topics = [
        "Swap(address,uint256,uint256,uint256,uint256,address)",
        "Swap(address,address,int256,int256,uint160,uint128,int24)",
        "Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)",
    ]
    .map(|s| H256(keccak_hash(s)));
    for (i, tx) in r.block.body.transactions.iter().enumerate() {
        db.tx_reads = Some(TxReads::default());
        db.tx_touched = Some(TxTouched::default());
        let (gas, _) = branch::execute(&r, &mut db, [i], true, &mut scratch)?;
        let reads = db.tx_reads.take().unwrap();
        let writes = db.tx_touched.take().unwrap();
        let mut previous = BTreeSet::new();
        for key in reads.slots.keys().chain(writes.slots.iter()) {
            if let Some(idx) = writers.get(key) {
                previous.insert(*idx);
            }
        }
        for key in &writes.slots {
            writers.insert(*key, i);
        }
        let receipt = &r.receipts[i];
        let swaps: Vec<_> = receipt
            .logs
            .iter()
            .filter_map(|l| {
                let topic = l.topics.first()?;
                if *topic == swap_topics[2] {
                    l.topics
                        .get(1)
                        .map(|key| format!("{:?}:{key:?}", l.address))
                } else if swap_topics[..2].contains(topic) {
                    Some(format!("{:?}", l.address))
                } else {
                    None
                }
            })
            .collect();
        let end = db.get_account(h.coinbase)?.info.balance;
        let tip = tx.effective_gas_tip(h.base_fee_per_gas).unwrap_or_default() * U256::from(gas);
        let extra = end.saturating_sub(balance).saturating_sub(tip);
        println!(
            "{}",
            json!({
                "block": n, "parent": h.parent_hash, "index": i, "hash": tx.hash(&NativeCrypto),
                "sender": r.senders[i], "nonce": tx.nonce(), "success": receipt.succeeded,
                "swaps": swaps, "gas": gas, "limit": tx.gas_limit(),
                "tip_wei": tip.to_string(), "extra_wei": extra.to_string(),
                "reads": reads.slots.len(), "writes": writes.slots.len(), "previous": previous
            })
        );
        balance = end;
    }
    Ok(())
}
