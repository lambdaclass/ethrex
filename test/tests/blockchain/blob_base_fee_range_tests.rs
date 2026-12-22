//! Blocks whose blob base fee is past 64 bits, and past 256.
//!
//! EIP-4844 puts no ceiling on the blob base fee: it grows by a factor of e with every update
//! fraction of excess blob gas, so it is past 64 bits from 45 fractions on and past 256 from
//! 178 on. Only blob gas and `BLOBBASEFEE` use it, so at any fee a block without either is
//! built, validated and executed as at a fee of 1.

use std::{collections::BTreeMap, fs::File, io::BufReader, path::PathBuf, str::FromStr};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    error::{ChainError, InvalidBlockError},
    payload::{BuildPayloadArgs, PayloadBuildContext, TransactionQueue, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::GAS_PER_BLOB,
    types::{
        BYTES_PER_BLOB, BlobsBundle, Block, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction,
        EIP4844Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
        InvalidBlockHeaderError, Transaction, TxKind, calculate_base_fee_per_blob_gas,
        kzg_commitment_to_versioned_hash,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;

/// Every fork through Osaka, and through Hegota, active at genesis.
const GENESIS_FILES: [&str; 2] = ["l1.json", "l1-hegota.json"];
const RECIPIENT: Address = Address::repeat_byte(0xBE);
/// Runs `BLOBBASEFEE POP STOP`.
const BLOB_BASE_FEE_READER: Address = Address::repeat_byte(0xDD);

fn signers() -> Vec<Signer> {
    include_str!("../../../fixtures/keys/private_keys_l1.txt")
        .lines()
        .take(3)
        .map(|line| {
            let key = SecretKey::from_str(line.trim().trim_start_matches("0x")).unwrap();
            LocalSigner::new(key).into()
        })
        .collect()
}

/// A chain at genesis, whose excess blob gas is `fractions` update fractions and where the
/// signers can pay for blob gas at any blob base fee.
struct Chain {
    genesis: Genesis,
    store: Store,
    blockchain: Blockchain,
}

impl Chain {
    async fn new(genesis_file: &str, fractions: u64) -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/genesis")
            .join(genesis_file);
        let mut genesis: Genesis =
            serde_json::from_reader(BufReader::new(File::open(path).unwrap())).unwrap();
        let schedule = genesis.config.get_fork_blob_schedule(genesis.timestamp);
        genesis.excess_blob_gas = Some(fractions * schedule.unwrap().base_fee_update_fraction);
        let account = |balance: U256, code: &'static [u8]| GenesisAccount {
            code: Bytes::from_static(code),
            storage: BTreeMap::new(),
            balance,
            nonce: 0,
        };
        for signer in signers() {
            let address = signer.address();
            genesis.alloc.insert(address, account(U256::MAX >> 1, &[]));
        }
        let reader = account(U256::zero(), &[0x4A, 0x50, 0x00]);
        genesis.alloc.insert(BLOB_BASE_FEE_READER, reader);
        Self::from_genesis(genesis).await
    }

    async fn from_genesis(genesis: Genesis) -> Self {
        let mut store = Store::new("store.db", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let blockchain = Blockchain::default_with_store(store.clone());
        Self {
            genesis,
            store,
            blockchain,
        }
    }

    /// An unfilled block on top of genesis.
    fn payload(&self) -> Block {
        self.try_payload().expect("create the payload")
    }

    fn try_payload(&self) -> Result<Block, ChainError> {
        let parent = self.store.get_block_header(0).unwrap().unwrap();
        let timestamp = parent.timestamp + 12;
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp,
            fee_recipient: H160::repeat_byte(0xFE),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: self
                .genesis
                .config
                .is_amsterdam_activated(timestamp)
                .then_some(1),
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        create_payload(&args, &self.store, Bytes::new())
    }

    /// The blob base fee of `block`, `U256::MAX` when it does not fit in 256 bits.
    fn blob_base_fee(&self, block: &Block) -> U256 {
        let schedule = self
            .genesis
            .config
            .get_fork_blob_schedule(block.header.timestamp);
        calculate_base_fee_per_blob_gas(
            block.header.excess_blob_gas.unwrap(),
            schedule.unwrap().base_fee_update_fraction,
        )
    }

    async fn call(&self, signer: &Signer, to: Address, tip: u64) -> Transaction {
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: self.genesis.config.chain_id,
            max_priority_fee_per_gas: tip,
            max_fee_per_gas: 10_000_000_000,
            gas_limit: 250_000,
            to: TxKind::Call(to),
            ..Default::default()
        });
        tx.sign_inplace(signer).await.unwrap();
        tx
    }

    /// Pools a transaction of `signer` with one blob, whose gas it pays up to
    /// `max_fee_per_blob_gas` for.
    async fn pool_blob_tx(&self, signer: &Signer, max_fee_per_blob_gas: U256) -> H256 {
        let bundle = BlobsBundle::create_from_blobs(&vec![[0; BYTES_PER_BLOB]], Some(1)).unwrap();
        let mut tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id: self.genesis.config.chain_id,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 10_000_000_000,
            gas: 250_000,
            to: RECIPIENT,
            max_fee_per_blob_gas,
            blob_versioned_hashes: vec![kzg_commitment_to_versioned_hash(&bundle.commitments[0])],
            ..Default::default()
        });
        tx.sign_inplace(signer).await.unwrap();
        self.blockchain
            .add_blob_transaction_to_pool(tx, bundle)
            .await
            .expect("pool the blob transaction")
    }

    async fn pool(&self, tx: Transaction) -> H256 {
        self.blockchain
            .add_transaction_to_pool(tx)
            .await
            .expect("pool the transaction")
    }

    /// The hashes of the plain and of the blob transactions the pool hands the builder of
    /// `payload`, before any of them is executed.
    fn suitable(&self, payload: &Block) -> (Vec<H256>, Vec<H256>) {
        let kind = &self.blockchain.options.r#type;
        let mut context = PayloadBuildContext::new(payload.clone(), &self.store, kind).unwrap();
        let (plain, blob) = self
            .blockchain
            .fetch_mempool_transactions(&mut context)
            .expect("filter the pool");
        // Each signer has a single transaction, the head of its queue.
        let hashes = |mut queue: TransactionQueue| {
            let mut hashes = Vec::new();
            while let Some(head) = queue.peek() {
                hashes.push(head.tx.hash(&NativeCrypto));
                queue.pop();
            }
            hashes
        };
        (hashes(plain), hashes(blob))
    }

    /// Fills `payload` from the pool, checks that another node validates and executes the
    /// block, one transaction after another and through the pipeline, and returns the hashes
    /// of the transactions it includes.
    async fn build_and_import(&self, payload: Block) -> (Block, Vec<H256>) {
        let block = self
            .blockchain
            .build_payload(payload)
            .expect("build the payload")
            .payload;
        for pipelined in [false, true] {
            let importer = Self::from_genesis(self.genesis.clone()).await.blockchain;
            if pipelined {
                importer.add_block_pipeline(block.clone(), None)
            } else {
                importer.add_block(block.clone())
            }
            .unwrap_or_else(|e| panic!("import the block (pipelined: {pipelined}): {e}"));
        }
        let included = block.body.transactions.iter();
        let included = included.map(|tx| tx.hash(&NativeCrypto)).collect();
        (block, included)
    }
}

