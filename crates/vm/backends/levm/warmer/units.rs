use ethrex_common::Address;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::types::Transaction;

/// Transactions a warming worker runs in order on one database.
#[cfg(feature = "rayon")]
pub(super) struct WarmUnit<'a> {
    pub(super) sender: Address,
    pub(super) txs: Vec<&'a Transaction>,
    /// Block positions of `txs`.
    pub(super) positions: Vec<usize>,
    /// A single transaction taken out of its sender's group, run against the parent state.
    pub(super) split: bool,
}

#[cfg(feature = "rayon")]
impl WarmUnit<'_> {
    pub(super) fn gas_limit(&self) -> u64 {
        self.txs.iter().map(|tx| tx.gas_limit()).sum()
    }

    /// Block position of the unit's first transaction, which execution reaches first.
    pub(super) fn first_position(&self) -> usize {
        self.positions.first().copied().unwrap_or(usize::MAX)
    }

    pub(super) fn last_position(&self) -> usize {
        self.positions.last().copied().unwrap_or(usize::MAX)
    }
}

/// One unit per sender, so nonce/balance changes propagate within a group.
#[cfg(feature = "rayon")]
pub(super) fn group_by_sender<'a>(
    txs_with_sender: &[(&'a Transaction, Address)],
) -> Vec<WarmUnit<'a>> {
    // Seeded: the block chooses its senders.
    let mut sender_groups: SeededHashMap<Address, (Vec<&Transaction>, Vec<usize>)> =
        SeededHashMap::default();
    for (position, (tx, sender)) in txs_with_sender.iter().enumerate() {
        let (txs, positions) = sender_groups.entry(*sender).or_default();
        txs.push(*tx);
        positions.push(position);
    }
    sender_groups
        .into_iter()
        .map(|(sender, (txs, positions))| WarmUnit {
            sender,
            txs,
            positions,
            split: false,
        })
        .collect()
}

/// Share of a block's transaction gas limit above which a sender's group is split for warming.
#[cfg(feature = "rayon")]
const HEAVY_SENDER_GAS_FRACTION: u64 = 8;

/// Splits each heavy sender group into one unit per transaction, then orders the units by
/// the block position of their first transaction, the order execution reaches them. A group
/// is heavy when its transactions' gas limits add up to more than an eighth of the block's,
/// and to more than a worker's fair share.
///
/// A group is warmed sequentially, so one sender with several large transactions makes the
/// warmer as slow as execution itself, and execution pays every cold read. Gas limits
/// understate such a sender, since other transactions declare far more gas than they use,
/// hence the low threshold. Warming those transactions in parallel against the parent state reads what their execution reads as
/// long as they do not depend on each other's writes; if one does, its warming just reads
/// less. Lighter groups stay whole, so their transactions still see their predecessors'
/// writes, and blocks without a heavy sender warm exactly as before.
#[cfg(feature = "rayon")]
pub(super) fn split_heavy_sender_groups(
    groups: Vec<WarmUnit<'_>>,
    workers: usize,
) -> Vec<WarmUnit<'_>> {
    let total_gas: u64 = groups.iter().map(WarmUnit::gas_limit).sum();
    let threshold = (total_gas / workers.max(1) as u64).max(total_gas / HEAVY_SENDER_GAS_FRACTION);
    let mut units = Vec::with_capacity(groups.len());
    for group in groups {
        if group.txs.len() > 1 && group.gas_limit() > threshold {
            units.extend(
                group
                    .txs
                    .into_iter()
                    .zip(group.positions)
                    .map(|(tx, position)| WarmUnit {
                        sender: group.sender,
                        txs: vec![tx],
                        positions: vec![position],
                        split: true,
                    }),
            );
        } else {
            units.push(group);
        }
    }
    units.sort_by_key(WarmUnit::first_position);
    units
}

#[cfg(all(test, feature = "rayon"))]
mod warm_split_tests {
    use super::*;
    use ethrex_common::types::EIP1559Transaction;

