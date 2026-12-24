//! `eth_callBundle` execution, following reth's `EthBundle::call_bundle`.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, BlockHeader, ChainConfig, ELASTICITY_MULTIPLIER, Transaction, TxKind,
        calc_excess_blob_gas, calculate_base_fee_per_gas,
    },
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_storage::StateView;
use ethrex_vm::{
    Evm, SimTxConfig, SimulationTxError, TxResult, TxValidationError, VMError,
    backends::errors::ExceptionalHalt,
    system_contracts::{BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS},
};
use thiserror::Error;

use crate::{
    Blockchain, BlockchainType,
    vm::{ReplayedVmDatabase, StateOverride, StoreVmDatabase},
};

const BUNDLE_BLOCK_TIME: u64 = 12;

#[derive(Clone, Debug, Default)]
pub struct CallBundleBlockEnv {
    pub number: u64,
    pub coinbase: Option<Address>,
    pub timestamp: Option<u64>,
    pub gas_limit: u64,
    pub difficulty: Option<U256>,
    pub base_fee: Option<u64>,
}

/// The state block's header with the bundle's overrides; the base fee defaults to the
/// next block's and the slot to the one after the state block's. Without the chain's
/// configuration the blob fee market cannot roll forward, so `excess_blob_gas` stays the
/// state block's; [`call_bundle_next_header`] rolls it forward.
pub fn call_bundle_header(parent: &BlockHeader, env: &CallBundleBlockEnv) -> BlockHeader {
    let base_fee_per_gas = env.base_fee.or_else(|| {
        let parent_base_fee = parent.base_fee_per_gas?;
        calculate_base_fee_per_gas(
            parent.gas_limit,
            parent.gas_limit,
            parent.gas_used,
            parent_base_fee,
            ELASTICITY_MULTIPLIER,
        )
        .or(Some(parent_base_fee))
    });
    BlockHeader {
        parent_hash: parent.hash(),
        coinbase: env.coinbase.unwrap_or(parent.coinbase),
        state_root: parent.state_root,
        difficulty: env.difficulty.unwrap_or(parent.difficulty),
        number: env.number,
        gas_limit: env.gas_limit,
        timestamp: env
            .timestamp
            .unwrap_or_else(|| parent.timestamp.saturating_add(BUNDLE_BLOCK_TIME)),
        prev_randao: parent.prev_randao,
        base_fee_per_gas,
        blob_gas_used: parent.blob_gas_used.map(|_| 0),
        excess_blob_gas: parent.excess_blob_gas,
        parent_beacon_block_root: parent.parent_beacon_block_root,
        slot_number: parent.slot_number.map(|slot| slot.saturating_add(1)),
        ..Default::default()
    }
}

/// [`call_bundle_header`] for a block built on the state block: `excess_blob_gas` is the
/// one such a block carries, derived from the state block's blob usage under the fork and
/// blob schedule active at the bundle block's timestamp, so `BLOBBASEFEE` and blob fees are
/// the next block's rather than the state block's. `None` if the state block has no valid
/// child: see [`calc_excess_blob_gas`].
pub fn call_bundle_next_header(
    parent: &BlockHeader,
    env: &CallBundleBlockEnv,
    chain_config: &ChainConfig,
) -> Option<BlockHeader> {
    let mut header = call_bundle_header(parent, env);
    if parent.excess_blob_gas.is_some() {
        header.excess_blob_gas = match chain_config.get_fork_blob_schedule(header.timestamp) {
            Some(schedule) => Some(calc_excess_blob_gas(
                parent,
                schedule,
                chain_config.fork(header.timestamp),
            )?),
            None => Some(0),
        };
    }
    Some(header)
}

