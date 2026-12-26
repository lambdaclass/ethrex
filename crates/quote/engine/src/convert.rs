//! Contracts that turn one token into another at a rate of their own rather than from a pool:
//! staking, and Sky's stablecoins. Followed by trying swaps in them, like vaults.
//!
//! Lido and ether.fi pay ETH back only after a wait, so those two go one way.

use crate::{Kind, WETH, hex};
use ethrex_common::{Address, H160};

const fn at(address: &[u8]) -> Address {
    H160(hex(address))
}

const USDC: Address = at(b"a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
const DAI: Address = at(b"6b175474e89094c44da98b954eedeac495271d0f");
const USDS: Address = at(b"dc035d45d973e3ec169d2276ddab16f1e407384f");
const WSTETH: Address = at(b"7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0");
const WEETH: Address = at(b"cd5fe23c85820f7b72d0926fc9b05b43e359b7ee");
const RETH: Address = at(b"ae78736cd615f374d3085123a210448e74fc6393");

/// How the router has to talk to a contract. The numbers are the router's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Converter {
    /// Stakes the ETH it is sent.
    Lido = 0,
    EtherFi = 1,
    /// Takes ETH while there is room, and gives it back while some is waiting to be staked.
    RocketPool = 2,
    /// DAI and USDS, one for one.
    DaiUsds = 3,
    /// USDC and one of Sky's stablecoins, one for one unless Sky sets a fee.
    Psm = 4,
}

impl Converter {
    pub fn name(self) -> &'static str {
        match self {
            Self::Lido => "lido",
            Self::EtherFi => "etherfi",
            Self::RocketPool => "rocketpool",
            Self::DaiUsds => "sky",
            Self::Psm => "sky_psm",
        }
    }
}

/// Each with its contract and its tokens. "Forward" sells the first.
const CONVERTERS: [(Converter, Address, [Address; 2]); 6] = [
    (Converter::Lido, WSTETH, [WETH, WSTETH]),
    (
        Converter::EtherFi,
        at(b"308861a430be4cce5502d0a12724771fc6daf216"),
        [WETH, WEETH],
    ),
    (
        Converter::RocketPool,
        at(b"ce15294273cfb9d9b628f4d61636623decdf4fdc"),
        [WETH, RETH],
    ),
    (
        Converter::DaiUsds,
        at(b"3225737a9bbb6473cb4a45b7244aca2befdb276a"),
        [DAI, USDS],
    ),
    (
        Converter::Psm,
        at(b"f6e72db5454dd049d0788e411b06cfaf16853042"),
        [USDC, DAI],
    ),
    (
        Converter::Psm,
        at(b"a188eec8f81263234da3622a406892f3d630f98c"),
        [USDC, USDS],
    ),
];

/// Those between two tokens, given in either order.
pub(crate) fn between(
    a: Address,
    b: Address,
) -> impl Iterator<Item = (Address, [Address; 2], Kind)> {
    CONVERTERS
        .into_iter()
        .filter(move |(_, _, tokens)| *tokens == [a, b] || *tokens == [b, a])
        .map(|(converter, address, tokens)| (address, tokens, Kind::Converter(converter)))
}
