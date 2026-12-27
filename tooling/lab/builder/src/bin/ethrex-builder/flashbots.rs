//! The pinned rbuilder cache holds an actual REVM bundle. The read-through
//! adapter and executor here belong to this benchmark, not rbuilder's resolver.
use super::Replay;
use alloy_consensus::TxEnvelope;
use alloy_eips::eip2718::Decodable2718;
use alloy_evm::tx::FromRecoveredTx;
use alloy_primitives::{Address, B256, U256};
use anyhow::{Context, Result, ensure};
use ethrex_common::{
    Address as EthAddress, H256,
    types::{Fork, Log},
};
use ethrex_crypto::NativeCrypto;
use ethrex_vm::VmDatabase;
use revm::{
    Database, ExecuteCommitEvm, MainBuilder,
    context::{BlockEnv, TxEnv},
    database::{BundleState, State, states::bundle_state::BundleRetention},
    primitives::hardfork::SpecId,
    state::{AccountInfo, Bytecode},
};

// Match the two key variants and derived Hash/Eq used in rbuilder-primitives
// at 6037fa7. This workload only uses Tx keys.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum OrderId {
    Tx(B256),
    Bundle(uuid::Uuid),
}

#[allow(clippy::all)]
pub(super) mod upstream {
    include!("../../../vendor/rbuilder/simulation_cache.rs");
}
use upstream::{CachedSimulationState, SharedSimulationCache};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ReadError(#[from] ethrex_vm::EvmError);
impl revm::database_interface::DBErrorMarker for ReadError {}

// Missing keys fall through to the same post-system-call witness used by LEVM.
struct Parent<'a> {
    source: &'a super::parent::Parent,
    codes: &'a std::collections::HashMap<B256, Bytecode>,
    prefix: Option<&'a BundleState>,
}

impl Database for Parent<'_> {
    type Error = ReadError;
    fn basic(&mut self, addr: Address) -> Result<Option<AccountInfo>, ReadError> {
        if let Some(account) = self.prefix.and_then(|b| b.account(&addr)) {
            return Ok(account.account_info());
        }
        let info = self
            .source
            .get_account_state(EthAddress::from_slice(addr.as_slice()))?;
        Ok(info.map(|a| AccountInfo {
            balance: U256::from_be_bytes(a.balance.to_big_endian()),
            nonce: a.nonce,
            code_hash: B256::from(a.code_hash.0),
            code: None,
            ..Default::default()
        }))
    }
    fn storage(&mut self, addr: Address, slot: U256) -> Result<U256, ReadError> {
        if let Some(value) = self
            .prefix
            .and_then(|b| b.account(&addr))
            .and_then(|a| a.storage_slot(slot))
        {
            return Ok(value);
        }
        let value = self
            .source
            .get_storage_slot(
                EthAddress::from_slice(addr.as_slice()),
                H256(slot.to_be_bytes()),
            )?
            .unwrap_or_default();
        Ok(U256::from_be_bytes(value.to_big_endian()))
    }
    fn code_by_hash(&mut self, hash: B256) -> Result<Bytecode, ReadError> {
        if let Some(code) = self.prefix.and_then(|b| b.bytecode(&hash)) {
            return Ok(code);
        }
        if let Some(code) = self.codes.get(&hash) {
            return Ok(code.clone());
        }
        let code = self.source.get_account_code(H256(hash.0))?;
        Ok(Bytecode::new_raw(code.code_bytes().into()))
    }
    fn block_hash(&mut self, n: u64) -> Result<B256, ReadError> {
        Ok(B256::from(self.source.get_block_hash(n)?.0))
    }
}

pub struct Baseline {
    cache: SharedSimulationCache,
    codes: std::collections::HashMap<B256, Bytecode>,
    pub ids: Vec<OrderId>,
    env: BlockEnv,
    txs: Vec<TxEnv>,
    pub prefix: usize,
}

