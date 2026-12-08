//! EIP-8151 signer dependencies of pending frame transactions, from admission
//! through post-block revalidation.
//!
//! Each account here runs a wallet whose VERIFY frame recovers, with `ecrecover`,
//! the signature stored in the account's own storage, and approves when some
//! address is recovered. The pool records each recovered address as a signer
//! dependency of the transaction and limits how many pending transactions depend
//! on one address. A block that rewrites the stored signature changes the address
//! the prefix recovers, and revalidation moves the transaction's dependency with it.

use std::{collections::BTreeMap, fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    error::MempoolError,
    mempool::SignerDependency,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST, Frame, FrameMode, FrameTransaction, Genesis,
        GenesisAccount, Transaction, TxKind,
    },
    utils::keccak,
};
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_storage::{EngineType, Store};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};

const GWEI: u64 = 1_000_000_000;
const ADMIN_KEY: [u8; 32] = [0xad; 32];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

// ==================== Keys and signatures ====================

/// The digest every signature here is over. It is not a transaction's signature
/// hash, so the recoveries count against the smaller share.
fn digest() -> H256 {
    keccak(b"EIP-8151 signer dependency")
}

fn address_of(secret: &SecretKey) -> Address {
    let public = PublicKey::from_secret_key(SECP256K1, secret).serialize_uncompressed();
    Address::from_slice(&keccak(&public[1..]).as_bytes()[12..])
}

/// A signer and the four `ecrecover` input words that recover it.
struct Signature {
    signer: Address,
    words: [H256; 4],
}

fn signature(seed: u8) -> Signature {
    let secret = SecretKey::from_slice(&[seed; 32]).unwrap();
    let (recovery_id, compact) = SECP256K1
        .sign_ecdsa_recoverable(&Message::from_digest(digest().0), &secret)
        .serialize_compact();
    let v = 27 + u64::try_from(i32::from(recovery_id)).unwrap();
    Signature {
        signer: address_of(&secret),
        words: [
            digest(),
            H256::from_low_u64_be(v),
            H256::from_slice(&compact[..32]),
            H256::from_slice(&compact[32..]),
        ],
    }
}

// ==================== The wallet ====================

/// With calldata, stores its four words in slots 0-3. Without, recovers with
/// `ecrecover` the signature in slots 0-3, or `embedded` if given, and approves
/// `scope` if that recovers an address. A paymaster embeds its signature: the
/// pool lets a prefix read only the sender's storage.
fn wallet_code(scope: u8, embedded: Option<&Signature>) -> Bytes {
    let mut setter = Vec::new();
    for slot in 0u8..4 {
        // SSTORE(slot, CALLDATALOAD(32 * slot))
        setter.extend_from_slice(&[0x60, slot * 32, 0x35, 0x60, slot, 0x55]);
    }
    setter.push(0x00);

    let mut verify = vec![0x5b]; // JUMPDEST
    for slot in 0u8..4 {
        match embedded {
            // PUSH32 word
            Some(signature) => {
                verify.push(0x7f);
                verify.extend_from_slice(signature.words[usize::from(slot)].as_bytes());
            }
            // SLOAD(slot)
            None => verify.extend_from_slice(&[0x60, slot, 0x54]),
        }
        // MSTORE(32 * slot, word)
        verify.extend_from_slice(&[0x60, slot * 32, 0x52]);
    }
    // STATICCALL(0x2000, 0x01, 0, 128, 128, 32); POP; MLOAD(128) == 0
    verify.extend_from_slice(&[
        0x60, 0x20, 0x60, 0x80, 0x60, 0x80, 0x60, 0x00, 0x60, 0x01, 0x61, 0x20, 0x00, 0xfa, 0x50,
        0x60, 0x80, 0x51, 0x15,
    ]);

    // CALLDATASIZE ISZERO JUMPI(verify)
    let verify_at = 5 + setter.len();
    let mut code = vec![0x36, 0x15, 0x60, u8::try_from(verify_at).unwrap(), 0x57];
    code.extend_from_slice(&setter);
    code.extend_from_slice(&verify);
    // Past 255 bytes, a PUSH2 target.
    let fail_at = code.len() + 4 + 8;
    let [high, low] = u16::try_from(fail_at).unwrap().to_be_bytes();
    code.extend_from_slice(&[0x61, high, low, 0x57]); // JUMPI(fail)
    code.extend_from_slice(&[0x60, scope, 0x60, 0x00, 0x60, 0x00, 0xaa, 0x00]); // APPROVE(0, 0, scope)
    code.extend_from_slice(&[0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd]); // fail: REVERT(0, 0)
    assert_eq!(code[verify_at], 0x5b);
    assert_eq!(code[fail_at], 0x5b);
    code.into()
}

