//! Exact sender-prefix relaxation for uniform gas transfers. Inbound funding
//! and competing replacements may make the bound unattainable. An independent
//! finalized block must attain the bound before we call it an optimum.
use super::*;
use ethrex_common::{Address, U256};
use ethrex_vm::VmDatabase;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
pub(super) struct Selection {
    pub fee: U256,
    pub indices: Vec<usize>,
}

fn optimize(groups: Vec<Vec<(usize, U256)>>, cap: usize) -> Selection {
    // dp[c] includes at most c transactions, taking one prefix per sender.
    let mut dp = vec![Selection::default(); cap + 1];
    for group in groups {
        for c in (1..=cap).rev() {
            let mut prefix = U256::zero();
            for (k, &(_, fee)) in group.iter().take(c).enumerate() {
                prefix += fee;
                let price = dp[c - k - 1].fee + prefix;
                if price > dp[c].fee {
                    let mut indices = dp[c - k - 1].indices.clone();
                    indices.extend(group[..=k].iter().map(|(i, _)| *i));
                    dp[c] = Selection {
                        fee: price,
                        indices,
                    };
                }
            }
        }
    }
    dp.pop().unwrap_or_default()
}

pub(super) fn select(r: &Replay, t: &Tape, cap: usize) -> Result<Selection> {
    let mut groups: BTreeMap<Address, BTreeMap<u64, (usize, U256)>> = BTreeMap::new();
    for order in &t.orders {
        let i = order.indices[0];
        let tx = &r.block.body.transactions[i];
        let fee = tx
            .effective_gas_tip(r.block.header.base_fee_per_gas)
            .context("fee below base")?
            * 21000;
        let by_nonce = groups.entry(r.senders[i]).or_default();
        ensure!(
            by_nonce.insert(tx.nonce(), (i, fee)).is_none(),
            "conflicting nonce in transfer control"
        );
    }
    let mut rows = vec![];
    for (a, row) in groups {
        let mut nonce = r.db.get_account_state(a)?.map_or(0, |a| a.nonce);
        let mut chain = vec![];
        while let Some(entry) = row.get(&nonce) {
            chain.push(*entry);
            let Some(next) = nonce.checked_add(1) else {
                break;
            };
            nonce = next;
        }
        rows.push(chain);
    }
    Ok(optimize(rows, cap))
}

#[test]
fn low_tip_can_unlock_a_better_pair() {
    let rows = vec![
        vec![(0, 1.into()), (1, 14.into())],
        vec![(2, 7.into()), (3, 6.into())],
    ];
    assert_eq!(optimize(rows.clone(), 1).indices, vec![2]);
    let selected = optimize(rows, 2);
    assert_eq!(selected.indices, vec![0, 1]);
    assert_eq!(selected.fee, U256::from(15));
}