/// At a blob base fee of 74 bits a payload takes the pool's plain transactions, and of its
/// blob transactions exactly those whose cap covers the fee, compared in full.
#[tokio::test]
async fn a_payload_past_a_64_bit_blob_base_fee_is_filled_from_the_pool() {
    for genesis_file in GENESIS_FILES {
        let chain = Chain::new(genesis_file, 51).await;
        let signers = signers();
        let payload = chain.payload();
        let fee = chain.blob_base_fee(&payload);
        assert_eq!(fee.bits(), 74, "{genesis_file}");

        let plain = chain
            .pool(chain.call(&signers[0], RECIPIENT, 1).await)
            .await;
        let covering = chain.pool_blob_tx(&signers[1], fee).await;
        let below = chain.pool_blob_tx(&signers[2], fee - 1).await;
        assert_eq!(
            chain.suitable(&payload),
            (vec![plain], vec![covering]),
            "{genesis_file}"
        );

        let (block, included) = chain.build_and_import(payload).await;
        assert!(included.contains(&plain), "{genesis_file}: plain");
        assert!(included.contains(&covering), "{genesis_file}: covering");
        assert!(!included.contains(&below), "{genesis_file}: below");
        assert_eq!(included.len(), 2, "{genesis_file}");
        assert_eq!(
            block.header.blob_gas_used,
            Some(u64::from(GAS_PER_BLOB)),
            "{genesis_file}"
        );
    }
}

