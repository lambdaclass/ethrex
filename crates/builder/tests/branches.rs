use ethrex_builder::{Error, workload::*};
use ethrex_common::{
    U256,
    types::{Transaction, TxKind},
};

#[test]
fn siblings_share_prefix_but_never_writes() {
    let base = parent(1_000_000);
    let head = base
        .fork()
        .run(&[increment(0, 0, 11, 1)])
        .unwrap()
        .freeze()
        .unwrap();
    let children = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..=8)
            .map(|amount| {
                let head = head.clone();
                scope.spawn(move || {
                    head.fork()
                        .run(&[increment(1, 0, amount, 2)])
                        .unwrap()
                        .freeze()
                        .unwrap()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for (i, child) in children.iter().enumerate() {
        let expected = U256::from(i + 12);
        assert_eq!(child.slot(contract(), U256::zero()), expected);
        let reports = child.reports();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].output.as_ref(), &expected.to_big_endian());
        assert_eq!(reports[1].logs.len(), 1);
        assert_eq!(
            child.balance(beneficiary()),
            U256::from(reports[0].gas_spent + 2 * reports[1].gas_spent)
        );
    }
    assert_eq!(head.slot(contract(), U256::zero()), U256::from(11));
    assert_eq!(base.slot(contract(), U256::zero()), U256::zero());
}

#[test]
fn bundle_failure_cannot_poison_fallback() {
    let base = parent(1_000_000);
    let before = base.state_root();
    assert!(matches!(
        base.fork()
            .run(&[increment(0, 0, 5, 1), increment(0, 1, 5, 1)]),
        Err(Error::Execution(_))
    ));
    assert_eq!(base.state_root(), before);
    assert!(base.fork().run(&[increment(0, 1, 1, 1)]).is_ok());
}

#[test]
fn prefix_gas_is_charged_across_forks() {
    let head = parent(100_000)
        .fork()
        .run(&[increment(0, 0, 1, 1)])
        .unwrap()
        .freeze()
        .unwrap();
    assert!(matches!(
        head.fork().run(&[increment(1, 0, 1, 1)]),
        Err(Error::GasLimit)
    ));
}

#[test]
fn revert_policy_preserves_nonce_and_fee_but_rolls_back_storage() {
    let mut order = increment(0, 0, 1, 1);
    let Transaction::EIP1559Transaction(tx) = &mut order.tx else {
        unreachable!()
    };
    tx.to = TxKind::Call(reverter());
    let base = parent(1_000_000);
    assert!(matches!(base.fork().run([&order]), Err(Error::Reverted)));
    order.allow_revert = true;
    let head = base.fork().run([&order]).unwrap().freeze().unwrap();
    assert!(!head.reports()[0].is_success());
    assert!(head.balance(beneficiary()) > U256::zero());
    assert_eq!(head.slot(reverter(), U256::zero()), U256::zero());
    assert!(head.fork().run(&[increment(1, 0, 1, 1)]).is_ok());
}

#[test]
fn differential_replay() {
    for n in [0, 1, 8, 32, 100] {
        Workload::new(n, 8, 4).verify().unwrap();
    }
}

#[test]
fn deleting_last_slot_does_not_reveal_the_parent_value() {
    let base = parent(1_000_000);
    let first = increment(0, 0, 1, 1);
    let mut reset = increment(1, 0, 0, 1);
    let Transaction::EIP1559Transaction(tx) = &mut reset.tx else {
        unreachable!()
    };
    let mut data = vec![0; 32];
    data.extend_from_slice(&U256::MAX.to_big_endian());
    tx.data = data.into();
    let third = increment(2, 0, 4, 1);
    let a = base.fork().run([&first]).unwrap().freeze().unwrap();
    let b = a.fork().run([&reset]).unwrap().freeze().unwrap();
    let c = b.fork().run([&third]).unwrap().freeze().unwrap();
    let reference = base
        .fork()
        .run([&first, &reset, &third])
        .unwrap()
        .freeze()
        .unwrap();
    assert_eq!(a.slot(contract(), U256::zero()), U256::one());
    assert_eq!(b.slot(contract(), U256::zero()), U256::zero());
    assert_eq!(c.slot(contract(), U256::zero()), U256::from(4));
    assert_eq!(c.state_root(), reference.state_root());
    assert_eq!(c.reports(), reference.reports());
}

#[test]
fn bounded_depth_and_empty_prefix() {
    let mut head = parent(1_000_000);
    for i in 0..8 {
        head = head
            .fork()
            .run(&[increment(i, 0, 1, 1)])
            .unwrap()
            .freeze()
            .unwrap();
    }
    let empty = head.fork().freeze().unwrap();
    assert_eq!(head.state_root(), empty.state_root());
    assert!(matches!(
        head.fork().run(&[increment(8, 0, 1, 1)]).unwrap().freeze(),
        Err(Error::Depth)
    ));
}

#[test]
fn rejects_wrong_chain_and_unaffordable_fee_cap() {
    let base = parent(1_000_000);
    let mut order = increment(0, 0, 1, 1);
    let Transaction::EIP1559Transaction(tx) = &mut order.tx else {
        unreachable!()
    };
    tx.chain_id = 2;
    assert!(matches!(base.fork().run([&order]), Err(Error::Unsupported)));
    let Transaction::EIP1559Transaction(tx) = &mut order.tx else {
        unreachable!()
    };
    tx.chain_id = 1;
    tx.max_fee_per_gas = 9.into();
    assert!(matches!(base.fork().run([&order]), Err(Error::Fees)));
}

#[test]
fn shanghai_selfdestruct_hides_code_and_old_slots() {
    use ethrex_builder::{Block, Checkpoint};
    use ethrex_common::{H256, types::GenesisAccount};
    let block = Block {
        chain_id: 1,
        gas_limit: 1_000_000,
        base_fee: 10,
        timestamp: 1_700_000_000,
        parent_hash: H256::zero(),
        prev_randao: H256::zero(),
        beneficiary: beneficiary(),
    };
    let eoa = GenesisAccount {
        balance: U256::from(1_000_000_000),
        nonce: 0,
        code: Default::default(),
        storage: Default::default(),
    };
    // Send all funds to CALLER and delete this contract under Shanghai rules.
    let victim = GenesisAccount {
        balance: U256::from(123),
        nonce: 1,
        code: vec![0x33, 0xff].into(),
        storage: [(U256::zero(), U256::from(99))].into(),
    };
    let base = Checkpoint::new(block, [(sender(), eoa), (contract(), victim)].into());
    let first = increment(0, 0, 1, 1);
    let second = increment(1, 0, 1, 1);
    let head = base.fork().run([&first]).unwrap().freeze().unwrap();
    assert_eq!(head.slot(contract(), U256::zero()), U256::zero());
    assert_eq!(base.slot(contract(), U256::zero()), U256::from(99));
    let next = head.fork().run([&second]).unwrap().freeze().unwrap();
    let reference = base
        .fork()
        .run([&first, &second])
        .unwrap()
        .freeze()
        .unwrap();
    assert_eq!(next.state_root(), reference.state_root());
    assert_eq!(next.reports(), reference.reports());
}
