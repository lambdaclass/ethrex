// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity 0.8.33;

import "./World.sol";
import {BUSY_SLOT, PAYEE_SLOT} from "./Code.sol";

contract RouterProof is World {
    /// (b) With no swap running nobody gets anything out of a callback.
    function check_idle(address who, uint256 what) external {
        build();
        vm.assume(who != address(0) && who != ROUTER);
        if (what == 1) {
            vm.prank(who);
            (bool ok,) = ROUTER.call(
                abi.encodeCall(IRouter.unlockCallback, (svm.createBytes(LEG, "legs")))
            );
            assert(!ok);
        } else {
            callback(who, what, address(0));
        }
    }

    struct Ask {
        address who;
        address tokenIn;
        uint256 amountIn;
        address tokenOut;
        uint256 minOut;
        address to;
        uint256 deadline;
        uint256 value;
        uint256 time;
    }

    function ask() internal returns (Ask memory a) {
        a.who = svm.createAddress("sender");
        a.tokenIn = svm.createAddress("tokenIn");
        a.amountIn = svm.createUint256("amountIn");
        a.tokenOut = svm.createAddress("tokenOut");
        a.minOut = svm.createUint256("minOut");
        a.to = svm.createAddress("to");
        a.deadline = svm.createUint256("deadline");
        a.value = svm.createUint(128, "value");
        a.time = svm.createUint(64, "time");
        vm.assume(a.who != address(0) && a.who != ROUTER && a.who != V4);
    }

    function go(Ask memory a, bytes memory route) internal returns (bool ok, uint256 out) {
        vm.warp(a.time);
        vm.deal(a.who, 1 << 128);
        caller = a.who;
        reentered = false;
        vm.prank(a.who);
        bytes memory answer;
        (ok, answer) = ROUTER.call{value: a.value}(
            abi.encodeCall(
                IRouter.swap, (a.tokenIn, a.amountIn, a.tokenOut, a.minOut, a.to, a.deadline, route)
            )
        );
        reentered = true;
        if (ok) out = abi.decode(answer, (uint256));
    }

    /// (a), (b), (c) and (d) for a whole swap without legs, in or out of the manager's lock.
    function check_swap(bool locked) external {
        whole(legs(locked, 0, 0));
    }

    /// The same for two routes, whichever of them runs.
    function check_try(bool locked, bool locked2) external {
        whole(
            abi.encodePacked(
                uint8(2),
                uint128(svm.createUint(128, "least")),
                uint32(svm.createUint(32, "gas")),
                uint24(1),
                legs(locked, 0, 0),
                legs(locked2, 0, 0)
            )
        );
    }

    function whole(bytes memory route) internal {
        build();
        Ask memory a = ask();
        uint256 before = a.to.balance;
        (bool ok, uint256 out) = go(a, route);
        if (!ok) return;
        reached();
        assert(out >= a.minOut && a.time <= a.deadline);
        assert(a.value == (a.tokenIn == address(0) ? a.amountIn : 0));
        if (a.tokenOut != address(0)) {
            assert(lastTo == a.to && lastAmount == out && lastToken == a.tokenOut);
        } else if (a.to != ROUTER && a.to != a.who) {
            assert(a.to.balance == before + out);
        }
        assert(peek(BUSY_SLOT) == 0 && peek(PAYEE_SLOT) == 0);
    }

    /// One leg of any kind, run in the middle of a swap that owes any amount of the token sold.
    /// Every call out is checked for (a), (b) and (d), and the leg leaves BUSY and PAYEE as they
    /// were. So the same holds for any number of legs, one after the other.
    function leg(uint8 kind) internal {
        leg(kind, 0, 0);
    }

    /// Only legs with these marks: LOAN is 0x40 and FORWARD 0x80.
    function leg(uint8 kind, uint8 mask, uint8 marks) internal {
        build();
        // Only legs of kind 9 know this address. To the others it is one more pool, like ALICE.
        if (kind == 9) vm.etch(BALANCER, type(Actor).runtimeCode);
        bytes memory route = legs(true, kind, 1);
        vm.assume(uint8(route[1]) & mask == marks);
        address sold;
        assembly {
            sold := shr(96, mload(add(route, 54)))
            // Without the first byte, which `swap` takes off.
            let length := sub(mload(route), 1)
            route := add(route, 1)
            mstore(route, length)
        }
        selling = sold;
        if (sold == address(0)) sold = WETH;
        uint256 owed = svm.createUint256("owed");
        (uint256 other, uint256 debt) = (svm.createUint256("other"), svm.createUint256("debt"));
        vm.assume(other != BUSY_SLOT && other != PAYEE_SLOT && other != uint160(sold));
        poke(BUSY_SLOT, 1);
        poke(uint160(sold), owed);
        poke(other, debt);
        reentered = false;
        vm.prank(V4);
        (bool ok,) = ROUTER.call(abi.encodeCall(IRouter.unlockCallback, (route)));
        reentered = true;
        if (!ok) return;
        assert(kind <= LAST);
        reached();
        assert(peek(BUSY_SLOT) == 1 && peek(PAYEE_SLOT) == 0);
        // Loans are paid back, and what is owed of other tokens stays.
        assert(peek(other) == debt);
        assert(peek(uint160(sold)) == (uint8(route[0]) & 0x40 != 0 ? 0 : owed));
    }

    /// The V3 callbacks change no transient slot, whatever is in there and whoever calls.
    function check_callback(address who, uint256 busy, uint256 payee, uint256 slot, uint256 owed)
        external
    {
        build();
        vm.assume(who != address(0) && who != ROUTER && slot != BUSY_SLOT && slot != PAYEE_SLOT);
        poke(BUSY_SLOT, busy);
        poke(PAYEE_SLOT, payee);
        poke(slot, owed);
        callback(who, svm.createBool("pancake") ? 2 : 3, address(uint160(payee)));
        assert(peek(BUSY_SLOT) == busy && peek(PAYEE_SLOT) == payee && peek(slot) == owed);
    }

    /// A loan outside the manager's lock would leave its debt behind for the next swap.
    function check_loan() external {
        build();
        bytes memory route = legs(false, 0, 1);
        vm.assume(uint8(route[1]) & 0x40 != 0);
        (bool ok,) = go(ask(), route);
        assert(!ok);
    }

    function reached() internal pure virtual {}

    function check_leg0() external { leg(0); }
    function check_leg1() external { leg(1); }
    function check_leg2() external { leg(2); }
    function check_leg3() external { leg(3); }
    function check_leg4() external { leg(4); }
    function check_leg5() external { leg(5); }
    // All of kind 6, in four parts because it takes long.
    function check_leg6() external { leg(6, 0xc0, 0x00); }
    function check_leg6_loan() external { leg(6, 0xc0, 0x40); }
    function check_leg6_forward() external { leg(6, 0xc0, 0x80); }
    function check_leg6_both() external { leg(6, 0xc0, 0xc0); }
    function check_leg7() external { leg(7); }
    function check_leg8() external { leg(8, 0x80, 0x00); }
    function check_leg8_forward() external { leg(8, 0x80, 0x80); }
    function check_leg9() external { leg(9); }
    function check_leg10() external { leg(10); }
    function check_leg11() external { leg(11); }
    function check_unknown() external { leg(LAST + 1); }
}

/// Fails if a proof has a path to the end of a swap or leg that works. So it must fail.
contract Reach is RouterProof {
    function reached() internal pure override {
        assert(false);
    }
}
