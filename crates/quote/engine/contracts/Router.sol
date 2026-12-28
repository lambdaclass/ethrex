// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity 0.8.33;

interface IERC20 {
    function balanceOf(address owner) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
}

interface IWETH {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

interface IV2Pair {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint112, uint112, uint32);
    function swap(uint256 out0, uint256 out1, address to, bytes calldata data) external;
}

/// Ring's wrapped tokens.
interface IWrapper {
    function wrapTo(uint256 amount, address to) external returns (uint256);
    function unwrapTo(uint256 amount, address to) external;
}

/// A market maker. It is paid before it is asked to swap.
interface IMaker {
    function swap(
        address sold,
        address bought,
        uint256 amount,
        uint256 minOut,
        address to,
        uint256 deadline
    ) external;
}

/// Staking contracts that mint their token for ETH. Not all tell how much. As everywhere here,
/// an answer that is not used is not declared, since asking for one that is missing reverts.
interface IStaking {
    function deposit() external payable;
}

interface IWeETH {
    function eETH() external view returns (address);
    function wrap(uint256 amount) external;
}

interface IRETH {
    function burn(uint256 amount) external;
}

interface IDaiUsds {
    function daiToUsds(address to, uint256 amount) external;
    function usdsToDai(address to, uint256 amount) external;
}

interface IPsm {
    function sellGem(address to, uint256 gems) external;
    function buyGem(address to, uint256 gems) external;
    function tout() external view returns (uint256);
}

interface IV3Pool {
    function swap(address to, bool zeroForOne, int256 amount, uint160 limit, bytes calldata data)
        external
        returns (int256, int256);
}

/// Curve pools for tokens of unequal value count tokens in another type.
interface ICurveUnequal {
    function exchange(uint256 i, uint256 j, uint256 amount, uint256 minOut) external;
}

struct SingleSwap {
    bytes32 poolId;
    uint8 kind;
    address assetIn;
    address assetOut;
    uint256 amount;
    bytes userData;
}

struct Funds {
    address sender;
    bool fromInternalBalance;
    address recipient;
    bool toInternalBalance;
}

interface IBalancerVault {
    function swap(SingleSwap calldata swap, Funds calldata funds, uint256 limit, uint256 deadline)
        external;
}

interface IBalancerPool {
    function getPoolId() external view returns (bytes32);
}

struct MaverickSwap {
    uint256 amount;
    bool tokenAIn;
    bool exactOutput;
    int32 tickLimit;
}

interface IMaverickPool {
    function swap(address to, MaverickSwap calldata params, bytes calldata data) external;
}

interface ICurvePool {
    function exchange(int128 i, int128 j, uint256 amount, uint256 minOut) external;
}

interface IVault {
    function deposit(uint256 assets, address to) external;
    function redeem(uint256 shares, address to, address owner) external;
}

interface IFluidPool {
    function swapIn(bool zeroForOne, uint256 amount, uint256 minOut, address to)
        external
        payable
        returns (uint256);
}

struct PoolKey {
    address currency0;
    address currency1;
    uint24 fee;
    int24 tickSpacing;
    address hooks;
}

struct SwapParams {
    bool zeroForOne;
    int256 amount;
    uint160 limit;
}

interface IV4Manager {
    function unlock(bytes calldata data) external returns (bytes memory);
    function swap(PoolKey calldata key, SwapParams calldata params, bytes calldata hookData)
        external
        returns (int256);
    function sync(address currency) external;
    function settle() external payable returns (uint256);
    function take(address currency, address to, uint256 amount) external;
}