#[derive(Clone, Debug)]
pub struct CallBundleTxResult {
    pub tx_hash: H256,
    pub from: Address,
    pub to: Option<Address>,
    /// Post-refund gas, what the sender pays for.
    pub gas_used: u64,
    /// Effective priority fee per gas.
    pub gas_price: U256,
    pub gas_fees: U256,
    pub coinbase_diff: U256,
    pub eth_sent_to_coinbase: U256,
    pub success: bool,
    pub output: Bytes,
    /// Why a failed transaction failed: `"execution reverted"` for a `REVERT`, the halt's
    /// reason (`"out of gas"`, `"invalid opcode"`, ...) otherwise. `None` on success.
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CallBundleResult {
    pub bundle_hash: H256,
    pub bundle_gas_price: U256,
    pub coinbase_diff: U256,
    pub eth_sent_to_coinbase: U256,
    pub gas_fees: U256,
    pub results: Vec<CallBundleTxResult>,
    pub state_block_number: u64,
    pub total_gas_used: u64,
}

#[derive(Debug, Error)]
pub enum CallBundleError {
    #[error("max fee per gas less than block base fee")]
    FeeCapTooLow,
    #[error("invalid chain ID")]
    InvalidChainId,
    #[error("invalid transaction: {0}")]
    InvalidTx(TxValidationError),
    /// A transaction's gas limit exceeds what the earlier ones left of the block's.
    #[error("block gas limit reached: transaction gas limit {requested}, remaining {remaining}")]
    BlockGasLimitReached { requested: u64, remaining: u64 },
    /// The block whose transactions were to run before the bundle does not fit it.
    #[error("{0}")]
    InvalidReplay(String),
    /// The request's deadline passed and its cancellation flag was raised.
    #[error("execution cancelled: the request timed out")]
    Cancelled,
    #[error("internal error: {0}")]
    Internal(String),
}

/// The first block number `BLOCKHASH` answers zero for. The bundle block sits right after the
/// state block whatever its `number` says, so block hashes resolve up to and including the state
/// block and are zero past it, as they are for `eth_call` and `eth_simulateV1`. A bare
/// `StoreVmDatabase` would instead fail the request on a canonical block number that is not
/// mined yet.
fn bundle_base_number(parent: &BlockHeader) -> u64 {
    parent.number.saturating_add(1)
}

fn internal(err: impl std::fmt::Display) -> CallBundleError {
    CallBundleError::Internal(err.to_string())
}

/// Transactions of an existing block to run before the bundle, so the bundle sees the state
/// in the middle of that block.
#[derive(Clone, Debug)]
pub struct CallBundleReplay {
    /// The block, whose parent must be the state block. Its transactions run under its own
    /// header, after its pre-execution system calls.
    pub block: Block,
    /// How many of its transactions run, from the first; at most all of them.
    pub transaction_count: usize,
}

/// What [`Blockchain::call_bundle_with_options`] does besides running the bundle.
#[derive(Clone, Default)]
pub struct CallBundleOptions {
    /// State Override Set, applied on top of the state the bundle starts from, after the
    /// replayed transactions if there are any.
    pub state_overrides: Option<Arc<BTreeMap<Address, StateOverride>>>,
    /// Transactions of the bundle block to run before the bundle.
    pub replay: Option<CallBundleReplay>,
    /// Raised when the request's deadline passes: checked before the bundle starts,
    /// between its transactions and inside their execution, at the interpreter's
    /// cancellation points.
    pub cancelled: Option<Arc<AtomicBool>>,
    /// The state block's state, already pinned; a view of any other state is refused.
    /// Without one it is pinned when the bundle starts.
    pub state_view: Option<Arc<StateView>>,
}

impl std::fmt::Debug for CallBundleOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallBundleOptions")
            .field("state_overrides", &self.state_overrides)
            .field("replay", &self.replay)
            .field("cancelled", &self.cancelled)
            .field(
                "state_view",
                &self.state_view.as_ref().map(|view| view.state_root()),
            )
            .finish()
    }
}

/// The reason a failed transaction failed, worded as the callTracer reports it: the common
/// wording for `REVERT` and the halts that have one, the interpreter's own message for the
/// rest.
fn failure_reason(error: &VMError) -> String {
    use ExceptionalHalt::*;
    let reason = match error {
        VMError::RevertOpcode => "execution reverted",
        VMError::ExceptionalHalt(halt) => match halt {
            OutOfGas => "out of gas",
            InvalidJump => "invalid jump destination",
            OpcodeNotAllowedInStaticContext => "write protection",
            AddressAlreadyOccupied => "contract address collision",
            ContractOutputTooBig => "max code size exceeded",
            InvalidContractPrefix => "invalid code: must not begin with 0xef",
            StackUnderflow => "stack underflow",
            StackOverflow => "stack overflow",
            InvalidOpcode => "invalid opcode",
            VeryLargeNumber | OutOfBounds | Precompile(_) => return error.to_string(),
        },
        _ => return error.to_string(),
    };
    reason.to_string()
}

/// Whether the pre-execution system calls of a bundle may apply what the canonical EIP-4788 and
/// EIP-2935 contracts do without interpreting them (see [`Evm::enable_native_system_contracts`]):
/// on L1, unless the State Override Set names either contract, in whatever way.
fn allows_native_system_contracts(
    blockchain_type: &BlockchainType,
    overrides: &BTreeMap<Address, StateOverride>,
) -> bool {
    matches!(blockchain_type, BlockchainType::L1)
        && ![BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS]
            .iter()
            .any(|contract| overrides.contains_key(&contract.address))
}

impl Blockchain {
    /// Runs `txs` in order in `header` on top of `parent`'s state, committing nothing.
    /// [`Self::call_bundle_with_options`] with no overrides, replay or cancellation.
    pub fn call_bundle(
        &self,
        parent: &BlockHeader,
        header: &BlockHeader,
        txs: &[(Transaction, Address)],
    ) -> Result<CallBundleResult, CallBundleError> {
        self.call_bundle_with_options(parent, header, txs, CallBundleOptions::default())
    }