impl Baseline {
    pub(super) fn prepared(r: &Replay) -> Result<Self> {
        let h = &r.block.header;
        ensure!(
            matches!(
                r.config.fork(h.timestamp),
                Fork::Osaka | Fork::BPO1 | Fork::BPO2
            ),
            "requires Osaka rules"
        );
        let mut env = BlockEnv {
            number: U256::from(h.number),
            timestamp: U256::from(h.timestamp),
            gas_limit: h.gas_limit,
            beneficiary: Address::from_slice(h.coinbase.as_bytes()),
            basefee: h.base_fee_per_gas.unwrap(),
            prevrandao: Some(B256::from(h.prev_randao.0)),
            ..Default::default()
        };
        let schedule = r.config.get_fork_blob_schedule(h.timestamp).unwrap();
        env.set_blob_excess_gas_and_price(
            h.excess_blob_gas.unwrap(),
            schedule.base_fee_update_fraction,
        );
        let mut ids = Vec::new();
        let mut txs = Vec::new();
        for (t, sender) in r.block.body.transactions.iter().zip(&r.senders) {
            let bytes = t.encode_canonical_to_vec();
            let tx = TxEnvelope::decode_2718(&mut bytes.as_slice())?;
            ensure!(tx.tx_hash().as_slice() == t.hash(&NativeCrypto).as_bytes());
            ids.push(OrderId::Tx(*tx.tx_hash()));
            txs.push(TxEnv::from_recovered_tx(
                &tx,
                Address::from_slice(sender.as_bytes()),
            ));
        }
        // Analyze parent bytecode outside the timed loop, as LEVM does.
        let codes =
            r.db.read_lock()?
                .codes_hashed
                .iter()
                .map(|(hash, code)| {
                    (
                        B256::from(hash.0),
                        Bytecode::new_raw(code.code_bytes().into()),
                    )
                })
                .collect();
        let base = Self {
            codes,
            cache: SharedSimulationCache::new(),
            ids,
            env,
            txs,
            prefix: 0,
        };
        Ok(base)
    }

    pub fn new(r: &Replay, prefix: usize) -> Result<Self> {
        let mut base = Self::prepared(r)?;
        base.prefix = prefix;
        let mut db = State::builder()
            .with_database(Parent {
                source: &r.db,
                codes: &base.codes,
                prefix: None,
            })
            .with_bundle_update()
            .build();
        let before = base.balance(&mut db)?;
        let mut prev = before;
        let mut profits = Vec::new();
        base.execute(r, &mut db, 0..prefix, true, |i, db| {
            let now = base.balance(db)?;
            profits.push((base.ids[i], now.saturating_sub(prev)));
            prev = now;
            Ok(())
        })?;
        db.merge_transitions(BundleRetention::PlainState);
        base.cache.store_cached_state(
            &base.ids[..prefix],
            CachedSimulationState {
                bundle_state: db.take_bundle(),
                total_profit: prev.saturating_sub(before),
                per_order_profits: profits,
            },
        );
        let (hit, n) = base.cache.get_cached_state(&base.ids[..prefix]);
        let hit = hit.context("prefix was not stored")?;
        ensure!(
            n == prefix
                && hit.per_order_profits.len() == prefix
                && hit.total_profit == prev.saturating_sub(before)
        );
        Ok(base)
    }

    // No cached prefix or shared writes with LEVM. System operations have already
    // been applied to the immutable parent. Compare actual candidate receipts.
    pub(super) fn check_candidate(
        &self,
        r: &Replay,
        indices: &[usize],
        receipts: &[ethrex_common::types::Receipt],
    ) -> Result<U256> {
        ensure!(indices.len() == receipts.len());
        let mut db = State::builder()
            .with_database(Parent {
                source: &r.db,
                codes: &self.codes,
                prefix: None,
            })
            .build();
        let mut evm = revm::handler::MainnetContext::new(&mut db, SpecId::OSAKA)
            .with_block(self.env.clone())
            .build_mainnet();
        let mut gas = 0;
        for (&i, expected) in indices.iter().zip(receipts) {
            let output = evm
                .transact_commit(self.txs[i].clone())
                .map_err(|e| anyhow::anyhow!("REVM transaction {i}: {e}"))?;
            gas += output.tx_gas_used();
            ensure!(
                gas == expected.cumulative_gas_used
                    && output.is_success() == expected.succeeded
                    && output.logs().len() == expected.logs.len(),
                "REVM receipt mismatch at {i}"
            );
            for (a, b) in output.logs().iter().zip(&expected.logs) {
                ensure!(
                    a.address.as_slice() == b.address.as_bytes()
                        && a.data.data.as_ref() == b.data.as_ref()
                        && a.data
                            .topics()
                            .iter()
                            .map(|t| H256(t.0))
                            .eq(b.topics.iter().copied()),
                    "REVM log mismatch at {i}"
                );
            }
        }
        self.balance(evm.ctx.journaled_state.database)
    }

