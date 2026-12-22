//! EIP-8141 §Replacement and Eviction: on each new head the public mempool drops a
//! frame transaction whose deadline is behind the head's timestamp and revalidates
//! the others against the head, evicting those that no longer qualify: a sender
//! whose nonce moved, whose balance no longer covers `max_fee`, or whose `VERIFY`
//! frame no longer approves on the storage it reads. A transaction the block left
//! valid stays.
//!
//! And §Validation Prefix: a sender's `VERIFY` frame may call only a precompile the
//! pure context permits, which `ecrecover` is not once EIP-8151 makes it read the
//! code of the account it recovers.

use std::{collections::BTreeMap, fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    error::{InvalidForkChoice, MempoolError},
    fork_choice::apply_fork_choice,
    mempool::StorageDependency,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        APPROVE_EXECUTION_AND_PAYMENT, Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL,
        EIP1559Transaction, ELASTICITY_MULTIPLIER, FRAME_TX_EXPIRY_VERIFIER, Frame, FrameMode,
        FrameTransaction, Genesis, GenesisAccount, Transaction, TxKind,
    },
    utils::keccak,
};
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_storage::{EngineType, Store};
use secp256k1::{PublicKey, SECP256K1, SecretKey};

const GWEI: u64 = 1_000_000_000;
const ADMIN_KEY: [u8; 32] = [0xad; 32];
/// Approves execution and payment unless its slot 0 is non-zero; called with a
/// 32-byte word, stores it in slot 0.
const SLOT_WALLET: Address = H160::repeat_byte(0x51);
/// Approves execution and payment; called with any data, sends its whole balance
/// to its caller.
const DRAINING_WALLET: Address = H160::repeat_byte(0x52);
/// Approves execution and payment.
const PLAIN_WALLET: Address = H160::repeat_byte(0x53);
/// Approves execution and payment after a `STATICCALL` to `ecrecover`.
const RECOVERING_WALLET: Address = H160::repeat_byte(0x54);

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn admin() -> Address {
    let secret = SecretKey::from_slice(&ADMIN_KEY).unwrap();
    let public = PublicKey::from_secret_key(SECP256K1, &secret).serialize_uncompressed();
    Address::from_slice(&keccak(&public[1..]).as_bytes()[12..])
}

/// `PUSH1 3; PUSH0; PUSH0; APPROVE; STOP`.
const APPROVE: [u8; 6] = [0x60, APPROVE_EXECUTION_AND_PAYMENT, 0x5F, 0x5F, 0xAA, 0x00];

fn slot_wallet_code() -> Bytes {
    let mut code = vec![
        0x36, 0x15, 0x60, 0x0A, 0x57, // CALLDATASIZE ISZERO JUMPI(verify)
        0x5F, 0x35, 0x5F, 0x55, 0x00, // SSTORE(0, CALLDATALOAD(0)) STOP
        0x5B, 0x5F, 0x54, 0x60, 0x16, 0x57, // verify: JUMPI(fail, SLOAD(0))
    ];
    code.extend_from_slice(&APPROVE);
    code.extend_from_slice(&[0x5B, 0x5F, 0x5F, 0xFD]); // fail: REVERT(0, 0)
    assert_eq!((code[0x0A], code[0x16]), (0x5B, 0x5B));
    code.into()
}

fn draining_wallet_code() -> Bytes {
    let mut code = vec![
        0x36, 0x15, 0x60, 0x0E, 0x57, // CALLDATASIZE ISZERO JUMPI(verify)
        // CALL(GAS, CALLER, SELFBALANCE, 0, 0, 0, 0) STOP
        0x5F, 0x5F, 0x5F, 0x5F, 0x47, 0x33, 0x5A, 0xF1, 0x00, //
        0x5B, // verify:
    ];
    code.extend_from_slice(&APPROVE);
    assert_eq!(code[0x0E], 0x5B);
    code.into()
}

