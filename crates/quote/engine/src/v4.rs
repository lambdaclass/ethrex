//! Finding Uniswap V4 pools.

use crate::{
    Kind, Pool, QuoteError, State, TIERS, V4_MANAGER, WETH,
    asked::Pairs,
    crowd::{Going, Keys, Rank},
    hex, load,
    load::View,
};
use ethrex_common::{Address, H160, H256, U256, types::Log, utils::keccak};
use std::collections::HashMap;

/// `keccak("Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)")`
const INITIALIZE: H256 = H256(hex(
    b"dd466e674ea557f56295e2d0218a125ea4b4f0f6f3307b95f85e6110838d6438",
));
/// `keccak("ModifyLiquidity(bytes32,address,int24,int24,int256,bytes32)")`
pub(crate) const MODIFY_LIQUIDITY: H256 = H256(hex(
    b"f208f4912782fd25c7f114ca3723a2d5dd6f3bcc3ac8db5af63baa85f711d5ec",
));
/// Remembers the key of every pool it holds a position in.
const POSITION_MANAGER: Address = H160(hex(b"bd216513d74c8cf14cf4747e6aaa6420ff64ee9e"));
const POOL_KEYS: u64 = 10;
/// Permissions in a hook's address that let it run around a swap, and so change what the swap
/// gives: before, after, and either returning amounts of its own.
const SWAP_HOOKS: u8 = 1 << 7 | 1 << 6 | 1 << 3 | 1 << 2;
/// Fees at or above 100%: the value that marks a fee set by a hook, or one nothing gets past.
const FEE_LIMIT: u32 = 1_000_000;

/// Plain pools followed for one pair.
pub(crate) const MOST_OF_A_PAIR: usize = 100;

/// What defines a pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    token0: Address,
    token1: Address,
    fee: u32,
    spacing: i32,
    hooks: Address,
}

#[derive(Default)]
pub(crate) struct Known {
    /// The settings of every pool seen, whatever its tokens.
    pub keys: Keys<Key>,
    /// How often each other id was looked up.
    looked: HashMap<H256, u8>,
}

/// Looks for the settings of an id. The position manager can get to know a pool later.
const MOST_LOOKS: u8 = 5;
/// Ids to count that for.
const MOST_LOOKED: usize = 200_000;

/// The pool id in a log, if it is about a V4 pool.
pub(crate) fn pool_in(log: &Log) -> Option<H256> {
    log.topics
        .get(1)
        .filter(|_| log.address == V4_MANAGER)
        .copied()
}

impl Known {
    /// Whether it is worth asking the position manager for a pool that a log does not describe.
    pub fn worth_a_look(&mut self, id: H256) -> bool {
        if self.looked.len() >= MOST_LOOKED && !self.looked.contains_key(&id) {
            self.looked.clear();
        }
        let looked = self.looked.entry(id).or_default();
        *looked = looked.saturating_add(1);
        *looked <= MOST_LOOKS
    }
}

impl Key {
    /// The settings most pools of a pair use. A pair with WETH also trades ETH itself.
    pub fn usual((token0, token1): &(Address, Address)) -> impl Iterator<Item = Self> + use<> {
        let mut pairs = vec![(*token0, *token1)];
        if *token0 == WETH {
            pairs.push((Address::zero(), *token1));
        } else if *token1 == WETH {
            pairs.push((Address::zero(), *token0));
        }
        pairs.into_iter().flat_map(|(token0, token1)| {
            TIERS.map(|(fee, spacing)| Self {
                token0,
                token1,
                fee,
                spacing,
                hooks: Address::zero(),
            })
        })
    }

    pub fn from_initialize(log: &Log) -> Option<Self> {
        let [kind, _, token0, token1] = log.topics.as_slice() else {
            return None;
        };
        let word = |i: usize| Some(U256::from_big_endian(log.data.get(32 * i..32 * i + 32)?));
        (*kind == INITIALIZE).then_some(())?;
        Some(Self {
            token0: Address::from(*token0),
            token1: Address::from(*token1),
            fee: load::low(word(0)?, 24).low_u32(),
            spacing: load::low(word(1)?, 24).low_u32() as i32,
            hooks: address(word(2)?),
        })
    }

