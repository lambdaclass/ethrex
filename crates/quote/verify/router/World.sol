// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity 0.8.33;

import "./Base.sol";
import {ROUTER_CODE} from "./Code.sol";

uint256 constant LEG = 119;
// The last kind of leg.
uint8 constant LAST = 11;
bytes4 constant TRANSFER = 0xa9059cbb;
bytes4 constant TRANSFER_FROM = 0x23b872dd;
bytes4 constant V3_SWAP = 0x128acb08;
bytes4 constant REDEEM = 0xba087652;
bytes4 constant MAKER_SWAP = bytes4(keccak256("swap(address,address,uint256,uint256,address,uint256)"));
bytes4 constant UNLOCK = 0x48c89491;
bytes4 constant BALANCER_SWAP = bytes4(
    keccak256(
        "swap((bytes32,uint8,address,address,uint256,bytes),(address,bool,address,bool),uint256,uint256)"
    )
);
bytes4 constant MAVERICK_SWAP = bytes4(keccak256("swap(address,(uint256,bool,bool,int32),bytes)"));
address constant BALANCER = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;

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

struct MaverickSwap {
    uint256 amount;
    bool tokenAIn;
    bool exactOutput;
    int32 tickLimit;
}

/// Every contract outside the router: tokens, pools, WETH and the V4 manager. It answers anything
/// to any call, and lets any address call the router first. The one honest part is
/// that the V4 manager's `unlock` calls `unlockCallback` back with the same bytes.
contract Actor {
    fallback() external payable {
        World world = World(payable(msg.sender == ROUTER ? WORLD : address(0)));
        if (address(world) == address(0)) return;
        world.called(msg.sig, msg.data);
        if (msg.sig == V3_SWAP) world.trading(address(this));

        if (address(this) == V4 && msg.sig == UNLOCK) {
            (bool ok,) = ROUTER.call(
                abi.encodeCall(IRouter.unlockCallback, (abi.decode(msg.data[4:], (bytes))))
            );
            if (!ok) revert();
            bytes memory empty = abi.encode(bytes(""));
            assembly {
                return(add(empty, 32), mload(empty))
            }
        }
        if (world.mayReenter()) world.reenter();
        if (msg.sig == V3_SWAP) world.trading(address(0));

        // The router passes every failure on, so a call that fails needs no more study, except
        // where the token's answer is what is checked.
        bytes memory answer = svm.createBytes(96, "answer");
        uint256 size = 96;
        if (msg.sig == TRANSFER || msg.sig == TRANSFER_FROM) {
            uint256 way = svm.createUint256("way");
            if (way == 0) revert();
            if (way == 1) size = 0;
        }
        assembly {
            return(add(answer, 32), size)
        }
    }
}

/// Fills transient slots of the router, to start in the middle of a swap.
contract Setter {
    fallback() external {
        (uint256 slot, uint256 value) = abi.decode(msg.data, (uint256, uint256));
        assembly {
            tstore(slot, value)
        }
    }
}

contract Getter {
    fallback() external {
        uint256 slot = abi.decode(msg.data, (uint256));
        assembly {
            mstore(0, tload(slot))
            return(0, 32)
        }
    }
}

address constant WORLD = 0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496;
address constant ALICE = address(0xA11Ce000000000000000000000000000000A11Ce);
address constant BOB = address(0xb0B0000000000000000000000000000000000B0B);

