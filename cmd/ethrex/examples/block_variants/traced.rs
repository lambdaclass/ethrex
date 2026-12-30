//! A block's state before it ran, from a file instead of a database: what `prestateTracer` saw before each transaction,
//! the first time it saw it. The files hold one block each, and the bytecode is kept apart, as most blocks share it.
//!
//! A changed block can read what the real one did not. Such reads give zero and are listed in the result, so that somebody
//! can add them to the file and run it again. **A result with missing reads is not a result.**

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, Block, ChainConfig, Code, CodeMetadata, Log},
};
use ethrex_crypto::NativeCrypto;
use ethrex_vm::{EvmError, VmDatabase};
use eyre::{OptionExt, WrapErr, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Deserialize)]
struct File {
    block: Value,
    /// Success, gas used up to here, and logs of each transaction.
    receipts: Vec<(bool, u64, Vec<(Address, Vec<H256>, String)>)>,
    /// Balance, nonce, and the name of the file with the bytecode, empty for none.
    accounts: HashMap<Address, (U256, u64, String)>,
    slots: HashMap<Address, HashMap<H256, U256>>,
    /// Hashes of earlier blocks by number.
    hashes: HashMap<u64, H256>,
}

struct State {
    config: ChainConfig,
    accounts: HashMap<Address, AccountState>,
    slots: HashMap<Address, HashMap<H256, U256>>,
    codes: HashMap<H256, Code>,
    hashes: HashMap<u64, H256>,
}

#[derive(Clone)]
pub struct Traced {
    state: Arc<State>,
    missing: Arc<Mutex<BTreeSet<String>>>,
}

pub struct Receipt {
    pub succeeded: bool,
    pub cumulative_gas_used: u64,
    pub logs: Vec<Log>,
}

impl Traced {
    pub fn load(path: &Path, config: ChainConfig) -> eyre::Result<(Self, Block, Vec<Receipt>)> {
        let file: File = serde_json::from_slice(&std::fs::read(path)?)?;
        let block = Block {
            header: serde_json::from_value(file.block.clone()).wrap_err("header")?,
            body: serde_json::from_value(file.block.clone()).wrap_err("body")?,
        };
        let hash: H256 = serde_json::from_value(file.block["hash"].clone())?;
        ensure!(block.hash() == hash, "{}: not the block of its hash", path.display());
        let folder = path.parent().ok_or_eyre("no folder")?.join("codes");
        let mut codes = HashMap::new();
        let mut known: HashMap<String, H256> = HashMap::new();
        let mut accounts = HashMap::new();
        for (address, (balance, nonce, name)) in file.accounts {
            let mut account = AccountState {
                balance,
                nonce,
                ..Default::default()
            };
            if !name.is_empty() {
                if !known.contains_key(&name) {
                    let text = std::fs::read_to_string(folder.join(&name))?;
                    let bytes: Bytes = hex::decode(text.trim())?.into();
                    let code = Code::from_bytecode(bytes, &NativeCrypto);
                    known.insert(name.clone(), code.hash);
                    codes.insert(code.hash, code);
                }
                account.code_hash = known[&name];
            }
            accounts.insert(address, account);
        }
        let receipts = file
            .receipts
            .into_iter()
            .map(|(succeeded, cumulative_gas_used, logs)| {
                let logs = logs
                    .into_iter()
                    .map(|(address, topics, data)| {
                        Ok(Log {
                            address,
                            topics,
                            data: hex::decode(data.trim_start_matches("0x"))?.into(),
                        })
                    })
                    .collect::<eyre::Result<_>>()?;
                Ok(Receipt {
                    succeeded,
                    cumulative_gas_used,
                    logs,
                })
            })
            .collect::<eyre::Result<_>>()?;
        let state = State {
            config,
            accounts,
            slots: file.slots,
            codes,
            hashes: file.hashes,
        };
        let db = Self {
            state: Arc::new(state),
            missing: Arc::default(),
        };
        Ok((db, block, receipts))
    }

    /// What was asked for and is not in the file, since the last call.
    pub fn take_missing(&self) -> Vec<String> {
        let mut missing = self.missing.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *missing).into_iter().collect()
    }

    fn miss(&self, what: String) {
        self.missing.lock().unwrap_or_else(|e| e.into_inner()).insert(what);
    }
}

impl VmDatabase for Traced {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let found = self.state.accounts.get(&address).copied();
        if found.is_none() {
            self.miss(format!("{address:#x}"));
        }
        Ok(found)
    }
    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let found = self.state.slots.get(&address).and_then(|slots| slots.get(&key));
        if found.is_none() {
            self.miss(format!("{address:#x} {key:#x}"));
        }
        Ok(found.copied())
    }
    fn get_account_code(&self, hash: H256) -> Result<Code, EvmError> {
        Ok(self.state.codes.get(&hash).cloned().unwrap_or_default())
    }
    fn get_code_metadata(&self, hash: H256) -> Result<CodeMetadata, EvmError> {
        let length = self.get_account_code(hash)?.len() as u64;
        Ok(CodeMetadata { length })
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.state.config)
    }
    fn get_block_hash(&self, number: u64) -> Result<H256, EvmError> {
        let found = self.state.hashes.get(&number).copied();
        if found.is_none() {
            self.miss(format!("block {number}"));
        }
        Ok(found.unwrap_or_default())
    }
}

/// Blocks with a file in `folder`, by number.
pub fn numbers(folder: &Path) -> eyre::Result<BTreeMap<u64, std::path::PathBuf>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if let Some(number) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|name| name.parse().ok())
        {
            out.insert(number, path);
        }
    }
    Ok(out)
}