    /// `None` if the position manager never held a position in the pool.
    pub fn from_position_manager(view: &View, id: H256) -> Result<Option<Self>, QuoteError> {
        // The mapping is by the first 25 bytes of the id.
        let mut short = [0; 32];
        short[..25].copy_from_slice(&id.0[..25]);
        let base = load::mapping(H256(short), load::index(POOL_KEYS));
        let word = |n| load::read(view, POSITION_MANAGER, load::after(base, n));
        let middle = word(1)?;
        Ok(Some(Self {
            token0: address(word(0)?),
            token1: address(middle),
            fee: load::low(middle >> 160, 24).low_u32(),
            spacing: load::low(middle >> 184, 24).low_u32() as i32,
            hooks: address(word(2)?),
        })
        .filter(|key| key.spacing != 0))
    }

    pub fn id(&self) -> H256 {
        let number = |n: u64| load::index(n);
        keccak(
            [
                H256::from(self.token0).0,
                H256::from(self.token1).0,
                number(self.fee.into()).0,
                number(self.spacing as u64).0,
                H256::from(self.hooks).0,
            ]
            .concat(),
        )
    }

    /// Whether the pool trades one of our pairs.
    pub fn wanted(&self, pairs: &Pairs) -> bool {
        pairs.has(self.token0, self.token1)
    }

    /// Whether swaps follow V4's own rules only.
    pub fn plain(&self) -> bool {
        self.hooks.0[19] & SWAP_HOOKS == 0 && self.fee < FEE_LIMIT
    }

    /// The settings of a pool that is followed.
    pub fn of(pool: &Pool) -> Option<Self> {
        let Kind::V4 {
            fee,
            spacing,
            hooks,
            ..
        } = pool.kind
        else {
            return None;
        };
        Some(Self {
            token0: pool.token0,
            token1: pool.token1,
            fee,
            spacing,
            hooks,
        })
    }

    /// What decides which pools of a pair are followed, as anybody can make more: usual settings,
    /// and then the liquidity, for what it is at its price.
    pub fn rank(&self, view: &View, going: &Going) -> Result<Rank, QuoteError> {
        let (_, _, kind) = self.describe();
        let price = load::price(view, &load::Place::new(V4_MANAGER, kind))?;
        let there = !price.sqrt_price.is_zero();
        let usual = self.hooks.is_zero() && TIERS.contains(&(self.fee, self.spacing));
        let sqrt_price = f64::from(price.sqrt_price) / 2f64.powi(96);
        let depth = match there {
            true => going.depth(self.tokens(), sqrt_price, price.liquidity),
            false => 0,
        };
        Ok((there && usual, depth, self.id()))
    }

    pub fn tokens(&self) -> (Address, Address) {
        (self.token0, self.token1)
    }

    /// The pool without its state.
    pub fn describe(&self) -> (Address, [Address; 2], Kind) {
        let kind = Kind::V4 {
            id: self.id(),
            fee: self.fee,
            spacing: self.spacing,
            hooks: self.hooks,
        };
        (V4_MANAGER, [self.token0, self.token1], kind)
    }

    /// The pool as it stands. `None` if it has no price yet.
    pub fn load(&self, view: &View) -> Result<Option<Pool>, QuoteError> {
        let (_, _, kind) = self.describe();
        let place = load::Place::new(V4_MANAGER, kind);
        if load::price(view, &place)?.sqrt_price.is_zero() {
            return Ok(None);
        }
        Ok(Some(Pool {
            address: V4_MANAGER,
            token0: self.token0,
            token1: self.token1,
            kind,
            state: State::V3(load::v3(view, &place)?),
        }))
    }
}

fn address(word: U256) -> Address {
    Address::from(H256(load::low(word, 160).to_big_endian()))
}
