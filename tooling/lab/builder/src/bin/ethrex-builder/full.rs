//! Canonical replay over an isolated Format v6 snapshot. Header roots and the
//! signed block, rather than any witness working set, determine acceptance.
use super::*;
use ethrex_common::{
    H256, U256,
    types::{AccountState, BlockHeader, Code, CodeMetadata, Fork},
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_vm::{EvmError, VmDatabase};
use ethrexdb::{self as db, At, EthrexStateStore, StateBranch};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone)]
struct Snapshot {
    base: StateBranch,
    codes: Arc<EthrexStateStore>,
    config: Arc<ChainConfig>,
    history: Arc<BTreeMap<u64, H256>>,
    deployed: Arc<BTreeMap<H256, Code>>,
}

fn error(e: db::DbError) -> EvmError {
    EvmError::DB(e.to_string())
}
impl VmDatabase for Snapshot {
    fn get_account_state(&self, a: Address) -> Result<Option<AccountState>, EvmError> {
        Ok(self
            .base
            .snapshot()
            .account(db::hash_address(&a.0))
            .map_err(error)?
            .map(|row| AccountState {
                nonce: row.nonce,
                balance: U256::from_big_endian(&row.balance.0),
                code_hash: H256(row.code_hash.0),
                storage_root: H256(row.storage_root.0),
            }))
    }
    fn get_storage_slot(&self, a: Address, k: H256) -> Result<Option<U256>, EvmError> {
        Ok(self
            .base
            .snapshot()
            .storage(db::hash_address(&a.0), db::hash_slot(&k.0))
            .map_err(error)?
            .map(|v| U256::from_big_endian(&v.0)))
    }
    fn get_block_hash(&self, n: u64) -> Result<H256, EvmError> {
        self.history
            .get(&n)
            .copied()
            .ok_or_else(|| EvmError::DB(format!("missing ancestor {n}")))
    }
    fn get_account_code(&self, k: H256) -> Result<Code, EvmError> {
        if let Some(code) = self.deployed.get(&k) {
            return Ok(code.clone());
        }
        let bytes = self
            .codes
            .get_code(db::H256(k.0))
            .map_err(error)?
            .ok_or_else(|| EvmError::DB(format!("missing code {k:?}")))?;
        let code = Code::from_bytecode(bytes, &NativeCrypto);
        if code.hash != k {
            return Err(EvmError::DB("bytecode hash mismatch".into()));
        }
        Ok(code)
    }
    fn get_code_metadata(&self, k: H256) -> Result<CodeMetadata, EvmError> {
        Ok(CodeMetadata {
            length: self.get_account_code(k)?.len() as u64,
        })
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(*self.config)
    }
}

impl Snapshot {
    fn new(store: Arc<EthrexStateStore>, ancestors: &[BlockHeader]) -> Result<Self> {
        let parent = ancestors.last().context("expected parent header")?;
        ensure!(ancestors.len() <= 256);
        for pair in ancestors.windows(2) {
            ensure!(
                pair[0].number.checked_add(1) == Some(pair[1].number)
                    && pair[0].hash() == pair[1].parent_hash,
                "disconnected headers"
            );
        }
        let base = store
            .database()
            .begin_branch(At::Head, Default::default())?;
        let id = base.block();
        ensure!(
            id.number == parent.number
                && id.hash.0 == parent.hash().0
                && id.state_root.0 == parent.state_root.0,
            "snapshot parent mismatch"
        );
        Ok(Self {
            base,
            codes: store,
            config: Arc::new(serde_json::from_str(include_str!(
                "../../../fixtures/mainnet-config.json"
            ))?),
            history: Arc::new(ancestors.iter().map(|h| (h.number, h.hash())).collect()),
            deployed: Arc::default(),
        })
    }