fn wallet(scope: u8, signature: &Signature) -> GenesisAccount {
    GenesisAccount {
        code: wallet_code(scope, None),
        storage: signature
            .words
            .iter()
            .enumerate()
            .map(|(slot, word)| (U256::from(slot), U256::from_big_endian(word.as_bytes())))
            .collect(),
        balance: U256::from(10u64).pow(U256::from(18u64)),
        nonce: 1,
    }
}

/// `l1-hegota.json` with the given wallets and a funded admin account.
async fn setup_store(wallets: Vec<(Address, GenesisAccount)>) -> (Store, u64) {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-hegota.json"))
        .expect("open l1-hegota genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-hegota genesis");
    genesis.alloc.extend(wallets);
    genesis.alloc.insert(
        address_of(&SecretKey::from_slice(&ADMIN_KEY).unwrap()),
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(10u64).pow(U256::from(18u64)),
            nonce: 0,
        },
    );
    let chain_id = genesis.config.chain_id;
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    (store, chain_id)
}

// ==================== Transactions and blocks ====================

fn verify_frame(target: Address, scope: u8) -> Frame {
    Frame {
        mode: u8::from(FrameMode::Verify),
        flags: scope,
        target: Some(target),
        gas_limit: 45_000,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::new(),
    }
}

fn frame_tx(chain_id: u64, sender: Address, frames: Vec<Frame>) -> Transaction {
    let mut tx = FrameTransaction {
        chain_id,
        nonce_keys: vec![],
        nonce: 1,
        sender,
        frames,
        max_priority_fee_per_gas: U256::from(GWEI),
        ..Default::default()
    };
    tx.max_fee = U256::from(10 * GWEI) * U256::from(tx.max_gas());
    Transaction::FrameTransaction(tx)
}

/// A frame transaction of `sender` that pays for itself.
fn self_funded(chain_id: u64, sender: Address) -> Transaction {
    frame_tx(chain_id, sender, vec![verify_frame(sender, 0x03)])
}

/// A frame transaction of `sender` that `paymaster` pays for.
fn sponsored(chain_id: u64, sender: Address, paymaster: Address) -> Transaction {
    frame_tx(
        chain_id,
        sender,
        vec![verify_frame(sender, 0x02), verify_frame(paymaster, 0x01)],
    )
}

fn other_digest(signer: Address, paymaster: Option<Address>) -> SignerDependency {
    SignerDependency {
        signer,
        over_sig_hash: false,
        paymaster,
    }
}

/// Builds on `parent`, from a pool of its own, a block whose only transaction
/// stores `signature` in `wallet`, and imports it. The frame transactions under
/// test stay pending in the other pool.
async fn block_rewriting(
    store: &Store,
    parent: &BlockHeader,
    chain_id: u64,
    nonce: u64,
    wallet: Address,
    signature: &Signature,
) -> Block {
    let signer: Signer = LocalSigner::new(SecretKey::from_slice(&ADMIN_KEY).unwrap()).into();
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: GWEI,
        max_fee_per_gas: 10 * GWEI,
        gas_limit: 200_000,
        to: TxKind::Call(wallet),
        data: signature
            .words
            .iter()
            .flat_map(|word| word.0)
            .collect::<Vec<u8>>()
            .into(),
        ..Default::default()
    });
    tx.sign_inplace(&signer).await.unwrap();
    let builder = Blockchain::new(store.clone(), BlockchainOptions::default());
    builder
        .add_transaction_to_pool(tx)
        .await
        .expect("the rewrite enters the builder's pool");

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
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let built = builder.build_payload(payload).unwrap();
    assert!(
        built.receipts.iter().all(|receipt| receipt.succeeded),
        "the rewrite must succeed: {:?}",
        built.receipts
    );
    assert_eq!(built.payload.body.transactions.len(), 1);
    builder
        .add_block(built.payload.clone())
        .expect("the block imports");
    built.payload
}

fn wallet_address(seed: u64) -> Address {
    Address::from_low_u64_be(0x8151_0000 + seed)
}

// ==================== Tests ====================