    /// Runs `txs` in order in `header` on top of `parent`'s state, committing nothing.
    ///
    /// The bundle block's pre-execution system calls (EIP-4788 beacon root, EIP-2935 block
    /// hash history) run first on L1, as they would in a block built on `parent`. With a
    /// [`CallBundleReplay`] the replayed block's own system calls and its first
    /// transactions run instead, under that block's header, and the bundle continues from
    /// the state they leave. The State Override Set goes on top of either.
    pub fn call_bundle_with_options(
        &self,
        parent: &BlockHeader,
        header: &BlockHeader,
        txs: &[(Transaction, Address)],
        options: CallBundleOptions,
    ) -> Result<CallBundleResult, CallBundleError> {
        let flag = options.cancelled;
        let has_flag = flag.is_some();
        let is_cancelled = move || {
            flag.as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
        };
        // No flag, no check: the interpreter then runs exactly as it does without one.
        let cancel_check: Option<&(dyn Fn() -> bool + Sync)> = has_flag.then_some(&is_cancelled);
        if is_cancelled() {
            return Err(CallBundleError::Cancelled);
        }
        let store_db = match options.state_view {
            Some(view) => {
                if view.state_root() != parent.state_root {
                    return Err(internal(format!(
                        "state view of root {:#x} does not belong to block {} with state root {:#x}",
                        view.state_root(),
                        parent.number,
                        parent.state_root
                    )));
                }
                StoreVmDatabase::from_state_view(self.storage.clone(), parent.clone(), view)
            }
            None => StoreVmDatabase::new_with_state_view(self.storage.clone(), parent.clone())
                .map_err(internal)?,
        };
        let overrides = options.state_overrides.unwrap_or_default();
        let native = allows_native_system_contracts(&self.options.r#type, &overrides);
        let evm = match options.replay {
            None => self.evm_before_bundle(store_db, overrides, parent, header, native)?,
            Some(replay) => {
                replay.check_fits(parent)?;
                // Gives up between the replayed transactions once the deadline passes.
                let mut replay_evm =
                    match self.evm_after_replay(store_db.clone(), &replay, native, cancel_check) {
                        Err(_) if is_cancelled() => return Err(CallBundleError::Cancelled),
                        replayed => replayed?,
                    };
                if is_cancelled() {
                    return Err(CallBundleError::Cancelled);
                }
                let replayed = ReplayedVmDatabase::new(
                    store_db,
                    replay_evm.get_state_transitions().map_err(internal)?,
                );
                self.new_overlaid_evm(replayed, overrides, bundle_base_number(parent))
                    .map_err(internal)?
            }
        };
        self.execute_bundle(evm, parent, header, txs, cancel_check)
    }

    /// The EVM the bundle runs in, over `store_db` with `overrides` on top, once the bundle
    /// block's own system calls ran on it. `native` lets them skip the interpreter.
    fn evm_before_bundle(
        &self,
        store_db: StoreVmDatabase,
        overrides: Arc<BTreeMap<Address, StateOverride>>,
        parent: &BlockHeader,
        header: &BlockHeader,
        native: bool,
    ) -> Result<Evm, CallBundleError> {
        let mut evm = self
            .new_overlaid_evm(store_db, overrides, bundle_base_number(parent))
            .map_err(internal)?;
        if native {
            evm.enable_native_system_contracts();
        }
        if matches!(self.options.r#type, BlockchainType::L1) {
            evm.apply_system_calls(header).map_err(internal)?;
        }
        Ok(evm)
    }

    /// An EVM over `store_db` that ran the system calls of the replayed block and the
    /// transactions `replay` asks for. `native` lets the system calls skip the interpreter.
    fn evm_after_replay(
        &self,
        store_db: StoreVmDatabase,
        replay: &CallBundleReplay,
        native: bool,
        cancel_check: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<Evm, CallBundleError> {
        let mut evm = self.new_evm(store_db).map_err(internal)?;
        if native {
            evm.enable_native_system_contracts();
        }
        evm.rerun_block_with_cancel(&replay.block, Some(replay.transaction_count), cancel_check)
            .map_err(internal)?;
        Ok(evm)
    }

    /// The bundle loop: each transaction validated, run and accounted for in turn.
    /// `cancel_check`, when set, stops the bundle between transactions and inside them.
    fn execute_bundle(
        &self,
        mut evm: Evm,
        parent: &BlockHeader,
        header: &BlockHeader,
        txs: &[(Transaction, Address)],
        cancel_check: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<CallBundleResult, CallBundleError> {
        let cancelled = || cancel_check.is_some_and(|check| check());
        let chain_id = self.storage.get_chain_config().chain_id;
        let config = SimTxConfig {
            validate: true,
            trace_transfers: false,
        };
        let coinbase = header.coinbase;
        let base_fee = header.base_fee_per_gas.unwrap_or_default();

        let initial_coinbase_balance = evm.get_account_balance(coinbase).map_err(internal)?;
        let mut coinbase_balance = initial_coinbase_balance;
        let mut total_gas_used: u64 = 0;
        let mut total_gas_fees = U256::zero();
        let mut cumulative_gas_spent: u64 = 0;
        let mut hashes = Vec::with_capacity(txs.len() * 32);
        let mut results = Vec::with_capacity(txs.len());

        for (tx, sender) in txs {
            if cancelled() {
                return Err(CallBundleError::Cancelled);
            }
            let tx_hash = tx.hash(&NativeCrypto);
            hashes.extend_from_slice(tx_hash.as_bytes());
            let gas_price = tx
                .effective_gas_tip(Some(base_fee))
                .ok_or(CallBundleError::FeeCapTooLow)?;
            if tx
                .chain_id()
                .is_some_and(|tx_chain_id| tx_chain_id != chain_id)
            {
                return Err(CallBundleError::InvalidChainId);
            }
            // The EVM checks each transaction's gas limit against the block's on its own;
            // the bundle as a whole has to fit the block too, which bounds a request's
            // work at one block's gas.
            let remaining = header.gas_limit.saturating_sub(cumulative_gas_spent);
            if tx.gas_limit() > remaining {
                return Err(CallBundleError::BlockGasLimitReached {
                    requested: tx.gas_limit(),
                    remaining,
                });
            }

            let report = match evm.execute_tx_simulate_with_cancel(
                tx,
                header,
                &mut cumulative_gas_spent,
                *sender,
                &config,
                cancel_check,
            ) {
                Ok(report) => report,
                Err(SimulationTxError::Validation(error)) => {
                    return Err(CallBundleError::InvalidTx(error));
                }
                Err(SimulationTxError::Evm(_)) if cancelled() => {
                    return Err(CallBundleError::Cancelled);
                }
                Err(SimulationTxError::Evm(error)) => return Err(internal(error)),
            };

            let gas_used = report.gas_spent;
            total_gas_used = total_gas_used.saturating_add(gas_used);
            let gas_fees = gas_price.saturating_mul(U256::from(gas_used));
            total_gas_fees = total_gas_fees.saturating_add(gas_fees);

            let balance_after = evm.get_account_balance(coinbase).map_err(internal)?;
            let coinbase_diff = balance_after.saturating_sub(coinbase_balance);
            coinbase_balance = balance_after;

            let error = match &report.result {
                TxResult::Success => None,
                TxResult::Revert(error) => Some(failure_reason(error)),
            };
            results.push(CallBundleTxResult {
                tx_hash,
                from: *sender,
                to: match tx.to() {
                    TxKind::Call(to) => Some(to),
                    TxKind::Create => None,
                },
                gas_used,
                gas_price,
                gas_fees,
                coinbase_diff,
                eth_sent_to_coinbase: coinbase_diff.saturating_sub(gas_fees),
                success: error.is_none(),
                output: report.output,
                error,
            });
        }

        let coinbase_diff = coinbase_balance.saturating_sub(initial_coinbase_balance);
        let bundle_gas_price = coinbase_diff
            .checked_div(U256::from(total_gas_used))
            .unwrap_or_default();
        Ok(CallBundleResult {
            bundle_hash: H256(NativeCrypto.keccak256(&hashes)),
            bundle_gas_price,
            coinbase_diff,
            eth_sent_to_coinbase: coinbase_diff.saturating_sub(total_gas_fees),
            gas_fees: total_gas_fees,
            results,
            state_block_number: parent.number,
            total_gas_used,
        })
    }
}

impl CallBundleReplay {
    /// Rejects a replay whose block is not a child of `parent` or that asks for more
    /// transactions than the block holds.
    fn check_fits(&self, parent: &BlockHeader) -> Result<(), CallBundleError> {
        if self.block.header.parent_hash != parent.hash() {
            return Err(CallBundleError::InvalidReplay(format!(
                "block {} is not a child of the state block {}",
                self.block.header.number, parent.number
            )));
        }
        let count = self.block.body.transactions.len();
        if self.transaction_count > count {
            return Err(CallBundleError::InvalidReplay(format!(
                "transactionIndex {} is past the {count} transactions of block {}",
                self.transaction_count, self.block.header.number
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> BlockHeader {
        BlockHeader {
            number: 10,
            timestamp: 1_000,
            coinbase: Address::repeat_byte(0xc0),
            gas_limit: 30_000_000,
            gas_used: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            difficulty: U256::from(7),
            prev_randao: H256::repeat_byte(0xaa),
            excess_blob_gas: Some(393_216),
            blob_gas_used: Some(262_144),
            state_root: H256::repeat_byte(0x55),
            ..Default::default()
        }
    }

    #[test]
    fn header_defaults_to_the_state_blocks_environment() {
        let parent = parent();
        let header = call_bundle_header(
            &parent,
            &CallBundleBlockEnv {
                number: 11,
                gas_limit: 50_000_000,
                ..Default::default()
            },
        );
        assert_eq!(header.parent_hash, parent.hash());
        assert_eq!(header.number, 11);
        assert_eq!(header.timestamp, 1_012);
        assert_eq!(header.coinbase, parent.coinbase);
        assert_eq!(header.gas_limit, 50_000_000);
        assert_eq!(header.difficulty, parent.difficulty);
        assert_eq!(header.prev_randao, parent.prev_randao);
        assert_eq!(header.excess_blob_gas, parent.excess_blob_gas);
        assert_eq!(header.blob_gas_used, Some(0));
        assert_eq!(header.state_root, parent.state_root);
        // A full parent raises the next base fee by 1/8.
        assert_eq!(header.base_fee_per_gas, Some(1_125_000_000));
    }

    #[test]
    fn header_applies_overrides() {
        let header = call_bundle_header(
            &parent(),
            &CallBundleBlockEnv {
                number: 42,
                coinbase: Some(Address::repeat_byte(0xcb)),
                timestamp: Some(5_000),
                gas_limit: 1_000_000,
                difficulty: Some(U256::from(9)),
                base_fee: Some(3),
            },
        );
        assert_eq!(header.number, 42);
        assert_eq!(header.coinbase, Address::repeat_byte(0xcb));
        assert_eq!(header.timestamp, 5_000);
        assert_eq!(header.gas_limit, 1_000_000);
        assert_eq!(header.difficulty, U256::from(9));
        assert_eq!(header.base_fee_per_gas, Some(3));
    }

    #[test]
    fn pre_london_state_block_has_no_base_fee_unless_given() {
        let parent = BlockHeader {
            base_fee_per_gas: None,
            ..parent()
        };
        let env = CallBundleBlockEnv {
            number: 11,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        assert_eq!(call_bundle_header(&parent, &env).base_fee_per_gas, None);
        let env = CallBundleBlockEnv {
            base_fee: Some(5),
            ..env
        };
        assert_eq!(call_bundle_header(&parent, &env).base_fee_per_gas, Some(5));
    }

    fn next_env() -> CallBundleBlockEnv {
        CallBundleBlockEnv {
            number: 11,
            gas_limit: 30_000_000,
            ..Default::default()
        }
    }

    /// The bundle block SHALL take the slot after the state block's, and none when the
    /// state block has no slot.
    #[test]
    fn the_bundle_block_takes_the_slot_after_the_state_blocks() {
        let parent_with_slot = BlockHeader {
            slot_number: Some(41),
            ..parent()
        };
        assert_eq!(
            call_bundle_header(&parent_with_slot, &next_env()).slot_number,
            Some(42)
        );
        assert_eq!(call_bundle_header(&parent(), &next_env()).slot_number, None);
    }

    /// The next header's `excess_blob_gas` SHALL be the one a block built on the state
    /// block carries, and a state block from before Cancun SHALL leave it absent.
    #[test]
    fn the_next_header_rolls_the_blob_fee_market_forward() {
        let chain_config = ChainConfig {
            cancun_time: Some(0),
            prague_time: Some(0),
            ..Default::default()
        };
        let parent = BlockHeader {
            excess_blob_gas: Some(10 * 131_072),
            blob_gas_used: Some(4 * 131_072),
            ..parent()
        };
        let header = call_bundle_next_header(&parent, &next_env(), &chain_config).unwrap();
        let schedule = chain_config
            .get_fork_blob_schedule(header.timestamp)
            .unwrap();
        let expected = calc_excess_blob_gas(&parent, schedule, chain_config.fork(header.timestamp));
        assert_eq!(header.excess_blob_gas, expected);
        assert_ne!(header.excess_blob_gas, parent.excess_blob_gas);
        let pre_cancun = BlockHeader {
            excess_blob_gas: None,
            blob_gas_used: None,
            ..parent
        };
        assert_eq!(
            call_bundle_next_header(&pre_cancun, &next_env(), &chain_config)
                .unwrap()
                .excess_blob_gas,
            None
        );
    }

    /// A `REVERT` SHALL read "execution reverted" and a halt its own reason.
    #[test]
    fn failure_reasons_tell_a_revert_from_a_halt() {
        assert_eq!(failure_reason(&VMError::RevertOpcode), "execution reverted");
        for (halt, reason) in [
            (ExceptionalHalt::OutOfGas, "out of gas"),
            (ExceptionalHalt::InvalidOpcode, "invalid opcode"),
            (ExceptionalHalt::InvalidJump, "invalid jump destination"),
            (ExceptionalHalt::StackUnderflow, "stack underflow"),
        ] {
            assert_eq!(failure_reason(&VMError::ExceptionalHalt(halt)), reason);
        }
    }

    /// A replay SHALL be refused unless its block is a child of the state block holding
    /// at least as many transactions as asked for.
    #[test]
    fn a_replay_has_to_fit_the_state_block() {
        let parent = parent();
        let block = |parent_hash| {
            Block::new(
                BlockHeader {
                    parent_hash,
                    number: 11,
                    ..Default::default()
                },
                ethrex_common::types::BlockBody {
                    transactions: vec![
                        Transaction::EIP1559Transaction(Default::default()),
                        Transaction::EIP1559Transaction(Default::default()),
                    ],
                    ..Default::default()
                },
            )
        };
        let replay = |block, transaction_count| CallBundleReplay {
            block,
            transaction_count,
        };
        for count in 0..=2 {
            assert!(
                replay(block(parent.hash()), count)
                    .check_fits(&parent)
                    .is_ok()
            );
        }
        assert!(matches!(
            replay(block(parent.hash()), 3).check_fits(&parent),
            Err(CallBundleError::InvalidReplay(_))
        ));
        assert!(matches!(
            replay(block(H256::repeat_byte(1)), 0).check_fits(&parent),
            Err(CallBundleError::InvalidReplay(_))
        ));
    }

    const SENDER: Address = Address::repeat_byte(0x5e);
    /// `JUMPDEST; PUSH1 0; JUMP`: loops until its gas runs out.
    const LOOPER: Address = Address::repeat_byte(0x10);

    async fn chain() -> (Blockchain, BlockHeader) {
        use ethrex_common::types::{Genesis, GenesisAccount};
        let path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/l1.json"
        ));
        let mut genesis = Genesis::try_from(path).unwrap();
        genesis.alloc.insert(
            SENDER,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u128.pow(21)),
                nonce: 0,
            },
        );
        genesis.alloc.insert(
            LOOPER,
            GenesisAccount {
                code: Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56]),
                storage: Default::default(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        let mut store =
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let header = store.get_block_header(0).unwrap().unwrap();
        (Blockchain::default_with_store(store), header)
    }

    fn looping_tx(chain_id: u64) -> Transaction {
        Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
            chain_id,
            max_fee_per_gas: U256::from(10_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1u64),
            gas_limit: 1_000_000,
            to: TxKind::Call(LOOPER),
            ..Default::default()
        })
    }

    fn bundle_header(parent: &BlockHeader) -> BlockHeader {
        call_bundle_header(
            parent,
            &CallBundleBlockEnv {
                number: parent.number + 1,
                gas_limit: parent.gas_limit,
                ..Default::default()
            },
        )
    }

    /// A state pinned before a durable checkpoint seals its block SHALL still run the bundle
    /// once EthrexDB no longer holds that block.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pinned_state_outlives_the_checkpoint_that_seals_its_block() {
        use ethrex_common::types::{AccountInfo, AccountUpdate, Genesis, GenesisAccount};
        use ethrex_storage::{EngineType, Store};

        let dir = tempfile::tempdir().unwrap();
        let mut genesis = Genesis::try_from(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/l1.json"
        )))
        .unwrap();
        genesis.alloc.insert(
            SENDER,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u128.pow(21)),
                nonce: 0,
            },
        );
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let blockchain = Blockchain::default_with_store(store.clone());
        let chain_id = store.get_chain_config().chain_id;