/// At a blob base fee that does not fit in 256 bits, from the block's validation to its
/// execution, an empty block and one with a plain transaction are blocks like any other.
#[tokio::test]
async fn blocks_past_a_256_bit_blob_base_fee_execute_without_blob_gas() {
    for genesis_file in GENESIS_FILES {
        let chain = Chain::new(genesis_file, 180).await;
        let payload = chain.payload();
        assert_eq!(chain.blob_base_fee(&payload), U256::MAX, "{genesis_file}");

        let (_, included) = chain.build_and_import(payload.clone()).await;
        assert!(included.is_empty(), "{genesis_file}");

        let plain = chain
            .pool(chain.call(&signers()[0], RECIPIENT, 1).await)
            .await;
        let (_, included) = chain.build_and_import(payload).await;
        assert_eq!(included, [plain], "{genesis_file}");
    }
}

/// No payload is built on a block whose excess blob gas and blob gas used pass 64 bits, which
/// no block can follow. At their last sum that fits, the chain goes on.
#[tokio::test]
async fn no_payload_is_built_on_a_blob_gas_sum_past_64_bits() {
    for genesis_file in GENESIS_FILES {
        let mut genesis = Chain::new(genesis_file, 0).await.genesis;
        genesis.blob_gas_used = Some(u64::from(GAS_PER_BLOB));
        genesis.excess_blob_gas = Some(u64::MAX - u64::from(GAS_PER_BLOB));
        let chain = Chain::from_genesis(genesis.clone()).await;
        let (_, included) = chain.build_and_import(chain.payload()).await;
        assert!(included.is_empty(), "{genesis_file}");

        genesis.excess_blob_gas = genesis.excess_blob_gas.map(|excess| excess + 1);
        let chain = Chain::from_genesis(genesis).await;
        assert!(
            matches!(
                chain.try_payload(),
                Err(ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::ExcessBlobGasIncorrect
                )))
            ),
            "{genesis_file}"
        );
    }
}

/// At a blob base fee that does not fit in 256 bits, a transaction that needs the fee, to pay
/// for its blobs or to run `BLOBBASEFEE`, is in no block. The builder leaves it out without a
/// trace on the block it builds, although it runs the reader first, for its higher tip.
#[tokio::test]
async fn transactions_that_need_a_blob_base_fee_past_256_bits_are_left_out() {
    for genesis_file in GENESIS_FILES {
        let chain = Chain::new(genesis_file, 180).await;
        let signers = signers();
        let payload = chain.payload();

        let plain = chain
            .pool(chain.call(&signers[0], RECIPIENT, 1).await)
            .await;
        let reader = chain
            .call(&signers[1], BLOB_BASE_FEE_READER, 1_000_000_000)
            .await;
        chain.pool(reader.clone()).await;
        chain
            .pool_blob_tx(&signers[2], (U256::MAX >> 2) / GAS_PER_BLOB)
            .await;

        let (_, included) = chain.build_and_import(payload.clone()).await;
        assert_eq!(included, [plain], "{genesis_file}");

        let error = chain
            .blockchain
            .build_payload_with_transactions(payload, vec![reader])
            .expect_err("no block can include the reader");
        assert!(
            error.to_string().contains("does not fit in 256 bits"),
            "{genesis_file}: {error}"
        );
    }
}