/// `STATICCALL(0x2000, 0x01, 0, 128, 128, 32); POP`, then approves.
fn recovering_wallet_code() -> Bytes {
    let mut code = vec![
        0x60, 0x20, 0x60, 0x80, 0x60, 0x80, 0x5F, 0x60, 0x01, 0x61, 0x20, 0x00, 0xFA, 0x50,
    ];
    code.extend_from_slice(&APPROVE);
    code.into()
}

fn wallet(code: Bytes) -> GenesisAccount {
    GenesisAccount {
        code,
        storage: BTreeMap::new(),
        balance: U256::from(10u64).pow(U256::from(18u64)),
        nonce: 1,
    }
}

/// `l1-hegota.json` with the wallets and a funded admin account.
async fn setup_store() -> (Store, u64) {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-hegota.json"))
        .expect("open l1-hegota genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-hegota genesis");
    genesis.alloc.extend([
        (SLOT_WALLET, wallet(slot_wallet_code())),
        (DRAINING_WALLET, wallet(draining_wallet_code())),
        (PLAIN_WALLET, wallet(Bytes::from_static(&APPROVE))),
        (RECOVERING_WALLET, wallet(recovering_wallet_code())),
        (
            admin(),
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(10u64).pow(U256::from(18u64)),
                nonce: 0,
            },
        ),
    ]);
    let chain_id = genesis.config.chain_id;
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    (store, chain_id)
}

fn verify_frame(sender: Address) -> Frame {
    Frame {
        mode: u8::from(FrameMode::Verify),
        flags: APPROVE_EXECUTION_AND_PAYMENT,
        target: sender,
        gas_limit: 45_000,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::new(),
    }
}

fn expiry_frame(deadline: u64) -> Frame {
    Frame {
        mode: u8::from(FrameMode::Verify),
        flags: 0,
        target: FRAME_TX_EXPIRY_VERIFIER,
        gas_limit: 10_000,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::copy_from_slice(&deadline.to_be_bytes()),
    }
}

/// A frame transaction of the wallet `sender` that pays for itself, at its
/// genesis nonce, with a `max_fee` of `fee` for every unit of its `max_gas`.
fn self_paying(chain_id: u64, sender: Address, frames: Vec<Frame>, fee: u64) -> Transaction {
    let mut tx = FrameTransaction {
        chain_id: U256::from(chain_id),
        nonce_keys: vec![],
        nonce: 1,
        sender,
        frames,
        max_priority_fee_per_gas: U256::from(GWEI),
        ..Default::default()
    };
    tx.max_fee = U256::from(fee) * U256::from(tx.max_gas());
    Transaction::FrameTransaction(tx)
}

fn plain(chain_id: u64, sender: Address) -> Transaction {
    self_paying(chain_id, sender, vec![verify_frame(sender)], 10 * GWEI)
}

/// Builds on `parent`, from a pool of its own, a block whose only transaction is
/// `tx`, and imports it. The transactions under test stay in the other pool.
async fn block_with(store: &Store, parent: &BlockHeader, tx: Transaction) -> Block {
    block_with_gas_ceil(store, parent, tx, DEFAULT_BUILDER_GAS_CEIL).await
}

