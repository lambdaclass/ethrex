//! Only admitted for the control's code-free, non-precompile transfers.
//! Always execute both paths. Never use a prediction for canonical state.
use super::*;
use ethrex_common::{
    Address, U256,
    types::{AccountInfo, TxKind},
};
use ethrex_levm::{db::gen_db::GeneralizedDatabase, vm::VmScratch};
use ethrex_vm::Evm;
use std::sync::Arc;

#[derive(PartialEq)]
struct Entry {
    info: AccountInfo,
    exists: bool,
    has_storage: bool,
}

fn read(db: &mut GeneralizedDatabase, a: Address) -> Result<Entry> {
    let x = db.get_account(a)?;
    Ok(Entry {
        info: x.info.clone(),
        exists: x.exists,
        has_storage: x.has_storage,
    })
}

struct Observation {
    before: [Entry; 2],
    after: [Entry; 2],
    tip: U256,
}

fn observe(r: &Replay, indices: &[usize]) -> Result<HashMap<usize, Observation>> {
    let mut db = Evm::new_for_l1(r.db.clone(), Arc::new(NativeCrypto)).db;
    let mut scratch = VmScratch::new();
    let mut trace = HashMap::new();
    let coinbase = r.block.header.coinbase;
    for &i in indices {
        let sender = r.senders[i];
        let TxKind::Call(to) = r.block.body.transactions[i].to() else {
            anyhow::bail!("expected transfer")
        };
        let before = [read(&mut db, sender)?, read(&mut db, to)?];
        let prev = read(&mut db, coinbase)?.info.balance;
        let (gas, _) = super::super::branch::execute(r, &mut db, [i], true, &mut scratch)?;
        ensure!(gas == 21000 && r.receipts[i].succeeded && r.receipts[i].logs.is_empty());
        let after = [read(&mut db, sender)?, read(&mut db, to)?];
        let tip = read(&mut db, coinbase)?
            .info
            .balance
            .checked_sub(prev)
            .context("unexpected fee debit")?;
        trace.insert(i, Observation { before, after, tip });
    }
    Ok(trace)
}

// Remove the first sender's chain, then recompute the retained transactions.
// Fixed parent, fixed environment, no code or direct beneficiary interactions.
pub(super) fn compare(r: &Replay, indices: &[usize]) -> Result<(usize, usize)> {
    let Some(&first) = indices.first() else {
        return Ok((0, 0));
    };
    let retained: Vec<_> = indices
        .iter()
        .copied()
        .filter(|&i| r.senders[i] != r.senders[first])
        .collect();
    let original = observe(r, indices)?;
    let alternate = observe(r, &retained)?;
    let mut hits = 0;
    for (i, new) in alternate {
        let old = &original[&i];
        if new.before == old.before {
            ensure!(
                new.after == old.after && new.tip == old.tip,
                "incorrect reuse prediction"
            );
            hits += 1;
        }
    }
    Ok((retained.len(), hits))
}