/// Keeps what the proofs talk about. Tests inherit it, so it lives at the test's address.
contract World {
    /// Who called the `swap` that runs, and the V3 pool being traded.
    address caller;
    address pool;
    /// What the leg that runs sells. Zero for ETH.
    address selling;
    bool reentered = true;
    /// The last `transfer` the router made.
    address lastToken;
    address lastTo;
    uint256 lastAmount;

    function build() internal {
        bytes memory code = type(Actor).runtimeCode;
        vm.etch(ROUTER, ROUTER_CODE);
        vm.etch(WETH, code);
        vm.etch(V4, code);
        vm.etch(ALICE, code);
        vm.etch(BOB, code);
        vm.deal(ROUTER, 1 << 128);
        pool = address(0);
    }

    function called(bytes4 sig, bytes calldata data) external {
        if (sig == TRANSFER_FROM) {
            // (a)
            (address from, address to,) = abi.decode(data[4:], (address, address, uint256));
            vm.assertTrue(caller != address(0) && from == caller && to == ROUTER);
        } else if (sig == TRANSFER) {
            (address to, uint256 amount) = abi.decode(data[4:], (address, uint256));
            (lastToken, lastTo, lastAmount) = (msg.sender, to, amount);
        } else if (sig == REDEEM) {
            (,, address owner) = abi.decode(data[4:], (uint256, address, address));
            vm.assertTrue(owner == ROUTER);
        } else if (sig == BALANCER_SWAP) {
            // The vault takes from `sender`, or from what it holds for it.
            (SingleSwap memory swap, Funds memory funds,,) =
                abi.decode(data[4:], (SingleSwap, Funds, uint256, uint256));
            vm.assertTrue(msg.sender == BALANCER);
            vm.assertTrue(funds.sender == ROUTER && funds.recipient == ROUTER);
            vm.assertTrue(!funds.fromInternalBalance && !funds.toInternalBalance);
            vm.assertTrue(swap.kind == 0 && swap.userData.length == 0);
        } else if (sig == MAVERICK_SWAP) {
            // Paid first, in full, and with no data, so the pool calls nobody back.
            (address to, MaverickSwap memory swap, bytes memory extra) =
                abi.decode(data[4:], (address, MaverickSwap, bytes));
            vm.assertTrue(to == ROUTER && extra.length == 0 && !swap.exactOutput);
            // An address without code takes note of nothing.
            if (selling.code.length != 0) {
                vm.assertTrue(lastToken == selling);
                vm.assertTrue(lastTo == msg.sender && lastAmount == swap.amount);
            }
        } else {
            vm.assertTrue(harmless(sig, data.length));
        }
    }

    /// The rest of what the router calls. None of it spends a third party's approval.
    function harmless(bytes4 sig, uint256 length) internal pure returns (bool) {
        return length == 0 // ETH, for the receiver or to stake
            || sig == 0x70a08231 // balanceOf
            || sig == 0xdd62ed3e // allowance
            || sig == 0x095ea7b3 // approve
            || sig == 0xd0e30db0 // deposit()
            || sig == 0x2e1a7d4d // withdraw
            || sig == 0x0902f1ac // getReserves
            || sig == 0x022c0d9f // V2 swap
            || sig == V3_SWAP || sig == UNLOCK
            || sig == 0xf3cd914c // V4 swap
            || sig == 0xa5841194 // sync
            || sig == 0x11da60b4 // settle
            || sig == 0x0b0d9c09 // take
            || sig == 0x3df02124 // Curve exchange
            || sig == bytes4(keccak256("exchange(uint256,uint256,uint256,uint256)"))
            || sig == bytes4(keccak256("getPoolId()"))
            || sig == 0x2668dfaa // Fluid swapIn
            || sig == 0x6e553f65 // vault deposit
            || sig == 0x0dfe1681 // token0
            || sig == 0xd21220a7 // token1
            || sig == 0x26599850 // Ring wrapTo
            || sig == MAKER_SWAP
            || converts(sig)
            || sig == 0x5dbd6059; // Ring unwrapTo, which burns the router's own
    }

    /// What legs of kind 8 call. The tokens they burn or wrap are the router's own.
    function converts(bytes4 sig) internal pure returns (bool) {
        return sig == bytes4(keccak256("eETH()")) || sig == bytes4(keccak256("wrap(uint256)"))
            || sig == bytes4(keccak256("burn(uint256)"))
            || sig == bytes4(keccak256("daiToUsds(address,uint256)"))
            || sig == bytes4(keccak256("usdsToDai(address,uint256)"))
            || sig == bytes4(keccak256("sellGem(address,uint256)"))
            || sig == bytes4(keccak256("buyGem(address,uint256)"))
            || sig == bytes4(keccak256("tout()"));
    }

    function trading(address which) external {
        pool = which;
    }

    function mayReenter() external returns (bool) {
        if (reentered) return false;
        return svm.createBool("reenter");
    }

    /// Any address calls any function of the router. The path ends there: a call that fails changes
    /// nothing, and `check_callback` shows that one that works leaves the router's state as it
    /// was, so what follows is what follows without it. By the same step any number of calls, one
    /// after the other or one inside the other, change nothing.
    function reenter() external {
        reentered = true;
        address who = svm.createAddress("who");
        vm.assume(who != address(0) && who != ROUTER);
        uint256 what = svm.createUint256("what");
        if (what == 0) {
            // (d)
            bytes memory data = abi.encodeCall(
                IRouter.swap,
                (
                    svm.createAddress("in2"),
                    svm.createUint256("amount2"),
                    svm.createAddress("out2"),
                    svm.createUint256("min2"),
                    svm.createAddress("to2"),
                    svm.createUint256("deadline2"),
                    svm.createBytes(1 + LEG, "legs2")
                )
            );
            vm.prank(who);
            (bool ok,) = ROUTER.call(data);
            vm.assertTrue(!ok);
        } else {
            callback(who, what, pool);
        }
        vm.assume(false);
    }

    /// (b) A callback works for `allowed` only.
    function callback(address who, uint256 what, address allowed) internal {
        if (what == 1) {
            // An honest manager calls back only from the router's own `unlock`.
            vm.assume(who != V4);
            bytes memory data = abi.encodeCall(IRouter.unlockCallback, (svm.createBytes(LEG, "legs3")));
            vm.prank(who);
            (bool ok,) = ROUTER.call(data);
            vm.assertTrue(!ok);
        } else if (what == 4) {
            // Only the router itself tries a route.
            bytes memory data = abi.encodeCall(
                IRouter.attempt,
                (
                    svm.createAddress("held"),
                    svm.createUint256("least"),
                    svm.createBytes(1 + LEG, "legs4")
                )
            );
            vm.prank(who);
            (bool ok,) = ROUTER.call(data);
            vm.assertTrue(!ok);
        } else {
            int256 a = int256(svm.createUint256("delta0"));
            int256 b = int256(svm.createUint256("delta1"));
            bytes memory token = svm.createBytes(20, "paid");
            bytes memory data = what == 2
                ? abi.encodeCall(IRouter.uniswapV3SwapCallback, (a, b, token))
                : abi.encodeCall(IRouter.pancakeV3SwapCallback, (a, b, token));
            vm.prank(who);
            (bool ok,) = ROUTER.call(data);
            vm.assertTrue(!ok || who == allowed);
        }
    }

    function peek(uint256 slot) internal returns (uint256) {
        vm.etch(ROUTER, type(Getter).runtimeCode);
        (, bytes memory word) = ROUTER.call(abi.encode(slot));
        vm.etch(ROUTER, ROUTER_CODE);
        return abi.decode(word, (uint256));
    }

    function poke(uint256 slot, uint256 value) internal {
        vm.etch(ROUTER, type(Setter).runtimeCode);
        (bool ok,) = ROUTER.call(abi.encode(slot, value));
        vm.assume(ok);
        vm.etch(ROUTER, ROUTER_CODE);
    }

    /// Swaps in the router's format, each with the given kind or any unknown one if above LAST. All else is free.
    function legs(bool locked, uint8 kind, uint256 count) internal returns (bytes memory all) {
        all = abi.encodePacked(locked);
        for (uint256 i = 0; i < count; i++) {
            uint8 first = uint8(svm.createUint(8, "kind"));
            vm.assume(kind <= LAST ? first & 0x3f == kind : first & 0x3f > LAST);
            all = bytes.concat(all, bytes1(first), svm.createBytes(LEG - 1, "leg"));
        }
    }

    receive() external payable {}
}
