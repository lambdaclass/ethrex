//! Deterministic shrinking of a disagreeing case: drop authorizations, access-list entries,
//! blobs, calldata, value, accounts, slots and code bytes, and lower the gas limit, keeping each
//! step only while the case still disagrees the same way. The order of the steps is fixed, so
//! the same case always shrinks to the same result.

use crate::case::Case;

/// Shrinks `case` while `still` holds, trying at most `budget` candidates.
pub fn minimize(case: &Case, still: &dyn Fn(&Case) -> bool, budget: usize) -> Case {
    let mut best = case.clone();
    let mut tries = 0usize;
    let attempt = |candidate: Case, best: &mut Case, tries: &mut usize| -> bool {
        if *tries >= budget || candidate == *best {
            return false;
        }
        *tries += 1;
        if still(&candidate) {
            *best = candidate;
            true
        } else {
            false
        }
    };
    loop {
        let before = best.clone();

        let mut index = best.tx.authorizations.len();
        while index > 0 {
            index -= 1;
            let mut candidate = best.clone();
            if index < candidate.tx.authorizations.len() {
                candidate.tx.authorizations.remove(index);
                attempt(candidate, &mut best, &mut tries);
            }
        }
        let mut index = best.tx.access_list.len();
        while index > 0 {
            index -= 1;
            let mut candidate = best.clone();
            if index < candidate.tx.access_list.len() {
                candidate.tx.access_list.remove(index);
                if !attempt(candidate, &mut best, &mut tries) {
                    let mut keys = best.clone();
                    if let Some(entry) = keys.tx.access_list.get_mut(index)
                        && !entry.1.is_empty()
                    {
                        entry.1.clear();
                        attempt(keys, &mut best, &mut tries);
                    }
                }
            }
        }
        if best.tx.blob_hashes.len() > 1 {
            let mut candidate = best.clone();
            candidate.tx.blob_hashes.truncate(1);
            attempt(candidate, &mut best, &mut tries);
        }
        if !best.tx.data.is_empty() {
            let mut candidate = best.clone();
            candidate.tx.data.clear();
            if !attempt(candidate, &mut best, &mut tries) {
                let mut half = best.clone();
                half.tx.data.truncate(best.tx.data.len() / 2);
                attempt(half, &mut best, &mut tries);
            }
        }
        if !best.tx.value.is_zero() {
            let mut candidate = best.clone();
            candidate.tx.value = primitives::U256::ZERO;
            attempt(candidate, &mut best, &mut tries);
        }
        for divisor in [2u64, 4, 8] {
            let mut candidate = best.clone();
            candidate.tx.gas_limit = best.tx.gas_limit - best.tx.gas_limit / divisor;
            attempt(candidate, &mut best, &mut tries);
        }

        // Accounts the transaction may not need, then their slots.
        let sender = best.tx.sender();
        let addresses: Vec<_> = best.pre.keys().copied().collect();
        for address in addresses.iter().rev() {
            if *address == sender {
                continue;
            }
            let mut candidate = best.clone();
            candidate.pre.remove(address);
            attempt(candidate, &mut best, &mut tries);
        }
        let slots: Vec<_> = best
            .pre
            .iter()
            .flat_map(|(address, account)| account.storage.keys().map(move |key| (*address, *key)))
            .collect();
        for (address, key) in slots.iter().rev() {
            let mut candidate = best.clone();
            if let Some(account) = candidate.pre.get_mut(address) {
                account.storage.remove(key);
            }
            attempt(candidate, &mut best, &mut tries);
        }

        // Code bytes, chunks from half the code down to single bytes: first blanked to
        // JUMPDEST, which keeps every jump target where it was, then cut out.
        let owners: Vec<_> = best
            .pre
            .iter()
            .filter(|(_, account)| {
                account.code.len() > 1 && !account.code.starts_with(&[0xef, 0x01])
            })
            .map(|(address, _)| *address)
            .collect();
        for address in owners {
            for blank in [true, false] {
                let mut chunk = best
                    .pre
                    .get(&address)
                    .map_or(0, |account| account.code.len())
                    / 2;
                while chunk >= 1 && tries < budget {
                    let mut start = 0;
                    loop {
                        let len = best
                            .pre
                            .get(&address)
                            .map_or(0, |account| account.code.len());
                        if start >= len || tries >= budget {
                            break;
                        }
                        let mut candidate = best.clone();
                        if let Some(account) = candidate.pre.get_mut(&address) {
                            let end = (start + chunk).min(account.code.len());
                            if blank {
                                account.code[start..end].fill(0x5b);
                            } else {
                                account.code.drain(start..end);
                            }
                        }
                        // A blanked chunk stays in place; a cut one moves the rest up to it.
                        let kept = attempt(candidate, &mut best, &mut tries);
                        if blank || !kept {
                            start += chunk;
                        }
                    }
                    chunk /= 2;
                }
            }
        }

        if best == before || tries >= budget {
            return best;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate::{Target, generate};

    #[test]
    fn shrinking_keeps_the_property_and_is_deterministic() {
        // The property: the called account's code still contains an SSTORE byte.
        fn holds(candidate: &Case, holder: &primitives::Address) -> bool {
            candidate
                .pre
                .get(holder)
                .is_some_and(|account| account.code.contains(&0x55))
        }
        let case = (0..50)
            .map(|index| generate(Target::Storage, 5, index))
            .find(|case| {
                case.tx
                    .to
                    .is_some_and(|to| holds(case, &to) && case.pre[&to].code.len() > 20)
            })
            .expect("a storage case whose code stores");
        let holder = case.tx.to.unwrap();
        let still = |candidate: &Case| holds(candidate, &holder);
        let small = minimize(&case, &still, 5_000);
        assert!(still(&small));
        assert_eq!(small.pre[&holder].code, vec![0x55]);
        assert!(small.tx.authorizations.is_empty() && small.tx.access_list.is_empty());
        assert_eq!(minimize(&case, &still, 5_000), small);
    }
}