/// [`block_with`], with its builder aiming its gas limit at `gas_ceil`.
async fn block_with_gas_ceil(
    store: &Store,
    parent: &BlockHeader,
    tx: Transaction,
    gas_ceil: u64,
) -> Block {
    let builder = Blockchain::new(store.clone(), BlockchainOptions::default());
    builder
        .add_transaction_to_pool(tx)
        .await
        .expect("the transaction enters the builder's pool");
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(parent.number + 1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let built = builder.build_payload(payload).unwrap();
    assert!(
        built.receipts.iter().all(|receipt| receipt.succeeded),
        "the block's transaction must succeed: {:?}",
        built.receipts
    );
    assert_eq!(built.payload.body.transactions.len(), 1);
    builder
        .add_block(built.payload.clone())
        .expect("the block imports");
    built.payload
}

/// A block whose only transaction is the admin's call of `to` with `data`.
async fn block_calling(
    store: &Store,
    parent: &BlockHeader,
    chain_id: u64,
    admin_nonce: u64,
    to: Address,
    data: Bytes,
) -> Block {
    block_with(
        store,
        parent,
        admin_call(chain_id, admin_nonce, to, data).await,
    )
    .await
}

/// The admin's call of `to` with `data`, signed.
async fn admin_call(chain_id: u64, admin_nonce: u64, to: Address, data: Bytes) -> Transaction {
    let signer: Signer = LocalSigner::new(SecretKey::from_slice(&ADMIN_KEY).unwrap()).into();
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce: admin_nonce,
        max_priority_fee_per_gas: GWEI,
        max_fee_per_gas: 10 * GWEI,
        gas_limit: 200_000,
        to: TxKind::Call(to),
        data,
        ..Default::default()
    });
    tx.sign_inplace(&signer).await.unwrap();
    tx
}

fn pending(pool: &Blockchain, hash: H256) -> bool {
    pool.mempool
        .get_mempool_transaction_by_hash(hash)
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn revalidation_evicts_a_sender_whose_read_storage_balance_or_nonce_moved() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let slot_reader = pool
        .add_transaction_to_pool(plain(chain_id, SLOT_WALLET))
        .await
        .expect("a sender approving on its slot 0");
    let drained = pool
        .add_transaction_to_pool(plain(chain_id, DRAINING_WALLET))
        .await
        .expect("a funded sender");
    let untouched = pool
        .add_transaction_to_pool(plain(chain_id, PLAIN_WALLET))
        .await
        .expect("a sender no block below touches");
    // The validation prefix of the first read its sender's slot 0.
    let slot_zero = StorageDependency {
        address: SLOT_WALLET,
        slot: H256::zero(),
    };
    assert_eq!(
        pool.mempool
            .frame_tx_storage_dependencies(&slot_reader)
            .unwrap(),
        Some(vec![slot_zero])
    );
    assert_eq!(
        pool.mempool.frame_txs_reading(slot_zero).unwrap(),
        [slot_reader]
    );

    // A block that writes the slot the prefix read: its VERIFY frame no longer
    // approves.
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        SLOT_WALLET,
        Bytes::copy_from_slice(H256::from_low_u64_be(1).as_bytes()),
    )
    .await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        !pending(&pool, slot_reader),
        "a sender whose read slot changed stayed pending"
    );
    assert!(
        pool.mempool
            .frame_txs_reading(slot_zero)
            .unwrap()
            .is_empty()
    );
    assert!(pending(&pool, drained) && pending(&pool, untouched));

    // A block that empties a sender's balance, its nonce unchanged.
    let block = block_calling(
        &store,
        &block.header,
        chain_id,
        1,
        DRAINING_WALLET,
        Bytes::from_static(&[0x01]),
    )
    .await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        !pending(&pool, drained),
        "a sender that can no longer cover max_fee stayed pending"
    );
    assert!(pending(&pool, untouched));

    // A block that includes another transaction of a sender at the same nonce,
    // which moves its nonce past the pending one's.
    let sibling = self_paying(
        chain_id,
        PLAIN_WALLET,
        vec![verify_frame(PLAIN_WALLET)],
        20 * GWEI,
    );
    assert_ne!(sibling.hash(&ethrex_crypto::NativeCrypto), untouched);
    let block = block_with(&store, &block.header, sibling).await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        !pending(&pool, untouched),
        "a sender whose nonce moved stayed pending"
    );
    assert_eq!(pool.mempool.status().unwrap(), 0);
}

/// [`plain`], with a body frame declaring `state_gas` of state gas.
fn reserving_state_gas(chain_id: u64, sender: Address, state_gas: u64) -> Transaction {
    let body = Frame {
        mode: u8::from(FrameMode::Default),
        flags: 0,
        target: Address::repeat_byte(0xEE),
        gas_limit: 21_000,
        state_gas_limit: state_gas,
        value: U256::zero(),
        data: Bytes::new(),
    };
    self_paying(
        chain_id,
        sender,
        vec![verify_frame(sender), body],
        10 * GWEI,
    )
}

