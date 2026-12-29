//! Replay a contiguous landed sequence from RPC prestate traces. This is
//! deliberately separate from authenticated parent-state candidate building.
use super::*;
use ethrex_common::{
    H256, U256,
    types::{AccountState, Code, CodeMetadata, Log},
};
use ethrex_levm::{
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::{EvmError, VmDatabase};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
struct Input {
    block: Value,
    block_hash: H256,
    hashes: [H256; 3],
    receipts: Vec<Value>,
    traces: [HashMap<Address, Prestate>; 3],
}

#[derive(Deserialize)]
struct Prestate {
    balance: U256,
    #[serde(default)]
    nonce: u64,
    #[serde(default)]
    code: String,
    #[serde(default)]
    storage: HashMap<H256, U256>,
}

#[derive(Clone)]
struct TraceDb {
    config: ChainConfig,
    accounts: HashMap<Address, AccountState>,
    slots: HashMap<(Address, H256), U256>,
    codes: HashMap<H256, Code>,
}

impl TraceDb {
    // Each trace supplies the state immediately before its transaction.
    // Keep the *first* observation per key. Later prestate must never
    // overwrite an earlier write in the running VM.
    fn new(config: ChainConfig, traces: [HashMap<Address, Prestate>; 3]) -> Result<Self> {
        let mut db = Self {
            config,
            accounts: HashMap::new(),
            slots: HashMap::new(),
            codes: HashMap::new(),
        };
        for trace in traces {
            for (addr, p) in trace {
                let code = Code::from_bytecode(
                    alloy_primitives::hex::decode(p.code)?.into(),
                    &NativeCrypto,
                );
                let info = AccountState {
                    balance: p.balance,
                    nonce: p.nonce,
                    code_hash: code.hash,
                    ..Default::default()
                };
                db.codes.insert(code.hash, code);
                db.accounts.entry(addr).or_insert(info);
                for (slot, value) in p.storage {
                    db.slots.entry((addr, slot)).or_insert(value);
                }
            }
        }
        Ok(db)
    }
}

impl VmDatabase for TraceDb {
    fn get_account_state(&self, a: Address) -> Result<Option<AccountState>, EvmError> {
        self.accounts
            .get(&a)
            .copied()
            .map(Some)
            .ok_or_else(|| EvmError::DB(format!("missing traced account {a:?}")))
    }
    fn get_storage_slot(&self, a: Address, k: H256) -> Result<Option<U256>, EvmError> {
        self.slots
            .get(&(a, k))
            .copied()
            .map(Some)
            .ok_or_else(|| EvmError::DB(format!("missing traced slot {a:?} {k:?}")))
    }
    fn get_account_code(&self, h: H256) -> Result<Code, EvmError> {
        self.codes
            .get(&h)
            .cloned()
            .ok_or_else(|| EvmError::DB(format!("missing traced code {h:?}")))
    }
    fn get_code_metadata(&self, h: H256) -> Result<CodeMetadata, EvmError> {
        Ok(CodeMetadata {
            length: self.get_account_code(h)?.len() as u64,
        })
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.config)
    }
    fn get_block_hash(&self, _: u64) -> Result<H256, EvmError> {
        Err(EvmError::DB("no ancestor in prestate trace".into()))
    }
}

