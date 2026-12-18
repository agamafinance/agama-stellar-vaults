// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {Operation} from "../src/interfaces/IRoles.sol";
import {StableSwapMinOutCondition} from "../src/conditions/StableSwapMinOutCondition.sol";
import {CctpMaxFeeCondition} from "../src/conditions/CctpMaxFeeCondition.sol";

contract Token {
    uint8 public decimals;

    constructor(uint8 d) {
        decimals = d;
    }
}

contract SwapConditionTest is Test {
    StableSwapMinOutCondition c;
    address usdc;
    address ausd;
    address other;
    bytes12 constant TEN_BPS = bytes12(uint96(10));

    function setUp() public {
        usdc = address(new Token(6));
        ausd = address(new Token(6));
        other = address(new Token(6));
        c = new StableSwapMinOutCondition(usdc, ausd);
    }

    function _swap(address tin, address tout, uint256 amountIn, uint256 minOut) internal view returns (bytes memory) {
        return abi.encodeWithSelector(
            c.EXACT_INPUT_SINGLE(), tin, tout, uint24(100), address(0xBEEF), amountIn, minOut, uint160(0)
        );
    }

    function _check(bytes memory data, bytes12 extra) internal view returns (bool ok, bytes32 why) {
        return c.check(address(0), 0, data, Operation.Call, 4, 224, extra);
    }

    function test_constructorRejectsBadPairs() public {
        vm.expectRevert(StableSwapMinOutCondition.BadConfig.selector);
        new StableSwapMinOutCondition(usdc, usdc);
        vm.expectRevert(StableSwapMinOutCondition.BadConfig.selector);
        new StableSwapMinOutCondition(address(0), ausd);
        address eighteen = address(new Token(18));
        vm.expectRevert(StableSwapMinOutCondition.BadConfig.selector);
        new StableSwapMinOutCondition(usdc, eighteen);
    }

    function test_allowsAtOrAboveTheBound_bothWays() public view {
        (bool ok,) = _check(_swap(usdc, ausd, 1_000_000, 999_000), TEN_BPS); // exactly 1:1 - 10 bps
        assertTrue(ok);
        (ok,) = _check(_swap(ausd, usdc, 1_000_000, 1_000_000), TEN_BPS);
        assertTrue(ok);
    }

    function test_refusesUnderTheBound() public view {
        (bool ok, bytes32 why) = _check(_swap(usdc, ausd, 1_000_000, 998_999), TEN_BPS);
        assertFalse(ok);
        assertEq(why, c.REASON_MIN_OUT());
        (ok,) = _check(_swap(usdc, ausd, 1_000_000, 0), TEN_BPS);
        assertFalse(ok);
    }

    function test_refusesOtherTokens() public view {
        (bool ok, bytes32 why) = _check(_swap(usdc, other, 1, 1), TEN_BPS);
        assertFalse(ok);
        assertEq(why, c.REASON_BAD_TOKENS());
        (ok,) = _check(_swap(usdc, usdc, 1, 1), TEN_BPS);
        assertFalse(ok);
    }

    function test_refusesBadCallsWithoutReverting() public view {
        bytes memory good = _swap(usdc, ausd, 1_000_000, 1_000_000);
        (bool ok,) = c.check(address(0), 1, good, Operation.Call, 4, 224, TEN_BPS); // ETH value
        assertFalse(ok);
        (ok,) = c.check(address(0), 0, good, Operation.DelegateCall, 4, 224, TEN_BPS);
        assertFalse(ok);
        (ok,) = _check(hex"04e45aaf", TEN_BPS); // truncated
        assertFalse(ok);
        bytes memory wrongSel = abi.encodeWithSelector(bytes4(0xdeadbeef), usdc, ausd, 100, address(1), 1, 1, 0);
        (ok,) = _check(wrongSel, TEN_BPS);
        assertFalse(ok);
        (ok,) = _check(good, bytes12(uint96(10_000))); // 100% loss is not a bound
        assertFalse(ok);
        (ok,) = _check(good, bytes12(uint96(1 << 16))); // stray high bits in extra
        assertFalse(ok);
    }

    function test_overflowIsRefusedNotReverted() public view {
        (bool ok,) = _check(_swap(usdc, ausd, type(uint256).max, type(uint256).max), TEN_BPS);
        assertFalse(ok);
        (ok,) = _check(_swap(usdc, ausd, 1, type(uint256).max), TEN_BPS); // huge minimum: strict, allowed
        assertTrue(ok);
    }

    function testFuzz_boundIsExact(uint128 amountIn, uint16 bps, uint128 minOut) public view {
        bps = uint16(bound(bps, 0, 9_999));
        (bool ok,) = _check(_swap(usdc, ausd, amountIn, minOut), bytes12(uint96(bps)));
        assertEq(ok, uint256(minOut) * 10_000 >= uint256(amountIn) * (10_000 - bps));
    }
}

contract BurnConditionTest is Test {
    CctpMaxFeeCondition c;
    bytes12 constant THREE_BPS = bytes12(uint96(3));
    bytes32 constant ADAPTER = bytes32(uint256(0xA11CE));

    function setUp() public {
        c = new CctpMaxFeeCondition();
    }

    function _burn(uint256 amount, uint256 maxFee) internal view returns (bytes memory) {
        return abi.encodeWithSelector(
            c.DEPOSIT_FOR_BURN(), amount, uint32(27), ADAPTER, address(0xC0FFEE), ADAPTER, maxFee, uint32(1000)
        );
    }

    function _check(bytes memory data, bytes12 extra) internal view returns (bool ok, bytes32 why) {
        return c.check(address(0), 0, data, Operation.Call, 164, 32, extra);
    }

    function test_allowsFeesUpToTheCap() public view {
        (bool ok,) = _check(_burn(1_000_000_000, 300_000), THREE_BPS); // exactly 3 bps
        assertTrue(ok);
        (ok,) = _check(_burn(1_000_000_000, 0), THREE_BPS);
        assertTrue(ok);
    }

    function test_refusesFeesAboveTheCap() public view {
        (bool ok, bytes32 why) = _check(_burn(1_000_000_000, 300_001), THREE_BPS);
        assertFalse(ok);
        assertEq(why, c.REASON_FEE());
        (ok,) = _check(_burn(1_000_000_000, 999_999_999), THREE_BPS);
        assertFalse(ok);
    }

    function test_refusesBadCallsWithoutReverting() public view {
        bytes memory good = _burn(1_000_000, 100);
        (bool ok,) = c.check(address(0), 1, good, Operation.Call, 164, 32, THREE_BPS);
        assertFalse(ok);
        (ok,) = c.check(address(0), 0, good, Operation.DelegateCall, 164, 32, THREE_BPS);
        assertFalse(ok);
        (ok,) = _check(hex"8e0250ee00", THREE_BPS);
        assertFalse(ok);
        (ok,) = _check(good, bytes12(uint96(10_000)));
        assertFalse(ok);
        (ok,) = _check(_burn(type(uint256).max, type(uint256).max), THREE_BPS);
        assertFalse(ok);
    }

    function testFuzz_capIsExact(uint128 amount, uint128 maxFee, uint16 bps) public view {
        bps = uint16(bound(bps, 0, 9_999));
        (bool ok,) = _check(_burn(amount, maxFee), bytes12(uint96(bps)));
        assertEq(ok, uint256(maxFee) * 10_000 <= uint256(amount) * bps);
    }
}