#[tokio::test]
async fn revalidation_evicts_a_transaction_whose_budget_no_longer_fits_the_heads_gas_limit() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let (over, under) = (genesis.gas_limit - 20_000, genesis.gas_limit - 30_000);
    let evicted = pool
        .add_transaction_to_pool(reserving_state_gas(chain_id, PLAIN_WALLET, over))
        .await
        .expect("a state budget within the genesis gas limit");
    let kept = pool
        .add_transaction_to_pool(reserving_state_gas(chain_id, SLOT_WALLET, under))
        .await
        .expect("a state budget within the genesis gas limit");

    // A builder aiming below the parent's gas limit lowers it by the most a block
    // may, to between the two budgets.
    let unrelated = admin_call(chain_id, 0, Address::repeat_byte(0xEE), Bytes::new()).await;
    let block = block_with_gas_ceil(&store, &genesis, unrelated, 0).await;
    assert!(
        under <= block.header.gas_limit && block.header.gas_limit < over,
        "the head's gas limit {} is not between the budgets",
        block.header.gas_limit
    );
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        !pending(&pool, evicted),
        "a state budget past the head's gas limit stayed pending"
    );
    assert!(
        pending(&pool, kept),
        "a state budget within the head's gas limit was evicted"
    );
}

/// A frame transaction of the wallet `sender` declaring a tip of `tip_cap`, whose
/// `max_fee` covers `base_fee` and then `tip` on each unit of its `max_gas`.
fn paying(chain_id: u64, sender: Address, base_fee: u64, tip: u64, tip_cap: u64) -> Transaction {
    let mut tx = FrameTransaction {
        chain_id: U256::from(chain_id),
        nonce: 1,
        sender,
        frames: vec![verify_frame(sender)],
        max_priority_fee_per_gas: U256::from(tip_cap),
        ..Default::default()
    };
    tx.max_fee = U256::from(tx.max_gas()) * U256::from(base_fee + tip);
    Transaction::FrameTransaction(tx)
}

/// EIP-8141 §Replacement and Eviction: under pressure the pool evicts the frame
/// transaction whose budget pays the lowest tip per gas at the base fee of the
/// current head, not the lowest tip it declares.
#[tokio::test]
async fn eviction_ranks_frame_transactions_by_the_tip_paid_at_the_heads_base_fee() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            max_mempool_size: 2,
            ..Default::default()
        },
    );
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        Address::repeat_byte(0xEE),
        Bytes::new(),
    )
    .await;
    apply_fork_choice(
        &store,
        block.header.hash(),
        H256::zero(),
        H256::zero(),
        None,
    )
    .await
    .expect("the head moves to the block");
    let base_fee = block.header.base_fee_per_gas.expect("a base fee");
    assert!(base_fee >= GWEI / 2);

    let one_gwei = pool
        .add_transaction_to_pool(paying(chain_id, PLAIN_WALLET, base_fee, GWEI, GWEI))
        .await
        .expect("a tip of one gwei");
    // Declares ten gwei but pays half of one at the head's base fee; at a base fee
    // of zero its budget would pay more than one.
    let capped = pool
        .add_transaction_to_pool(paying(chain_id, SLOT_WALLET, base_fee, GWEI / 2, 10 * GWEI))
        .await
        .expect("a tip of half a gwei");
    pool.add_transaction_to_pool(plain(chain_id, DRAINING_WALLET))
        .await
        .expect("a third transaction, past the pool's size");
    assert!(
        !pending(&pool, capped),
        "the frame transaction paying the lowest tip at the head's base fee stayed"
    );
    assert!(pending(&pool, one_gwei));
}