        let mut headers = vec![store.get_block_header(0).unwrap().unwrap()];
        for number in 1..=2u64 {
            let parent = headers.last().unwrap().clone();
            let mut update = AccountUpdate::new(Address::repeat_byte(0xe7));
            update.info = Some(AccountInfo {
                balance: U256::from(number),
                ..Default::default()
            });
            let updates = [update];
            let state_root = store
                .preview_flat_v2_state_root(
                    parent.number,
                    parent.hash(),
                    parent.state_root,
                    &updates,
                )
                .unwrap()
                .unwrap();
            let header = BlockHeader {
                hash: Default::default(),
                parent_hash: parent.hash(),
                number,
                state_root,
                timestamp: parent.timestamp + 12,
                ..parent.clone()
            };
            store.add_block_headers(vec![header.clone()]).await.unwrap();
            {
                let _v2_guard = store.lock_v2_branch_mutation().unwrap();
                store
                    .commit_flat_v2_block(
                        parent.number,
                        parent.hash(),
                        parent.state_root,
                        number,
                        header.hash(),
                        None,
                        &updates,
                    )
                    .unwrap();
            }
            store.advance_flushed_upto(number).unwrap();
            store
                .forkchoice_update(
                    vec![(number, header.hash())],
                    number,
                    header.hash(),
                    None,
                    None,
                )
                .await
                .unwrap();
            headers.push(header);
        }
        let state_block = headers[1].clone();
        let transfer = Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
            chain_id,
            max_fee_per_gas: U256::from(10_000_000_000u64),
            max_priority_fee_per_gas: U256::from(1u64),
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x77)),
            value: U256::one(),
            ..Default::default()
        });

        let pinned = Arc::new(store.state_view(state_block.state_root).unwrap().unwrap());
        let other_block = Arc::new(store.state_view(headers[2].state_root).unwrap().unwrap());
        store
            .checkpoint_inline_merkle_v2_through(headers[2].hash())
            .unwrap();
        assert_eq!(store.inline_merkle_v2_durable_head_block().unwrap().0, 2);
        assert!(!store.has_block_state(&state_block).unwrap());

        // A view of another block's state is refused rather than run on.
        let result = blockchain.call_bundle_with_options(
            &state_block,
            &bundle_header(&state_block),
            &[(transfer.clone(), SENDER)],
            CallBundleOptions {
                state_view: Some(other_block),
                ..Default::default()
            },
        );
        assert!(
            matches!(&result, Err(CallBundleError::Internal(msg)) if msg.contains("does not belong")),
            "{result:?}"
        );

        let result = blockchain
            .call_bundle_with_options(
                &state_block,
                &bundle_header(&state_block),
                &[(transfer, SENDER)],
                CallBundleOptions {
                    state_view: Some(pinned),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(result.results[0].success);
        assert_eq!(result.results[0].gas_used, 21_000);
    }

    fn overriding(address: Address, override_: StateOverride) -> BTreeMap<Address, StateOverride> {
        BTreeMap::from([(address, override_)])
    }

    /// Native system contracts SHALL be allowed on L1 only, and never when the State Override
    /// Set names the EIP-4788 or the EIP-2935 contract, even to change nothing.
    #[test]
    fn overriding_a_system_contract_rules_out_the_native_ones() {
        let l1 = BlockchainType::L1;
        assert!(allows_native_system_contracts(&l1, &BTreeMap::new()));
        assert!(allows_native_system_contracts(
            &l1,
            &overriding(LOOPER, StateOverride::default())
        ));
        assert!(!allows_native_system_contracts(
            &BlockchainType::L2(Default::default()),
            &BTreeMap::new()
        ));
        let storage = |value: u64| {
            crate::vm::StorageMode::Diff(BTreeMap::from([(H256::zero(), U256::from(value))]))
        };
        for contract in [BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS] {
            for override_ in [
                StateOverride::default(),
                StateOverride {
                    balance: Some(U256::one()),
                    ..Default::default()
                },
                StateOverride {
                    code: Some(crate::vm::synthetic_code(Bytes::from_static(&[0x00]))),
                    ..Default::default()
                },
                StateOverride {
                    storage_mode: storage(1),
                    ..Default::default()
                },
            ] {
                let mut overrides = overriding(contract.address, override_);
                assert!(!allows_native_system_contracts(&l1, &overrides));
                overrides.insert(LOOPER, StateOverride::default());
                assert!(!allows_native_system_contracts(&l1, &overrides));
            }
        }
    }

    /// What the system calls of `evm` left: its changes by address, and whether it loaded the
    /// code of each system contract, as only the interpreter does.
    fn system_call_outcome(mut evm: Evm, codes: [H256; 2]) -> (Vec<String>, [bool; 2]) {
        let loaded = codes.map(|hash| evm.db.codes.contains_key(&hash));
        let mut changes: Vec<String> = evm
            .get_state_transitions()
            .unwrap()
            .into_iter()
            .map(|update| {
                let slots: BTreeMap<_, _> = update.added_storage.iter().collect();
                format!("{:?} {:?} {slots:?}", update.address, update.info)
            })
            .collect();
        changes.sort_unstable();
        (changes, loaded)
    }

    /// The system calls before a bundle, and those of a replayed block, SHALL leave the state
    /// interpreting the contracts leaves, without loading their code when they are native.
    #[tokio::test]
    async fn native_system_calls_leave_the_interpreted_state() {
        let (blockchain, genesis) = chain().await;
        let header = BlockHeader {
            parent_beacon_block_root: Some(H256::repeat_byte(0x4b)),
            ..bundle_header(&genesis)
        };
        let db = || {
            StoreVmDatabase::new_with_state_view(blockchain.storage.clone(), genesis.clone())
                .unwrap()
        };
        let codes = [BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS].map(|contract| {
            let account = db().state_view().unwrap().account_state(contract.address);
            account.unwrap().expect("deployed at genesis").code_hash
        });
        let before_bundle = |native| {
            let evm = blockchain
                .evm_before_bundle(db(), Default::default(), &genesis, &header, native)
                .unwrap();
            system_call_outcome(evm, codes)
        };
        let replay = CallBundleReplay {
            block: Block::new(header.clone(), Default::default()),
            transaction_count: 0,
        };
        let after_replay = |native| {
            let evm = blockchain.evm_after_replay(db(), &replay, native, None);
            system_call_outcome(evm.unwrap(), codes)
        };
        let (changes, loaded) = before_bundle(false);
        assert_eq!(loaded, [true, true], "the interpreter loads the code");
        assert_eq!(changes.len(), 2, "both contracts changed: {changes:?}");
        assert_eq!(before_bundle(true), (changes.clone(), [false, false]));
        assert_eq!(after_replay(false), (changes.clone(), [true, true]));
        assert_eq!(after_replay(true), (changes, [false, false]));
    }

    /// A bundle whose State Override Set replaces the code of a system contract SHALL run that
    /// code in the block's system call, not what the canonical contract does.
    #[tokio::test]
    async fn an_overridden_system_contract_runs_its_own_code() {
        let (blockchain, genesis) = chain().await;
        let chain_id = blockchain.storage.get_chain_config().chain_id;
        let header = BlockHeader {
            parent_beacon_block_root: Some(H256::repeat_byte(0x4b)),
            ..bundle_header(&genesis)
        };
        // Called with data, stores 7 in slot 0; called without, returns slot 0.
        // `CALLDATASIZE PUSH1 12 JUMPI PUSH0 SLOAD PUSH0 MSTORE PUSH1 32 PUSH0 RETURN
        // JUMPDEST PUSH1 7 PUSH0 SSTORE STOP`
        let code = Bytes::from_static(&[
            0x36, 0x60, 0x0c, 0x57, 0x5f, 0x54, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3, 0x5b, 0x60,
            0x07, 0x5f, 0x55, 0x00,
        ]);
        for contract in [BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS] {
            let read = Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
                chain_id,
                max_fee_per_gas: U256::from(10_000_000_000u64),
                max_priority_fee_per_gas: U256::one(),
                gas_limit: 100_000,
                to: TxKind::Call(contract.address),
                ..Default::default()
            });
            let options = CallBundleOptions {
                state_overrides: Some(Arc::new(overriding(
                    contract.address,
                    StateOverride {
                        code: Some(crate::vm::synthetic_code(code.clone())),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            };
            let result = blockchain
                .call_bundle_with_options(&genesis, &header, &[(read, SENDER)], options)
                .unwrap();
            assert!(result.results[0].success, "{:?}", result.results[0].error);
            assert_eq!(
                U256::from_big_endian(&result.results[0].output),
                U256::from(7),
                "{}",
                contract.name
            );
        }
    }

    /// A flag raised before the bundle starts SHALL stop it before anything runs.
    #[tokio::test]
    async fn a_raised_flag_stops_the_bundle_before_it_runs() {
        let (blockchain, genesis) = chain().await;
        let chain_id = blockchain.storage.get_chain_config().chain_id;
        let options = CallBundleOptions {
            cancelled: Some(Arc::new(AtomicBool::new(true))),
            ..Default::default()
        };
        let result = blockchain.call_bundle_with_options(
            &genesis,
            &bundle_header(&genesis),
            &[(looping_tx(chain_id), SENDER)],
            options,
        );
        assert!(
            matches!(result, Err(CallBundleError::Cancelled)),
            "{result:?}"
        );
        // A flag that stays down changes nothing.
        let options = CallBundleOptions {
            cancelled: Some(Arc::new(AtomicBool::new(false))),
            ..Default::default()
        };
        let result = blockchain
            .call_bundle_with_options(
                &genesis,
                &bundle_header(&genesis),
                &[(looping_tx(chain_id), SENDER)],
                options,
            )
            .unwrap();
        assert_eq!(result.results[0].error.as_deref(), Some("out of gas"));
    }

    /// Cancellation SHALL reach a transaction already running: a check that is false at
    /// the boundary before the transaction and true from then on stops it inside the EVM,
    /// where without a check the same transaction loops until its gas is gone.
    #[tokio::test]
    async fn cancellation_reaches_inside_a_running_transaction() {
        let (blockchain, genesis) = chain().await;
        let chain_id = blockchain.storage.get_chain_config().chain_id;
        let header = bundle_header(&genesis);
        let txs = [(looping_tx(chain_id), SENDER)];
        let evm = || {
            let db = StoreVmDatabase::new(blockchain.storage.clone(), genesis.clone()).unwrap();
            blockchain.new_evm(db).unwrap()
        };
        let ran = blockchain
            .execute_bundle(evm(), &genesis, &header, &txs, None)
            .unwrap();
        assert_eq!(ran.results[0].error.as_deref(), Some("out of gas"));
        assert!(!ran.results[0].success);

        let checks = std::sync::atomic::AtomicUsize::new(0);
        let check = || checks.fetch_add(1, Ordering::Relaxed) >= 1;
        let result = blockchain.execute_bundle(evm(), &genesis, &header, &txs, Some(&check));
        assert!(
            matches!(result, Err(CallBundleError::Cancelled)),
            "{result:?}"
        );
        assert!(checks.load(Ordering::Relaxed) >= 2);
    }
}
