//! Deterministic CPU workload. The contract increments storage[calldata[0:32]]
//! by calldata[32:64], then logs and returns the resulting 32-byte word.
use crate::{Block, Checkpoint, Order, empty_account};
use ethrex_common::{
    Address, H256, U256,
    types::{EIP1559Transaction, GenesisAccount, Transaction, TxKind},
};

pub fn sender() -> Address {
    Address::from_low_u64_be(0x100)
}
pub fn contract() -> Address {
    Address::from_low_u64_be(0x200)
}
pub fn beneficiary() -> Address {
    Address::from_low_u64_be(0x300)
}
pub fn reverter() -> Address {
    Address::from_low_u64_be(0x400)
}

pub fn parent(gas_limit: u64) -> Checkpoint {
    let block = Block {
        chain_id: 1,
        gas_limit,
        base_fee: 10,
        timestamp: 1_700_000_000,
        parent_hash: H256::from_low_u64_be(1),
        prev_randao: H256::from_low_u64_be(2),
        beneficiary: beneficiary(),
    };
    let counter = [
        0x5f, 0x35, 0x54, 0x60, 0x20, 0x35, 0x01, 0x80, 0x5f, 0x35, 0x55, 0x5f, 0x52, 0x60, 0x20,
        0x5f, 0xa0, 0x60, 0x20, 0x5f, 0xf3,
    ];
    // Write slot zero and then revert.
    let revert = [0x60, 0x01, 0x5f, 0x55, 0x5f, 0x5f, 0xfd];
    Checkpoint::new(
        block,
        [
            (
                sender(),
                GenesisAccount {
                    balance: U256::from(10u64.pow(18)),
                    ..empty_account()
                },
            ),
            (
                contract(),
                GenesisAccount {
                    code: counter.to_vec().into(),
                    nonce: 1,
                    ..empty_account()
                },
            ),
            (
                reverter(),
                GenesisAccount {
                    code: revert.to_vec().into(),
                    nonce: 1,
                    ..empty_account()
                },
            ),
        ]
        .into(),
    )
}

pub fn increment(nonce: u64, slot: u64, by: u64, tip: u64) -> Order {
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(&U256::from(slot).to_big_endian());
    data.extend_from_slice(&U256::from(by).to_big_endian());
    Order {
        sender: sender(),
        allow_revert: false,
        tx: Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: tip.into(),
            max_fee_per_gas: (10 + tip).into(),
            gas_limit: 80_000,
            to: TxKind::Call(contract()),
            data: data.into(),
            ..Default::default()
        }),
    }
}

pub struct Workload {
    pub parent: Checkpoint,
    pub prefix: Vec<Order>,
    pub alternatives: Vec<Vec<Order>>,
}

impl Workload {
    pub fn new(prefix: u64, alternatives: u64, suffix: u64) -> Self {
        let head = (0..prefix).map(|i| increment(i, i % 32, 1, 1)).collect();
        let tails = (0..alternatives)
            .map(|k| {
                (0..suffix)
                    .map(|i| increment(prefix + i, i % 32, k + 1, 1 + (17 * k) % 31))
                    .collect()
            })
            .collect();
        Self {
            parent: parent(30_000_000),
            prefix: head,
            alternatives: tails,
        }
    }

    /// Compare all alternatives, including losers, against uninterrupted LEVM.
    pub fn verify(&self) -> Result<(), crate::Error> {
        let head = self.parent.fork().run(&self.prefix)?.freeze()?;
        for (i, tail) in self.alternatives.iter().enumerate() {
            let a = self
                .parent
                .fork()
                .run(self.prefix.iter().chain(tail))?
                .freeze()?;
            let b = head.fork().run(tail)?.freeze()?;
            assert_eq!(a.gas_used(), b.gas_used(), "gas for candidate {i}");
            assert_eq!(a.reports(), b.reports(), "execution for candidate {i}");
            assert_eq!(a.state_root(), b.state_root(), "state for candidate {i}");
        }
        Ok(())
    }
}