/// The tip per gas `tx`'s budget pays at base fee `base_fee` and no blob base fee.
fn tip_at(tx: &Transaction, base_fee: u64) -> U256 {
    let Transaction::FrameTransaction(tx) = tx else {
        unreachable!("a frame transaction")
    };
    let budget = tx
        .fee_budget(U256::from(base_fee), U256::zero())
        .expect("the base fee is covered");
    budget.gas_price - U256::from(base_fee)
}

/// EIP-8141 §Replacement and Eviction: pool pressure that arises before any
/// revalidation has run, right after the node starts, ranks frame transactions at the
/// base fee of the head, never at fees no head was noted for.
#[tokio::test]
async fn eviction_before_any_revalidation_ranks_at_the_heads_base_fee() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            max_mempool_size: 2,
            ..Default::default()
        },
    );
    let base_fee = store
        .get_block_header(0)
        .unwrap()
        .unwrap()
        .base_fee_per_gas
        .expect("a base fee");
    let one_gwei = paying(chain_id, PLAIN_WALLET, base_fee, GWEI, GWEI);
    let capped = paying(chain_id, SLOT_WALLET, base_fee, GWEI / 2, 10 * GWEI);
    // At the head's base fee the capped one pays less; at a base fee of zero, more.
    assert!(tip_at(&capped, base_fee) < tip_at(&one_gwei, base_fee));
    assert!(tip_at(&capped, 0) > tip_at(&one_gwei, 0));

    let one_gwei = pool
        .add_transaction_to_pool(one_gwei)
        .await
        .expect("a tip of one gwei");
    let capped = pool
        .add_transaction_to_pool(capped)
        .await
        .expect("a tip of half a gwei");
    pool.add_transaction_to_pool(plain(chain_id, DRAINING_WALLET))
        .await
        .expect("a third transaction, past the pool's size");
    assert!(
        !pending(&pool, capped),
        "the frame transaction paying the lowest tip at the head's base fee stayed"
    );
    assert!(pending(&pool, one_gwei));
}

/// EIP-8141 §Replacement and Eviction: pool pressure that arises once a new head is
/// published, before its revalidation, ranks frame transactions at the new head's base
/// fee, not at the base fee of the head the pool last revalidated against.
#[tokio::test]
async fn eviction_after_a_new_head_ranks_at_its_base_fee_before_its_revalidation() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            max_mempool_size: 2,
            ..Default::default()
        },
    );
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let old_base_fee = genesis.base_fee_per_gas.expect("a base fee");
    // A tip capped at three tenths of a gwei, which its budget pays at either head, and
    // a budget paying a fifth of a gwei over the old head's base fee, and more at the
    // new head's lower one.
    let capped = paying(chain_id, PLAIN_WALLET, old_base_fee, GWEI, 3 * GWEI / 10);
    let budgeted = paying(chain_id, SLOT_WALLET, old_base_fee, GWEI / 5, 10 * GWEI);
    let capped = pool
        .add_transaction_to_pool(capped.clone())
        .await
        .map(|hash| (hash, capped))
        .expect("a tip capped at three tenths of a gwei");
    let budgeted = pool
        .add_transaction_to_pool(budgeted.clone())
        .await
        .map(|hash| (hash, budgeted))
        .expect("a fifth of a gwei over the base fee");
    let genesis_block = Block::new(
        genesis.clone(),
        store.get_block_body(0).await.unwrap().unwrap(),
    );
    pool.revalidate_frame_txs_after_block(&genesis_block)
        .unwrap();

    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        Address::repeat_byte(0xEE),
        Bytes::new(),
    )
    .await;
    let new_base_fee = block.header.base_fee_per_gas.expect("a base fee");
    assert!(tip_at(&budgeted.1, old_base_fee) < tip_at(&capped.1, old_base_fee));
    assert!(tip_at(&budgeted.1, new_base_fee) > tip_at(&capped.1, new_base_fee));
    apply_fork_choice(
        &store,
        block.header.hash(),
        H256::zero(),
        H256::zero(),
        None,
    )
    .await
    .expect("the head moves to the block");

    pool.add_transaction_to_pool(plain(chain_id, DRAINING_WALLET))
        .await
        .expect("a third transaction, past the pool's size");
    assert!(
        !pending(&pool, capped.0),
        "the frame transaction paying the lowest tip at the new head's base fee stayed"
    );
    assert!(pending(&pool, budgeted.0));
}