    fn balance(&self, db: &mut State<Parent<'_>>) -> Result<U256> {
        Ok(db
            .basic(self.env.beneficiary)?
            .map(|a| a.balance)
            .unwrap_or_default())
    }

    // Control arm uses exactly the same prefix lookup in front of LEVM.
    pub fn lookup(&self, end: usize) -> Result<usize> {
        let (snapshot, n) = self.cache.get_cached_state(&self.ids[..end]);
        ensure!(snapshot.is_some() && n == self.prefix);
        Ok(n)
    }

    pub fn suffix(&self, r: &Replay, end: usize, check: bool) -> Result<(u64, U256)> {
        let (entry, n) = self.cache.get_cached_state(&self.ids[..end]);
        ensure!(n == self.prefix);
        let entry = entry.ok_or_else(|| anyhow::anyhow!("missing cached prefix"))?;
        let mut db = State::builder()
            .with_database(Parent {
                source: &r.db,
                codes: &self.codes,
                prefix: Some(&entry.bundle_state),
            })
            .build();
        let gas = self.execute(r, &mut db, n..end, check, |_, _| Ok(()))?;
        Ok((gas, self.balance(&mut db)?))
    }

    fn execute<'a>(
        &self,
        r: &Replay,
        db: &mut State<Parent<'a>>,
        range: std::ops::Range<usize>,
        check: bool,
        mut after: impl FnMut(usize, &mut State<Parent<'a>>) -> Result<()>,
    ) -> Result<u64> {
        let mut evm = revm::handler::MainnetContext::new(db, SpecId::OSAKA)
            .with_block(self.env.clone())
            .build_mainnet();
        let mut gas = 0;
        for i in range {
            let output = evm
                .transact_commit(self.txs[i].clone())
                .map_err(|e| anyhow::anyhow!("tx {i} {:?}: {e}", self.ids[i]))?;
            gas += output.tx_gas_used();
            if check {
                let logs = output
                    .logs()
                    .iter()
                    .map(|l| Log {
                        address: EthAddress::from_slice(l.address.as_slice()),
                        topics: l.data.topics().iter().map(|v| H256(v.0)).collect(),
                        data: l.data.data.clone().into(),
                    })
                    .collect::<Vec<_>>();
                r.check(i, output.tx_gas_used(), output.is_success(), &logs)?;
            }
            after(i, evm.ctx.journaled_state.database)?;
        }
        Ok(gas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use std::sync::Arc;

    #[test]
    fn exact_prefixes_match_upstream_including_misses_and_replacement() {
        let cache = SharedSimulationCache::new();
        let mut index = Index::new();
        let ids: Vec<_> = (0..8).map(|i| OrderId::Tx(B256::repeat_byte(i))).collect();
        for (start, end, value) in [(0, 1, 1), (0, 4, 2), (1, 5, 3), (0, 7, 4), (0, 4, 5)] {
            let key = &ids[start..end];
            let score = U256::from(value);
            index.insert(key, Arc::new(score));
            cache.store_cached_state(
                key,
                CachedSimulationState {
                    bundle_state: BundleState::default(),
                    total_profit: score,
                    per_order_profits: vec![],
                },
            );
            for a in 0..ids.len() {
                for b in a..=ids.len() {
                    let mut query = ids[a..b].to_vec();
                    for _ in 0..2 {
                        let (entry, n) = cache.get_cached_state(&query);
                        assert_eq!(
                            index.get(&query).map(|(k, v)| (k, *v)),
                            entry.map(|e| (n, e.total_profit))
                        );
                        query.reverse();
                    }
                }
            }
        }
    }
}