    fn tx(gas_limit: u64, nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            gas_limit,
            nonce,
            ..Default::default()
        })
    }

    fn sender(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    /// A sender holding more than an eighth of the block's gas limit SHALL be warmed one
    /// transaction per unit, with every other sender left whole and units in block order.
    #[test]
    fn a_heavy_sender_is_split_into_one_unit_per_transaction() {
        // One sender with 7 x 6M gas next to 20 small senders.
        let heavy: Vec<Transaction> = (0..7).map(|n| tx(6_000_000, n)).collect();
        let light: Vec<Transaction> = (0..20).map(|_| tx(100_000, 0)).collect();
        let mut txs_with_sender: Vec<(&Transaction, Address)> =
            heavy.iter().map(|t| (t, sender(1))).collect();
        txs_with_sender.extend(
            light
                .iter()
                .enumerate()
                .map(|(i, t)| (t, sender(i as u64 + 2))),
        );

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        let split: Vec<_> = units.iter().filter(|u| u.split).collect();
        assert_eq!(split.len(), 7);
        assert!(
            split
                .iter()
                .all(|u| u.sender == sender(1) && u.txs.len() == 1)
        );
        assert_eq!(units.iter().filter(|u| !u.split).count(), 20);
        assert!(
            units
                .windows(2)
                .all(|pair| pair[0].first_position() <= pair[1].first_position()),
            "units follow the block order of their first transaction"
        );
    }

    /// A sender whose padded-limit neighbours dilute it to about a fifth of the block's gas
    /// limit SHALL still be split.
    #[test]
    fn a_batch_sender_diluted_by_padded_limits_is_still_split() {
        let heavy: Vec<Transaction> = (0..7).map(|n| tx(6_000_000, n)).collect();
        // 150M of declared gas from 100 other senders: a 22% share for the heavy sender.
        let others: Vec<Transaction> = (0..100).map(|_| tx(1_500_000, 0)).collect();
        let mut txs_with_sender: Vec<(&Transaction, Address)> =
            heavy.iter().map(|t| (t, sender(1))).collect();
        txs_with_sender.extend(
            others
                .iter()
                .enumerate()
                .map(|(i, t)| (t, sender(i as u64 + 2))),
        );

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        assert_eq!(units.iter().filter(|u| u.split).count(), 7);
        assert_eq!(units.iter().filter(|u| !u.split).count(), 100);
    }

    /// A block whose senders all hold less than an eighth of its gas limit SHALL keep one
    /// unit per sender, so each sender's transactions still see their predecessors' writes,
    /// even when each of them is above a worker's fair share.
    #[test]
    fn a_block_without_a_heavy_sender_keeps_whole_groups() {
        let txs: Vec<Transaction> = (0..30).map(|n| tx(200_000, n % 3)).collect();
        let txs_with_sender: Vec<(&Transaction, Address)> = txs
            .iter()
            .enumerate()
            .map(|(i, t)| (t, sender((i / 3) as u64)))
            .collect();

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        assert_eq!(units.len(), 10);
        assert!(units.iter().all(|u| !u.split && u.txs.len() == 3));
    }

    /// A sender with a single transaction has nothing to split, however heavy it is.
    #[test]
    fn a_single_transaction_sender_is_never_split() {
        let big = tx(30_000_000, 0);
        let small = tx(21_000, 0);
        let txs_with_sender = vec![(&big, sender(1)), (&small, sender(2))];

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        assert_eq!(units.len(), 2);
        assert!(units.iter().all(|u| !u.split));
    }

    /// The threshold SHALL never fall below a worker's fair share: with a single worker no
    /// group can exceed the whole block, so nothing is split.
    #[test]
    fn one_worker_never_splits() {
        let txs: Vec<Transaction> = (0..7).map(|n| tx(6_000_000, n)).collect();
        let txs_with_sender: Vec<(&Transaction, Address)> =
            txs.iter().map(|t| (t, sender(1))).collect();

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 1);

        assert_eq!(units.len(), 1);
        assert!(!units[0].split);
    }
}