#[tokio::test]
async fn revalidation_keeps_a_deadline_at_the_head_and_drops_one_behind_it() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis = store.get_block_header(0).unwrap().unwrap();
    // Due at the first block's timestamp.
    let deadline = genesis.timestamp + 12;
    let hash = pool
        .add_transaction_to_pool(self_paying(
            chain_id,
            PLAIN_WALLET,
            vec![expiry_frame(deadline), verify_frame(PLAIN_WALLET)],
            10 * GWEI,
        ))
        .await
        .expect("a deadline ahead of the head");
    let unrelated = Bytes::from_static(&[0x01]);

    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        Address::repeat_byte(0xEE),
        unrelated.clone(),
    )
    .await;
    assert_eq!(block.header.timestamp, deadline);
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        pending(&pool, hash),
        "a deadline equal to the head's timestamp was dropped"
    );

    let block = block_calling(
        &store,
        &block.header,
        chain_id,
        1,
        Address::repeat_byte(0xEE),
        unrelated,
    )
    .await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        !pending(&pool, hash),
        "a deadline behind the head's timestamp stayed pending"
    );
}

/// EIP-8141 §Validation Prefix and §Replacement and Eviction: a frame transaction
/// enters the pool only while the head it was validated against is still the head,
/// so the revalidation of a newer head cannot miss it. When the head moves while it
/// is being validated, it is validated again against the new one; when the head
/// keeps moving, it is refused with an error that is no grounds to disconnect, and
/// neither enters the pool nor displaces the pending transaction it would replace.
#[tokio::test]
async fn a_frame_transaction_enters_the_pool_only_at_the_head_it_was_validated_against() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store, BlockchainOptions::default());

    let validations = std::cell::Cell::new(0);
    let hash = pool
        .add_transaction_to_pool_moving_the_head_for_testing(plain(chain_id, PLAIN_WALLET), &|| {
            validations.set(validations.get() + 1);
            if validations.get() == 1 {
                pool.invalidate_fcu_pool_maintenance();
            }
        })
        .expect("validated again against the new head");
    assert_eq!(
        validations.get(),
        2,
        "not validated again after the head moved"
    );
    assert!(pending(&pool, hash));

    // Twice the fees: a replacement the pool would take at a head that stood still.
    let Transaction::FrameTransaction(mut replacement) = self_paying(
        chain_id,
        PLAIN_WALLET,
        vec![verify_frame(PLAIN_WALLET)],
        20 * GWEI,
    ) else {
        unreachable!("a frame transaction")
    };
    replacement.max_priority_fee_per_gas = U256::from(2 * GWEI);
    let replacement = Transaction::FrameTransaction(replacement);
    let replacement_hash = replacement.hash(&ethrex_crypto::NativeCrypto);
    let validations = std::cell::Cell::new(0);
    let error = pool
        .add_transaction_to_pool_moving_the_head_for_testing(replacement.clone(), &|| {
            validations.set(validations.get() + 1);
            pool.invalidate_fcu_pool_maintenance();
        })
        .expect_err("the head never stood still");
    assert!(
        matches!(error, MempoolError::FrameTxHeadChanged) && !error.proves_frame_tx_invalid(),
        "{error:?}"
    );
    assert_eq!(validations.get(), 3);
    assert!(
        pending(&pool, hash) && !pending(&pool, replacement_hash),
        "a replacement validated against a head that moved displaced the pending transaction"
    );
    pool.add_transaction_to_pool_sync(replacement)
        .expect("the replacement at a head that stands still");
    assert!(!pending(&pool, hash) && pending(&pool, replacement_hash));
}