    fn execute(&self, parent: &BlockHeader, block: &Block) -> Result<Self> {
        let h = &block.header;
        ensure!(
            self.base.block().hash.0 == parent.hash().0 && h.parent_hash == parent.hash(),
            "disconnected block"
        );
        ensure!(
            matches!(
                self.config.fork(h.timestamp),
                Fork::Osaka | Fork::BPO1 | Fork::BPO2
            ),
            "unsupported fork"
        );
        validate_block_body(h, &block.body, &NativeCrypto)?;
        validate_block_pre_execution(block, parent, &self.config, 2)?;
        let mut vm = Evm::new_for_l1(self.clone(), Arc::new(NativeCrypto));
        let (result, _) = vm.execute_block(block)?;
        validate_gas_used(result.block_gas_used, h)?;
        validate_receipts_root_and_logs_bloom(h, &result.receipts, &NativeCrypto)?;
        validate_requests_hash(h, &self.config, &result.requests)?;
        let changes = vm.get_state_transitions()?;
        let update = db::build_flat_block_update_from_account_updates(
            self.base.block(),
            h.number,
            db::H256(block.hash().0),
            &candidates::convert(&changes),
        );
        let mut next = self.clone();
        next.base = self.base.apply(&update)?;
        ensure!(
            next.base.state_root().0 == h.state_root.0,
            "snapshot replay root mismatch"
        );
        let history = Arc::make_mut(&mut next.history);
        history.insert(h.number, block.hash());
        if history.len() > 256 {
            history.pop_first();
        }
        for code in changes.into_iter().filter_map(|c| c.code) {
            Arc::make_mut(&mut next.deployed).insert(code.hash, code);
        }
        Ok(next)
    }
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let dir = PathBuf::from(
        args.next()
            .context("full ISOLATED_DB_DIR ANCESTORS.json BLOCK.rlp ...")?,
    );
    let headers: Vec<BlockHeader> = serde_json::from_reader(std::fs::File::open(
        args.next().context("missing headers")?,
    )?)?;
    let mut parent = headers.last().context("missing parent")?.clone();
    let files = args.collect::<Vec<_>>();
    ensure!(
        (1..=32).contains(&files.len()),
        "expected 1..=32 RLP blocks"
    );
    let code = dir.join("ethrexdb.code");
    ensure!(code.is_file(), "missing code slab");
    let backend = Arc::new(db::PosixFileStore::open(dir.join("ethrexdb.dat"))?);
    let database = Arc::new(db::Database::open(
        backend,
        db::Config::default()
            .auto_checkpoint(false)
            .async_checkpoint(false),
    )?);
    let original = database.head_block();
    let store = Arc::new(EthrexStateStore::new(database.clone()));
    store.attach_code_slab(&code, 64 << 20)?;
    let mut snap = Snapshot::new(store, &headers)?;
    for file in files {
        let bytes = std::fs::read(file)?;
        let block = Block::decode(&bytes)?;
        ensure!(
            block.encode_to_vec() == bytes,
            "non-canonical block encoding"
        );
        snap = snap.execute(&parent, &block)?;
        println!(
            "{},{:?},{:?},{}",
            block.header.number,
            block.hash(),
            block.header.state_root,
            snap.base.estimated_overlay_bytes()
        );
        parent = block.header;
    }
    ensure!(
        database.head_block() == original,
        "head changed during replay"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Materialize a complete small Format v6 database from pre-block reads.
    // Bind a new parent to that allocation and independently rebuild its state.
    #[test]
    fn sealed_snapshot_checks_parent_and_recomputed_child() -> Result<()> {
        let r = load(25087668, true)?;
        let source = r.base.fork(&r.block)?;
        let reads = parent::Parent::new(source.clone(), true);
        let mut original = Evm::new_for_l1(reads.clone(), Arc::new(NativeCrypto));
        original.execute_block(&r.block)?;
        let pre = reads.captured_reads()?;
        let mut parent = source.get_block_parent_header(r.block.header.number)?;
        parent.state_root = pre.root(&[]);
        parent.hash.take();
        let dir = tempfile::tempdir()?;
        let file = db::PosixFileStore::create_new(dir.path().join("ethrexdb.dat"))?;
        let database =
            Arc::new(pre.load_into(r.block.header.number, parent.hash(), Arc::new(file))?);
        let store = Arc::new(EthrexStateStore::new(database.clone()));
        assert!(Snapshot::new(store.clone(), &[BlockHeader::default()]).is_err());
        store.attach_code_slab(&dir.path().join("ethrexdb.code"), 0)?;
        for (k, v) in &source.read_lock()?.codes_hashed {
            store.put_code(db::H256(k.0), &v.code_bytes())?;
        }
        store.flush_code_slab()?;
        let snap = Snapshot::new(store, std::slice::from_ref(&parent))?;
        assert!(snap.execute(&parent, &r.block).is_err());
        let mut block = r.block.clone();
        block.header.hash.take();
        block.header.parent_hash = parent.hash();
        // The substituted parent hash changes BLOCKHASH and EIP-2935. Build
        // expected results over an independent witness with that same parent.
        let mut oracle = Evm::new_for_l1(source.clone(), Arc::new(NativeCrypto));
        source
            .write_lock()?
            .block_headers
            .insert(parent.number, parent.clone());
        let (result, _) = oracle.execute_block(&block)?;
        block.header.gas_used = result.block_gas_used;
        (block.header.receipts_root, block.header.logs_bloom) =
            ethrex_common::types::compute_receipts_root_and_logs_bloom(
                &result.receipts,
                &NativeCrypto,
            );
        block.header.state_root = pre.root(&oracle.get_state_transitions()?);
        block.header.hash.take();
        let result = snap.execute(&parent, &block)?;
        assert_eq!(result.base.block().hash.0, block.hash().0);
        assert_eq!(database.head_block(), snap.base.block());
        let ancestors = dir.path().join("headers.json");
        let file = dir.path().join("block.rlp");
        std::fs::write(&ancestors, serde_json::to_vec(&[parent.clone()])?)?;
        std::fs::write(&file, block.encode_to_vec())?;
        drop(result);
        block.header.state_root = H256::zero();
        block.header.hash.take();
        assert!(snap.execute(&parent, &block).is_err());
        drop(oracle);
        drop(snap);
        drop(database);
        run([dir.path().to_owned(), ancestors, file]
            .into_iter()
            .map(|p| p.display().to_string()))?;
        Ok(())
    }
}