/// Runs the routes that `quote_swap` answers with.
///
/// The contract has no owner and keeps no tokens between transactions. Whatever is left here, by
/// mistake or by rounding, goes to whoever asks for it next. It only ever takes tokens from its
/// caller, so approving it does not let others spend them.
///
/// `legs` is a route, or a route to try and another to run if that one does not work out:
///
///     0    1   TRY
///     1   16   least output of the first route. With less, the second runs
///    17    4   gas the first route may use
///    21    3   length of the first route
///    24        the first route, then the second
///
/// A route starts with a byte that tells whether to run inside the Uniswap V4 manager's lock,
/// which V4 pools and loans need. Then come the swaps, `LEG` bytes each:
///
///     0    1   kind, plus FORWARD to sell the pool's first token, plus LOAN if it is not in hand yet
///     1   20   pool; Ekubo: 8 bytes of fee, 4 of pool type, and nothing
///    21   20   token sold, zero if the pool takes ETH itself
///    41   20   token bought, zero if the pool pays ETH itself
///    61   16   amount to sell
///    77   16   what the plan had in hand of that token
///    93    3   V4: fee; converter: which, see `convert`; Curve: position of the token sold; V2: input kept after the fee, in 1e-4
///    96    3   V4: tick spacing; Curve: position of the token bought
///    99   20   V4: hooks; Ekubo: extension
///
/// Earlier swaps can give a little more or less than planned. So a leg sells the planned share of
/// what is in hand, which is the planned amount if all went as planned. ETH waits as WETH.
contract Router {
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant BALANCER = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    IV4Manager constant V4 = IV4Manager(0x000000000004444c5dc75cB358380D2e3dE08A90);

    /// Ekubo's cores, each of which holds all pools of its version.
    address constant EKUBO = 0x00000000000014aA86C5d3c41765bb24e11bd701;
    address constant EKUBO_V2 = 0xe0e0e08A6A4b9Dc7bD67BCB7aadE5cF48157d444;

    uint256 constant LEG = 119;
    uint8 constant FORWARD = 0x80;
    uint8 constant LOAN = 0x40;
    uint8 constant TRY = 2;

    uint160 constant LOWEST = 4295128740;
    uint160 constant HIGHEST = 1461446703485210103287273052203988822378723970341;

    /// Ekubo's lowest and highest price, as it packs them.
    uint256 constant EKUBO_LOWEST = 0x00000000400065a8177fae27;
    uint256 constant EKUBO_HIGHEST = 0xffff9a5889f795069a41a8a3;

    /// Transient slots: whether a swap is running, and the V3 pool that may ask to be paid. What
    /// is owed of a token is kept at the token's own address, so these two lie past all addresses.
    uint256 constant BUSY = 1 << 160;
    uint256 constant PAYEE = 1 << 161;

    error Late();
    error Busy();
    error TooLittle(uint256 out);
    error NotAllowed();
    error TokenFailed(address token);

    receive() external payable {}

    /// Sells `amountIn` for at least `minOut`. Address zero stands for ETH, which is sent along.
    function swap(
        address tokenIn,
        uint256 amountIn,
        address tokenOut,
        uint256 minOut,
        address to,
        uint256 deadline,
        bytes calldata legs
    ) external payable returns (uint256 out) {
        if (block.timestamp > deadline) revert Late();
        if (load(BUSY) != 0) revert Busy();
        store(BUSY, 1);
        if (tokenIn == address(0)) {
            if (msg.value != amountIn) revert NotAllowed();
            IWETH(WETH).deposit{value: amountIn}();
        } else {
            if (msg.value != 0) revert NotAllowed();
            callToken(tokenIn, abi.encodeWithSelector(0x23b872dd, msg.sender, address(this), amountIn));
        }
        address held = asWeth(tokenOut);
        if (uint8(legs[0]) == TRY) {
            uint256 end = 24 + uint256(uint24(bytes3(legs[21:])));
            uint256 most = uint32(bytes4(legs[17:]));
            // A call of its own, so that what a failed route did is undone.
            try this.attempt{gas: most}(held, uint128(bytes16(legs[1:])), legs[24:end]) {}
            catch {
                start(legs[end:]);
            }
        } else {
            start(legs);
        }

        out = IERC20(held).balanceOf(address(this));
        if (out < minOut) revert TooLittle(out);
        if (tokenOut == address(0)) {
            IWETH(WETH).withdraw(out);
            (bool ok,) = to.call{value: out}("");
            if (!ok) revert TokenFailed(address(0));
        } else {
            pay(tokenOut, to, out);
        }
        store(BUSY, 0);
    }

    /// The first of two routes. Only `swap` gets to call this.
    function attempt(address held, uint256 least, bytes calldata legs) external {
        if (msg.sender != address(this)) revert NotAllowed();
        start(legs);
        uint256 out = IERC20(held).balanceOf(address(this));
        if (out < least) revert TooLittle(out);
    }

    function start(bytes calldata legs) private {
        if (legs[0] == 0) run(legs[1:]);
        else V4.unlock(legs[1:]);
    }

    function unlockCallback(bytes calldata legs) external returns (bytes memory) {
        if (msg.sender != address(V4) || load(BUSY) == 0) revert NotAllowed();
        run(legs);
        for (uint256 at = 0; at < legs.length; at += LEG) {
            if (uint8(legs[at]) & LOAN == 0) continue;
            address token = asWeth(address(bytes20(legs[at + 21:])));
            uint256 owed = load(uint160(token));
            if (owed == 0) continue;
            store(uint160(token), 0);
            settle(token, owed);
        }
        return "";
    }

    function uniswapV3SwapCallback(int256 delta0, int256 delta1, bytes calldata data) external {
        payPool(delta0, delta1, data);
    }

    function pancakeV3SwapCallback(int256 delta0, int256 delta1, bytes calldata data) external {
        payPool(delta0, delta1, data);
    }

    function payPool(int256 delta0, int256 delta1, bytes calldata data) private {
        if (load(PAYEE) != uint160(msg.sender)) revert NotAllowed();
        pay(address(bytes20(data)), msg.sender, uint256(delta0 > 0 ? delta0 : delta1));
    }

    function run(bytes calldata legs) private {
        for (uint256 at = 0; at < legs.length; at += LEG) {
            step(legs[at:at + LEG]);
        }
    }

    function step(bytes calldata leg) private {
        uint8 kind = uint8(leg[0]);
        address sold = address(bytes20(leg[21:]));
        uint256 amount = uint128(bytes16(leg[61:]));
        address token = asWeth(sold);
        if (kind & LOAN != 0) {
            // Only `unlockCallback` clears what is owed. Left behind, it would eat into the next
            // swap of the same transaction, which can be somebody else's.
            if (msg.sender != address(V4)) revert NotAllowed();
            store(uint160(token), load(uint160(token)) + amount);
            V4.take(token, address(this), amount);
        } else {
            uint256 planned = uint128(bytes16(leg[77:]));
            uint256 held = IERC20(token).balanceOf(address(this)) - load(uint160(token));
            if (held != planned) amount = amount == planned ? held : amount * held / planned;
        }
        trade(kind & 0x3f, kind & FORWARD != 0, leg, sold, amount);
    }

    function trade(uint8 kind, bool forward, bytes calldata leg, address sold, uint256 amount) private {
        address pool = address(bytes20(leg[1:]));
        if (kind == 0) {
            pay(sold, pool, amount);
            tradeV2(forward, leg, pool, amount);
        } else if (kind == 1) {
            store(PAYEE, uint160(pool));
            IV3Pool(pool).swap(
                address(this), forward, int256(amount), forward ? LOWEST : HIGHEST, abi.encodePacked(sold)
            );
            store(PAYEE, 0);
        } else if (kind == 2) {
            tradeV4(forward, leg, sold, amount);
        } else if (kind == 3) {
            allow(sold, pool, amount);
            int128 i = int128(uint128(uint24(bytes3(leg[93:]))));
            int128 j = int128(uint128(uint24(bytes3(leg[96:]))));
            ICurvePool(pool).exchange(i, j, amount, 0);
        } else if (kind == 4) {
            uint256 value = 0;
            if (sold == address(0)) {
                IWETH(WETH).withdraw(amount);
                value = amount;
            } else {
                allow(sold, pool, amount);
            }
            uint256 out = IFluidPool(pool).swapIn{value: value}(forward, amount, 0, address(this));
            if (address(bytes20(leg[41:])) == address(0)) IWETH(WETH).deposit{value: out}();
        } else if (kind == 5) {
            // The first token is what the vault holds, the second its shares.
            if (forward) {
                allow(sold, pool, amount);
                IVault(pool).deposit(amount, address(this));
            } else {
                IVault(pool).redeem(amount, address(this), address(this));
            }
        } else if (kind == 6) {
            // A V2 pair of wrapped tokens, which only this step gets to see.
            (address wrapped, address other) = (IV2Pair(pool).token0(), IV2Pair(pool).token1());
            if (!forward) (wrapped, other) = (other, wrapped);
            allow(sold, wrapped, amount);
            amount = IWrapper(wrapped).wrapTo(amount, pool);
            IWrapper(other).unwrapTo(tradeV2(forward, leg, pool, amount), address(this));
        } else if (kind == 7) {
            pay(sold, pool, amount);
            address bought = address(bytes20(leg[41:]));
            IMaker(pool).swap(sold, bought, amount, 0, address(this), block.timestamp);
        } else if (kind == 8) {
            convert(uint24(bytes3(leg[93:])), forward, leg, sold, pool, amount);
        } else if (kind == 9) {
            allow(sold, BALANCER, amount);
            IBalancerVault(BALANCER).swap(
                SingleSwap(IBalancerPool(pool).getPoolId(), 0, sold, address(bytes20(leg[41:])), amount, ""),
                Funds(address(this), false, address(this), false),
                0,
                block.timestamp
            );
        } else if (kind == 10) {
            // Without data, the pool counts what it has been paid already.
            pay(sold, pool, amount);
            int32 limit = forward ? type(int32).max : type(int32).min;
            IMaverickPool(pool).swap(address(this), MaverickSwap(amount, forward, false, limit), "");
        } else if (kind == 11) {
            allow(sold, pool, amount);
            uint256 i = uint24(bytes3(leg[93:]));
            uint256 j = uint24(bytes3(leg[96:]));
            ICurveUnequal(pool).exchange(i, j, amount, 0);
        } else if (kind == 12) {
            // It calls back within its lock.
            callEkubo(EKUBO, 0, abi.encodePacked(bytes4(0xf83d08ba), leg, uint128(amount)));
        } else if (kind == 13) {
            callEkubo(EKUBO_V2, 0, abi.encodePacked(bytes4(0xf83d08ba), leg, uint128(amount)));
        } else {
            revert NotAllowed();
        }
    }

    /// Turns a token into another at a rate that the contract sets. Each contract has calls of its
    /// own. They are spelled out here, never taken from the caller, who could otherwise make this
    /// contract spend what others approved.
    function convert(
        uint256 which,
        bool forward,
        bytes calldata leg,
        address sold,
        address pool,
        uint256 amount
    ) private {
        if (which < 3 && forward) {
            // The first token is ETH.
            IWETH(WETH).withdraw(amount);
            if (which == 0) {
                // Lido's wstETH stakes and wraps what it is sent.
                (bool ok,) = pool.call{value: amount}("");
                if (!ok) revert TokenFailed(pool);
            } else {
                IStaking(pool).deposit{value: amount}();
                if (which == 1) {
                    // ether.fi: the token bought is the wrapped form of what comes out.
                    address wrapped = address(bytes20(leg[41:]));
                    address inner = IWeETH(wrapped).eETH();
                    uint256 got = IERC20(inner).balanceOf(address(this));
                    allow(inner, wrapped, got);
                    IWeETH(wrapped).wrap(got);
                }
            }
        } else if (which == 2) {
            // Rocket Pool's token itself pays ETH.
            IRETH(sold).burn(amount);
            IWETH(WETH).deposit{value: address(this).balance}();
        } else if (which == 3) {
            allow(sold, pool, amount);
            if (forward) IDaiUsds(pool).daiToUsds(address(this), amount);
            else IDaiUsds(pool).usdsToDai(address(this), amount);
        } else if (which == 4) {
            // USDC has 6 decimals, Sky's stablecoins 18.
            allow(sold, pool, amount);
            if (forward) IPsm(pool).sellGem(address(this), amount);
            else IPsm(pool).buyGem(address(this), amount * 1e18 / (1e18 + IPsm(pool).tout()) / 1e12);
        } else {
            revert NotAllowed();
        }
    }

    /// The pair has been paid already.
    function tradeV2(bool forward, bytes calldata leg, address pool, uint256 amount)
        private
        returns (uint256 out)
    {
        (uint256 from, uint256 to,) = IV2Pair(pool).getReserves();
        if (!forward) (from, to) = (to, from);
        amount *= uint24(bytes3(leg[93:]));
        out = amount * to / (from * 10000 + amount);
        IV2Pair(pool).swap(forward ? 0 : out, forward ? out : 0, address(this), "");
    }

    function tradeV4(bool forward, bytes calldata leg, address sold, uint256 amount) private {
        address bought = address(bytes20(leg[41:]));
        PoolKey memory key = PoolKey({
            currency0: forward ? sold : bought,
            currency1: forward ? bought : sold,
            fee: uint24(bytes3(leg[93:])),
            tickSpacing: int24(uint24(bytes3(leg[96:]))),
            hooks: address(bytes20(leg[99:]))
        });
        int256 delta = V4.swap(key, SwapParams(forward, -int256(amount), forward ? LOWEST : HIGHEST), "");
        (int256 paid, int256 got) = (delta >> 128, int256(int128(delta)));
        if (!forward) (paid, got) = (got, paid);
        settle(sold, uint256(-paid));
        V4.take(bought, address(this), uint256(got));
        if (bought == address(0)) IWETH(WETH).deposit{value: uint256(got)}();
    }

    /// Ekubo's lock is ours: swap and settle. The name gives it a selector that Ekubo likes. What
    /// was passed to the lock follows its number.
    function locked_6416899205(uint256) external {
        tradeEkubo(EKUBO);
    }

    /// The same for its second version.
    function locked(uint256) external {
        tradeEkubo(EKUBO_V2);
    }

    /// The second version asks for what it is owed. The amount follows the token.
    function payCallback(uint256, address token) external {
        if (msg.sender != EKUBO_V2 || load(BUSY) == 0) revert NotAllowed();
        pay(token, EKUBO_V2, uint256(bytes32(msg.data[68:])));
    }

    function tradeEkubo(address core) private {
        if (msg.sender != core || load(BUSY) == 0) revert NotAllowed();
        bytes calldata leg = msg.data[36:];
        bool forward = uint8(leg[0]) & FORWARD != 0;
        address sold = address(bytes20(leg[21:]));
        address bought = address(bytes20(leg[41:]));
        (int256 delta0, int256 delta1) = askEkubo(core, leg, forward, sold, bought);
        (uint256 paid, uint256 got) =
            forward ? (uint256(delta0), uint256(-delta1)) : (uint256(delta1), uint256(-delta0));
        if (sold == address(0)) {
            IWETH(WETH).withdraw(paid);
            callEkubo(core, paid, "");
        } else if (core == EKUBO) {
            callEkubo(core, 0, abi.encodeWithSelector(0xf9b6a796, sold));
            pay(sold, core, paid);
            callEkubo(core, 0, abi.encodeWithSelector(0x12e103f1, sold));
        } else {
            callEkubo(core, 0, abi.encodeWithSelector(0x0c11dedd, sold, paid));
        }
        callEkubo(
            core,
            0,
            core == EKUBO
                ? abi.encodePacked(bytes4(0x3ccfd60b), bought, address(this), uint128(got))
                : abi.encodeWithSelector(0x03a65ab6, bought, address(this), got)
        );
        if (bought == address(0)) IWETH(WETH).deposit{value: got}();
    }

    /// Swaps, and gives what the pool gets of each token.
    function askEkubo(address core, bytes calldata leg, bool forward, address sold, address bought)
        private
        returns (int256, int256)
    {
        uint256 amount = uint128(bytes16(leg[LEG:]));
        uint256 limit = forward ? EKUBO_LOWEST : EKUBO_HIGHEST;
        bytes memory key = abi.encodePacked(
            bytes4(0),
            abi.encode(forward ? sold : bought, forward ? bought : sold),
            bytes20(leg[99:]),
            bytes12(leg[1:])
        );
        if (core == EKUBO) {
            // The price to stop at, the amount, and a bit for selling the second token.
            uint256 params = limit << 160 | amount << 32 | (forward ? 0 : 1 << 31);
            int256 delta = abi.decode(callEkubo(core, 0, abi.encodePacked(key, params)), (int256));
            return (delta >> 128, int256(int128(delta)));
        }
        return abi.decode(
            callEkubo(core, 0, abi.encodePacked(key, abi.encode(amount, !forward, limit, 0))),
            (int256, int256)
        );
    }

    function callEkubo(address core, uint256 value, bytes memory data)
        private
        returns (bytes memory answer)
    {
        bool ok;
        (ok, answer) = core.call{value: value}(data);
        if (!ok) revert TokenFailed(core);
    }

    /// Pays the V4 manager.
    function settle(address token, uint256 amount) private {
        if (token == address(0)) {
            IWETH(WETH).withdraw(amount);
            V4.settle{value: amount}();
        } else {
            V4.sync(token);
            pay(token, address(V4), amount);
            V4.settle();
        }
    }

    function asWeth(address token) private pure returns (address) {
        return token == address(0) ? WETH : token;
    }

    function pay(address token, address to, uint256 amount) private {
        callToken(token, abi.encodeWithSelector(0xa9059cbb, to, amount));
    }

    /// Lets a pool take a token from here. There is nothing to take but during a swap.
    function allow(address token, address pool, uint256 amount) private {
        if (IERC20(token).allowance(address(this), pool) < amount) {
            callToken(token, abi.encodeWithSelector(0x095ea7b3, pool, type(uint256).max));
        }
    }

    /// Some tokens return nothing where others return true.
    function callToken(address token, bytes memory data) private {
        (bool ok, bytes memory answer) = token.call(data);
        if (!ok || (answer.length != 0 && !abi.decode(answer, (bool)))) revert TokenFailed(token);
    }

    function load(uint256 slot) private view returns (uint256 value) {
        assembly ("memory-safe") {
            value := tload(slot)
        }
    }

    function store(uint256 slot, uint256 value) private {
        assembly ("memory-safe") {
            tstore(slot, value)
        }
    }
}