/// EIP-8141 §Validation Prefix: admission reads the sender's nonce and balance at
/// the block it validates the transaction against, by that block's hash, never at
/// whichever block is canonical at its number when the account is read. Against a
/// block that is not canonical at its number, the sender's state in that block
/// decides.
#[tokio::test]
async fn admission_reads_the_sender_at_the_block_it_validates_against() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis = store.get_block_header(0).unwrap().unwrap();
    // Imported, not made canonical: it empties the sender's balance, its nonce unchanged.
    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        DRAINING_WALLET,
        Bytes::from_static(&[0x01]),
    )
    .await;
    assert_ne!(
        store
            .get_canonical_block_hash_sync(block.header.number)
            .unwrap(),
        Some(block.header.hash()),
        "the block is canonical at its number"
    );

    let result = pool.validate_transaction_against_header_for_testing(
        &plain(chain_id, DRAINING_WALLET),
        DRAINING_WALLET,
        block.header,
    );
    assert!(
        matches!(result, Err(MempoolError::NotEnoughBalance)),
        "the sender was read elsewhere than at the block validated against: {result:?}"
    );
}

/// A frame transaction validated against a head that stops being the canonical head
/// before it is inserted is validated again against the new one, even when nothing
/// advanced the FCU maintenance generation meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_transaction_is_validated_again_when_the_canonical_head_moves() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        Address::repeat_byte(0xEE),
        Bytes::new(),
    )
    .await;
    assert_eq!(
        store.get_latest_block_number().unwrap(),
        0,
        "the block is already the head"
    );

    let validations = std::cell::Cell::new(0);
    let hash = pool
        .add_transaction_to_pool_moving_the_head_for_testing(plain(chain_id, PLAIN_WALLET), &|| {
            validations.set(validations.get() + 1);
            if validations.get() == 1 {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(apply_fork_choice(
                        &store,
                        block.header.hash(),
                        H256::zero(),
                        H256::zero(),
                        None,
                    ))
                })
                .expect("the head moves to the block");
            }
        })
        .expect("validated again against the new head");
    assert_eq!(
        validations.get(),
        2,
        "not validated again after the canonical head moved"
    );
    assert!(pending(&pool, hash));
}

/// Starts, on a thread of its own, a fork choice to `new_head`, and returns once the
/// fork choice waits to publish it, on the hold the caller keeps on the latest head,
/// with the receiver of its outcome.
fn fork_choice_waiting_on_the_hold(
    store: &Store,
    runtime: &tokio::runtime::Handle,
    new_head: H256,
) -> std::sync::mpsc::Receiver<Result<BlockHeader, InvalidForkChoice>> {
    use std::time::{Duration, Instant};
    let (fork_choice_store, runtime) = (store.clone(), runtime.clone());
    let (done, outcome) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = runtime.block_on(apply_fork_choice(
            &fork_choice_store,
            new_head,
            H256::zero(),
            H256::zero(),
            None,
        ));
        done.send(result)
            .expect("the test waits for the fork choice");
    });
    // The fork choice commits the block, then waits on the hold to publish it.
    let deadline = Instant::now() + Duration::from_secs(60);
    while store.head_publications_waiting() == 0 {
        assert!(
            Instant::now() < deadline,
            "the fork choice never waited to publish its head"
        );
        std::thread::yield_now();
    }
    outcome
}

/// The outcome of the fork choice `outcome` receives, which must finish once the hold on
/// the latest head is released.
fn published(outcome: std::sync::mpsc::Receiver<Result<BlockHeader, InvalidForkChoice>>) {
    outcome
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the fork choice publishes once the hold is released")
        .expect("the head moves to the block");
}

