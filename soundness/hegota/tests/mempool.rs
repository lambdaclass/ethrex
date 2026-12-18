//! The public mempool's limit on pending frame transactions per recovered
//! address (invariant `MPL-003`). It needs `ethrex-blockchain`, so it runs only
//! with the `mempool` feature.

use ethrex_common::{Address, types::FRAME_TX_MAX_PENDING_PER_SIGNER};
use ethrex_soundness_hegota::mempool::{Mempool, MempoolError, add_recovering};

const SPONSOR: Address = Address::repeat_byte(0x5B);

#[test]
fn recovery_dependencies_share_one_address_limit() {
    let signer = Address::repeat_byte(0x51);
    let mempool = Mempool::new(10_000);
    let mut pooled = Vec::new();
    for seed in 0..FRAME_TX_MAX_PENDING_PER_SIGNER as u64 {
        pooled.push(add_recovering(&mempool, seed, signer, SPONSOR).expect("within the limit"));
    }
    assert_eq!(
        mempool.signer_pending_txs(signer).expect("readable"),
        FRAME_TX_MAX_PENDING_PER_SIGNER
    );
    let over = add_recovering(&mempool, 1_000, signer, SPONSOR);
    assert!(
        matches!(over, Err(MempoolError::FrameTxSignerDependencyLimit)),
        "MPL-003 one address took more than {FRAME_TX_MAX_PENDING_PER_SIGNER} dependents: {over:?}"
    );
    add_recovering(&mempool, 2_000, Address::repeat_byte(0x52), SPONSOR)
        .expect("another address has a limit of its own");
    mempool.remove_transaction(&pooled[0]).expect("removal");
    add_recovering(&mempool, 1_001, signer, SPONSOR).expect("the freed place");
    assert_eq!(
        mempool.signer_pending_txs(signer).expect("readable"),
        FRAME_TX_MAX_PENDING_PER_SIGNER
    );
}