#[tokio::test]
async fn admission_records_signer_dependencies_and_limits_each_signer() {
    let shared = signature(0x11);
    let own = signature(0x12);
    let paymasters = signature(0x13);
    let limit = FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST as u64;
    let mut wallets: Vec<(Address, GenesisAccount)> = (1..=limit + 1)
        .map(|seed| (wallet_address(seed), wallet(0x03, &shared)))
        .collect();
    let sponsored_sender = wallet_address(100);
    let paymaster = wallet_address(101);
    wallets.push((sponsored_sender, wallet(0x02, &own)));
    wallets.push((
        paymaster,
        GenesisAccount {
            code: wallet_code(0x01, Some(&paymasters)),
            ..wallet(0x01, &paymasters)
        },
    ));
    let (store, chain_id) = setup_store(wallets).await;
    let pool = Blockchain::new(store, BlockchainOptions::default());

    // Every self-funded transaction recovers the shared signer, until its share is full.
    let mut hashes = Vec::new();
    for seed in 1..=limit {
        let hash = pool
            .add_transaction_to_pool(self_funded(chain_id, wallet_address(seed)))
            .await
            .expect("within the signer's share");
        assert_eq!(
            pool.mempool.frame_tx_signer_dependencies(&hash).unwrap(),
            Some(vec![other_digest(shared.signer, None)])
        );
        hashes.push(hash);
    }
    assert_eq!(
        pool.mempool
            .signer_pending_txs(shared.signer, false)
            .unwrap(),
        FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST
    );
    let result = pool
        .add_transaction_to_pool(self_funded(chain_id, wallet_address(limit + 1)))
        .await;
    assert!(
        matches!(result, Err(MempoolError::FrameTxSignerDependencyLimit)),
        "got {result:?}"
    );

    // A sponsored transaction depends on its sender's signer and, apart, on the
    // signer its paymaster's pay frame recovers.
    let hash = pool
        .add_transaction_to_pool(sponsored(chain_id, sponsored_sender, paymaster))
        .await
        .expect("a sponsored transaction");
    assert_eq!(
        pool.mempool.frame_tx_signer_dependencies(&hash).unwrap(),
        Some(vec![
            other_digest(own.signer, None),
            other_digest(paymasters.signer, Some(paymaster)),
        ])
    );

    // Removing a transaction frees its place in the share.
    pool.mempool.remove_transaction(&hashes[0]).unwrap();
    pool.add_transaction_to_pool(self_funded(chain_id, wallet_address(limit + 1)))
        .await
        .expect("a freed place");
}

#[tokio::test]
async fn revalidation_moves_a_signer_dependency_or_evicts_past_the_share() {
    let full = signature(0x21);
    let before = signature(0x22);
    let after = signature(0x23);
    let limit = FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST as u64;
    let moving = wallet_address(100);
    let mut wallets: Vec<(Address, GenesisAccount)> = (1..=limit)
        .map(|seed| (wallet_address(seed), wallet(0x03, &full)))
        .collect();
    wallets.push((moving, wallet(0x03, &before)));
    let (store, chain_id) = setup_store(wallets).await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());

    for seed in 1..=limit {
        pool.add_transaction_to_pool(self_funded(chain_id, wallet_address(seed)))
            .await
            .expect("within the signer's share");
    }
    let hash = pool
        .add_transaction_to_pool(self_funded(chain_id, moving))
        .await
        .expect("the moving transaction");
    let pending = |signer: Address| pool.mempool.signer_pending_txs(signer, false).unwrap();
    assert_eq!(pending(before.signer), 1);

    // A block makes the prefix recover another signer: the dependency moves.
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_rewriting(&store, &genesis, chain_id, 0, moving, &after).await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert_eq!(
        pool.mempool.frame_tx_signer_dependencies(&hash).unwrap(),
        Some(vec![other_digest(after.signer, None)])
    );
    assert_eq!(pending(before.signer), 0, "the old signer's place is freed");
    assert_eq!(pending(after.signer), 1);
    assert_eq!(
        pending(full.signer),
        FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST
    );

    // A block makes it recover a signer whose share is full: the transaction goes.
    let block = block_rewriting(&store, &block.header, chain_id, 1, moving, &full).await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        pool.mempool
            .get_mempool_transaction_by_hash(hash)
            .unwrap()
            .is_none(),
        "evicted past the share"
    );
    assert_eq!(pending(after.signer), 0);
    assert_eq!(
        pending(full.signer),
        FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST
    );
}