/// No new head is published between the last check of the head a frame transaction
/// was validated against and its insertion: a fork choice publishing a head meanwhile
/// waits until the transaction is pooled, so it never enters the pool, displacing what
/// it replaces, once a head it was not validated against is current.
#[tokio::test(flavor = "multi_thread")]
async fn no_head_is_published_between_the_head_check_and_the_insertion() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        Address::repeat_byte(0xEE),
        Bytes::new(),
    )
    .await;
    assert_eq!(
        store.get_latest_block_number().unwrap(),
        0,
        "the block is already the head"
    );

    let runtime = tokio::runtime::Handle::current();
    let fork_choice = std::cell::RefCell::new(None);
    let head_at_insertion = std::cell::Cell::new(None);
    let hash = pool
        .add_transaction_to_pool_before_insertion_for_testing(
            plain(chain_id, PLAIN_WALLET),
            &|| {
                fork_choice.replace(Some(fork_choice_waiting_on_the_hold(
                    &store,
                    &runtime,
                    block.header.hash(),
                )));
                head_at_insertion.set(Some(store.get_latest_block_header().hash()));
            },
        )
        .expect("pooled at the head it was validated against");
    assert_eq!(
        head_at_insertion.get(),
        Some(genesis.hash()),
        "a new head was published between the head check and the insertion"
    );
    published(fork_choice.take().expect("the fork choice started"));
    assert_eq!(store.get_latest_block_header().hash(), block.header.hash());
    assert_eq!(store.head_publications_waiting(), 0);
    assert!(pending(&pool, hash));
}

/// A transaction of any type, not only a frame one, notes for eviction the fees of the
/// head it holds from the read of those fees through its insertion: a fork choice
/// publishing another head in between waits until the transaction is pooled, so the
/// pool never notes the fees of a head no longer current after the new head's, and the
/// next insertion notes the new head's.
#[tokio::test(flavor = "multi_thread")]
async fn a_regular_insertion_notes_the_fees_of_the_head_it_holds() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_calling(
        &store,
        &genesis,
        chain_id,
        0,
        Address::repeat_byte(0xEE),
        Bytes::new(),
    )
    .await;
    let base_fee = |header: &BlockHeader| U256::from(header.base_fee_per_gas.unwrap());
    assert_ne!(base_fee(&genesis), base_fee(&block.header));

    let runtime = tokio::runtime::Handle::current();
    let fork_choice = std::cell::RefCell::new(None);
    let head_at_insertion = std::cell::Cell::new(None);
    let transfer = admin_call(chain_id, 0, Address::repeat_byte(0xDD), Bytes::new()).await;
    pool.add_transaction_to_pool_before_insertion_for_testing(transfer, &|| {
        fork_choice.replace(Some(fork_choice_waiting_on_the_hold(
            &store,
            &runtime,
            block.header.hash(),
        )));
        head_at_insertion.set(Some(store.get_latest_block_header().hash()));
    })
    .expect("pooled at the head whose fees it read");
    assert_eq!(head_at_insertion.get(), Some(genesis.hash()));
    assert_eq!(pool.mempool.head_base_fees().unwrap().0, base_fee(&genesis));

    published(fork_choice.take().expect("the fork choice started"));
    assert_eq!(store.get_latest_block_header().hash(), block.header.hash());
    pool.add_transaction_to_pool(
        admin_call(chain_id, 1, Address::repeat_byte(0xDD), Bytes::new()).await,
    )
    .await
    .expect("the admin's next nonce");
    assert_eq!(
        pool.mempool.head_base_fees().unwrap().0,
        base_fee(&block.header)
    );
}

#[tokio::test]
async fn a_verify_frame_calling_ecrecover_is_rejected() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store, BlockchainOptions::default());
    let result = pool
        .add_transaction_to_pool(plain(chain_id, RECOVERING_WALLET))
        .await;
    let Err(MempoolError::FrameTxValidationFailed(reason)) = &result else {
        panic!("a VERIFY frame calling ecrecover was not rejected: {result:?}");
    };
    assert!(
        reason.contains("StaticCallOutsidePureContext"),
        "rejected for another reason: {reason}"
    );
    assert!(!result.unwrap_err().proves_frame_tx_invalid());
    // A wallet that approves without the call is admitted.
    pool.add_transaction_to_pool(plain(chain_id, PLAIN_WALLET))
        .await
        .expect("a plain wallet");
}