pub(super) fn run(path: String) -> Result<()> {
    let input: Input = serde_json::from_reader(std::fs::File::open(path)?)?;
    let mut block = Block {
        header: serde_json::from_value(input.block.clone()).context("header")?,
        body: serde_json::from_value(input.block).context("body")?,
    };
    let h = &block.header;
    ensure!(block.hash() == input.block_hash, "archive header mismatch");
    validate_block_body(h, &block.body, &NativeCrypto)?;
    let txs = &block.body.transactions;
    ensure!(input.receipts.len() == txs.len(), "receipt count");
    let mut receipts = vec![];
    let mut hashes = vec![];
    for (tx, row) in txs.iter().zip(input.receipts) {
        let hash = tx.hash(&NativeCrypto);
        ensure!(
            hash == serde_json::from_value::<H256>(row["transactionHash"].clone())?,
            "receipt transaction mismatch"
        );
        hashes.push(hash);
        let gas = u64::from_str_radix(
            row["cumulativeGasUsed"]
                .as_str()
                .and_then(|x| x.strip_prefix("0x"))
                .context("gas")?,
            16,
        )?;
        let success = match row["status"].as_str() {
            Some("0x1") => true,
            Some("0x0") => false,
            _ => anyhow::bail!("bad status"),
        };
        let mut logs: Vec<Log> = serde_json::from_value(row["logs"].clone())?;
        // RPC uses hex strings. The native Bytes deserializer reads their ASCII bytes.
        for log in &mut logs {
            log.data = alloy_primitives::hex::decode(&log.data)?.into();
        }
        receipts.push(Receipt::new(tx.tx_type(), success, gas, logs));
    }
    validate_receipts_root_and_logs_bloom(h, &receipts, &NativeCrypto)?;
    let start = hashes
        .windows(3)
        .position(|w| w == input.hashes)
        .context("sequence absent")?;
    block.body.transactions = txs[start..start + 3].to_vec();
    let config: ChainConfig =
        serde_json::from_str(include_str!("../../../fixtures/mainnet-config.json"))?;
    let senders = block
        .body
        .transactions
        .iter()
        .map(|t| t.sender(&NativeCrypto))
        .collect::<Result<Vec<_>, _>>()?;
    let env = prepared::environments(&block, &config, &senders)?;
    let db = TraceDb::new(config, input.traces)?;
    let mut state = Evm::new_for_l1(db, Arc::new(NativeCrypto)).db;
    let mut scratch = VmScratch::new();
    let mut results = vec![];
    for (j, (tx, env)) in block.body.transactions.iter().zip(env).enumerate() {
        let i = start + j;
        let before = state.get_account(h.coinbase)?.info.balance;
        let mut vm = VM::new_with_scratch(
            env,
            &mut state,
            tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
            &mut scratch,
        )?;
        let result = vm.execute()?;
        vm.reclaim_into_scratch(&mut scratch);
        let after = state.get_account(h.coinbase)?.info.balance;
        let prev = if i == 0 {
            0
        } else {
            receipts[i - 1].cumulative_gas_used
        };
        let receipt = &receipts[i];
        ensure!(
            receipt.succeeded == result.is_success()
                && result.logs == receipt.logs
                && prev.checked_add(result.gas_spent) == Some(receipt.cumulative_gas_used),
            "receipt mismatch at {i}"
        );
        let delta = if after >= before {
            (after - before).to_string()
        } else {
            format!("-{}", before - after)
        };
        results.push(json!({
            "role": (["user","backrun","refund"][j]), "index": i, "hash": hashes[i],
            "success": result.is_success(), "gas": result.gas_spent, "delta_wei": delta
        }));
    }
    println!(
        "{}",
        json!({"block":h.number,"hash":input.block_hash,"state":"rpc_prestate","transactions":results})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_trace_cannot_replace_initial_balance_or_storage() -> Result<()> {
        let addr = Address::repeat_byte(1);
        let key = H256::repeat_byte(2);
        let trace = |value: u64| {
            HashMap::from([(
                addr,
                Prestate {
                    balance: value.into(),
                    nonce: value,
                    code: String::new(),
                    storage: HashMap::from([(key, value.into())]),
                },
            )])
        };
        let config = serde_json::from_str(include_str!("../../../fixtures/mainnet-config.json"))?;
        let db = TraceDb::new(config, [trace(1), trace(2), trace(3)])?;
        assert_eq!(db.get_account_state(addr)?.unwrap().balance, U256::one());
        assert_eq!(db.get_storage_slot(addr, key)?, Some(U256::one()));
        assert!(db.get_account_state(Address::zero()).is_err());
        assert!(db.get_storage_slot(addr, H256::zero()).is_err());
        assert!(db.get_block_hash(0).is_err());
        Ok(())
    }
}
