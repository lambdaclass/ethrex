//! Questions to contracts, answered by running them as in the block after the head: the first
//! block a trader can still reach.
//!
//! Slipstream pools ask their factory for the fee on every swap, and the factory asks a contract
//! that the exchange can replace. The usual one follows how far the price has moved lately, so
//! the fee changes with every block even if nobody trades. It can also add a tax for transactions
//! that tip the builder, through a module that is not set on Ethereum (checked on 28 December
//! 2026). The questions here come without a tip, so quotes would leave such a tax out. Fluid pools move with the interest on
//! what they lend and borrow, and with a price range that can shift over time.

use crate::{QuoteError, pinned, swap::ANSWER_GAS};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{BlockHeader, GenericTransaction, TxKind},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use ethrex_vm::{Evm, ExecutionResult, VmDatabase, backends::ExecutionGasCap};
use std::sync::Arc;

/// Selector of `fee()`.
const FEE: [u8; 4] = [0xdd, 0xca, 0x3f, 0x43];
/// Selector of `balanceOf(address)`.
const BALANCE: [u8; 4] = [0x70, 0xa0, 0x82, 0x31];
/// Some reads and arithmetic.
const GAS: u64 = 5_000_000;
/// Seconds between blocks.
const SLOT: u64 = 12;

/// What is known of the block after `head`.
pub(crate) fn next_header(head: &BlockHeader) -> BlockHeader {
    BlockHeader {
        number: head.number + 1,
        timestamp: head.timestamp + SLOT,
        parent_hash: head.hash(),
        ..head.clone()
    }
}

/// Makes more of the same [`NextBlock`], for threads of their own.
pub(crate) type More<'a> = &'a (dyn Fn() -> Result<NextBlock, QuoteError> + Sync);

/// What contracts read: accounts, and storage slots of theirs. `None` if it cannot be told.
pub(crate) type Heard = Option<Vec<Read>>;
/// An account, or a slot of its storage.
pub(crate) type Read = (Address, Option<H256>);

pub(crate) struct NextBlock {
    vm: Evm,
    header: BlockHeader,
    /// It comes a slot after its parent.
    on_time: bool,
    /// What contracts read, once somebody wants to know. An error if a call did not tell.
    heard: Option<Result<Vec<Read>, ()>>,
}

impl NextBlock {
    pub fn after(store: &Store, head: &BlockHeader) -> Result<Self, QuoteError> {
        Ok(Self::over(pinned(store, head)?, head))
    }

    /// As [`Self::after`], on a state of the block's that may have changes on top.
    pub fn over(state: impl VmDatabase + 'static, head: &BlockHeader) -> Self {
        Self {
            vm: Evm::new_for_l1(state, Arc::new(NativeCrypto)),
            header: next_header(head),
            on_time: true,
            heard: None,
        }
    }

    /// The same as in a block that has been built already.
    pub fn in_block(mut self, header: &BlockHeader) -> Self {
        self.on_time = self.header.timestamp == header.timestamp;
        self.header = header.clone();
        self
    }

    /// Whether its time is the one that pools were sampled for.
    pub fn on_time(&self) -> bool {
        self.on_time
    }

    pub fn time(&self) -> u64 {
        self.header.timestamp
    }

    /// Notes from now on which slots contracts read. It takes a few runs of each call.
    pub fn listen(&mut self) {
        self.heard = Some(Ok(Vec::new()));
    }

    /// The slots read since [`Self::listen`].
    pub fn heard(&mut self) -> Heard {
        self.heard.take()?.ok()
    }

    /// What a contract answers, or else what it reverts with. `None` if it does neither.
    pub fn call(&mut self, to: Address, input: Vec<u8>) -> Option<Result<Bytes, Bytes>> {
        self.call_with(to, input, GAS)
    }

    /// The same of a token, which can be anybody's.
    pub fn ask(&mut self, token: Address, input: Vec<u8>) -> Option<Bytes> {
        self.call_with(token, input, ANSWER_GAS)?.ok()
    }

    fn call_with(&mut self, to: Address, input: Vec<u8>, gas: u64) -> Option<Result<Bytes, Bytes>> {
        let call = GenericTransaction {
            to: TxKind::Call(to),
            input: input.into(),
            gas: Some(gas),
            ..Default::default()
        };
        if let Some(heard) = &mut self.heard {
            match (self.vm.create_access_list(&call, &self.header), &mut *heard) {
                (Ok((_, list, _)), Ok(heard)) => {
                    for (account, slots) in list {
                        heard.push((account, None));
                        heard.extend(slots.into_iter().map(|slot| (account, Some(slot))));
                    }
                }
                _ => *heard = Err(()),
            }
        }
        let done = self
            .vm
            .simulate_tx_from_generic(&call, &self.header, ExecutionGasCap::Lifted);
        match done {
            Ok(ExecutionResult::Success { output, .. }) => Some(Ok(output)),
            Ok(ExecutionResult::Revert { output, .. }) => Some(Err(output)),
            _ => None,
        }
    }

    /// What someone has of a token. `None` if the token does not say.
    pub fn balance(&mut self, token: Address, owner: Address) -> Option<u128> {
        let question = [&BALANCE[..], &[0; 12], owner.as_bytes()].concat();
        let answer = self.ask(token, question)?;
        (answer.len() == 32)
            .then(|| u128::try_from(U256::from_big_endian(&answer)).ok())
            .flatten()
    }

    /// The ETH someone has.
    pub fn ether(&mut self, owner: Address) -> Option<u128> {
        let account = self.vm.db.get_account(owner).ok()?;
        u128::try_from(account.info.balance).ok()
    }

    /// The fee a pool will charge. `None` if it does not say.
    pub fn fee(&mut self, pool: Address) -> Option<u32> {
        let answer = self.call(pool, FEE.to_vec())?.ok()?;
        (answer.len() == 32)
            .then(|| u32::try_from(U256::from_big_endian(&answer)).ok())
            .flatten()
    }
}
