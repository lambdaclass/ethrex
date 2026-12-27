//! Small paired control against the Flashbots ordering builder. Only plain
//! transfers can be represented faithfully by the genesis account fixture.
use super::*;
use ethrex_common::{
    Address,
    constants::EMPTY_KECCAK_HASH,
    types::{Transaction, TxKind},
};
use ethrex_vm::VmDatabase;
use serde_json::json;
use std::collections::BTreeMap;

pub(super) fn run(r: &Replay, t: &Tape, capacity: usize) -> Result<()> {
    let h = &r.block.header;
    ensure!((1..=128).contains(&capacity) && (capacity as u64 + 1) * 21000 <= h.gas_limit);
    let mut accounts = BTreeMap::new();
    let mut orders = vec![];
    let mut filtered = Tape {
        start: t.start,
        orders: vec![],
    };
    let mut hashes = vec![];
    for revision in t.active(0) {
        let o = &t.orders[revision];
        let &[i] = o.indices.as_slice() else { continue };
        let tx = &r.block.body.transactions[i];
        let TxKind::Call(to) = tx.to() else { continue };
        let sender = r.senders[i];
        if !matches!(
            tx,
            Transaction::LegacyTransaction(_)
                | Transaction::EIP1559Transaction(_)
                | Transaction::EIP2930Transaction(_)
        ) || tx.gas_limit() != 21000
            || !tx.data().is_empty()
            || to <= Address::from_low_u64_be(0xffff)
            || sender == h.coinbase
            || to == h.coinbase
            || tx
                .effective_gas_tip(h.base_fee_per_gas)
                .is_none_or(|v| v.is_zero())
        {
            continue;
        }
        let mut plain = true;
        for a in [sender, to] {
            if let Some(row) = r.db.get_account_state(a)? {
                if row.code_hash != *EMPTY_KECCAK_HASH {
                    plain = false;
                    break;
                }
                accounts.insert(a, (a, row.nonce, row.balance));
            }
        }
        if !plain {
            continue;
        }
        let hash = tx.hash(&NativeCrypto);
        hashes.push((hash, i));
        orders.push((
            o.time,
            format!(
                "0x{}",
                alloy_primitives::hex::encode(tx.encode_canonical_to_vec())
            ),
        ));
        filtered.orders.push(Order {
            time: o.time,
            id: o.id.clone(),
            indices: vec![i],
            allow_reverts: false,
        });
    }
    ensure!(!orders.is_empty(), "no eligible public transfers");
    let plan = search::plan(
        r,
        &filtered,
        &filtered.active(0),
        capacity as u64 * 21000,
        true,
    )?;
    let verifier = Baseline::prepared(r)?;
    let payload = payload::build(r, &verifier, &plan.indices)?;
    let selection = packages::select(r, &filtered, capacity)?;
    let optimized = payload::build(r, &verifier, &selection.indices)?;
    let fee = optimized
        .balance
        .checked_sub(search::opening(r)?)
        .context("negative fee")?;
    ensure!(
        fee.to_be_bytes::<32>() == selection.fee.to_big_endian(),
        "unattained fee bound"
    );
    let (retained, hits) = shadow::compare(r, &selection.indices)?;
    let gross = payload
        .balance
        .checked_sub(search::opening(r)?)
        .context("negative gross")?;
    let chosen = plan
        .indices
        .iter()
        .map(|&i| r.block.body.transactions[i].hash(&NativeCrypto))
        .collect::<Vec<_>>();
    println!(
        "{}",
        json!({"optimum":fee.to_string(),"optimized_indices":selection.indices,"greedy_indices":plan.indices,"retained":retained,"hits":hits,"timestamp":h.timestamp,"base_fee":h.base_fee_per_gas,"capacity":capacity,"accounts":accounts.values().collect::<Vec<_>>(),"orders":orders,"index":hashes,"ethrex_gross":gross.to_string(),"ethrex_hashes":chosen})
    );
    Ok(())
}
